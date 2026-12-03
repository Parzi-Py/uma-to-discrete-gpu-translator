//! Core translator — QA architecture v0.1
//!
//! ## Design (see README.md for the full rationale)
//! * **2 routes only**: `Unified` (zero-copy, APU / real UMA) and `Discrete`
//!   (one universal path for any PCIe GPU, with or without ReBAR).
//! * **Cheap reservation**: the CPU-visible range is a Windows *placeholder*
//!   (`VirtualAlloc2 + MEM_RESERVE_PLACEHOLDER`) → 0 bytes of physical RAM
//!   until a block is actually touched.
//! * **Fixed 64 KiB blocks** (= allocation granularity). Each resident block is
//!   a 64 KiB pagefile-backed section mapped **twice**:
//!     - the *public* view inside the placeholder (what the game sees), whose
//!       per-4 KiB protection encodes page state;
//!     - a private *alias* view where the translator fills / reads data.
//!   Filling through the alias means a page is never exposed half-written
//!   (no torn reads), which a single-mapping + `VirtualProtect` design can't
//!   guarantee.
//! * **Per-page state machine** (protection is always derived from state):
//!     - `DEVICE` → device copy is newer / page not resident → `PAGE_NOACCESS`
//!     - `CLEAN`  → CPU copy == device copy                  → `PAGE_READONLY`
//!     - `DIRTY`  → CPU copy is newer                        → `PAGE_READWRITE`
//! * **Resources never share a block** → no false sharing between resources.
//! * **Runtime promotion** per resource: idle N frames → probe → GPU-only
//!   (evicted, `gpu_wrote` becomes O(1)). Any CPU touch demotes in O(1).
//! * **Elastic LRU (CLOCK + probe) over clean blocks only**: dirty blocks can
//!   never be evicted, so no data loss and no emergency flushes.
//! * **Slab of pre-created sections** refilled outside exception context, so
//!   the fault handler normally does a single `MapViewOfFile3` syscall.

use crate::device::DeviceMemory;
use crate::spin::SpinLock;
use crate::sys::{self, *};
use crate::telemetry::{add, max, Counters, Telemetry};
use crate::veh;
use core::ffi::c_void;
use std::cell::UnsafeCell;
use std::fmt;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, AtomicU8, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

pub const PAGE: usize = 4096;
pub const BLOCK: usize = 64 * 1024;
pub const PAGES_PER_BLOCK: usize = BLOCK / PAGE;

const ST_DEVICE: u8 = 0;
const ST_CLEAN: u8 = 1;
const ST_DIRTY: u8 = 2;

const NEVER: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolMode {
    /// Any discrete GPU behind PCIe (universal route).
    Discrete,
    /// Real unified memory (APU, Steam Deck, Strix Halo...): zero-copy.
    Unified,
}

#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Size of the emulated unified address space (multiple of 64 KiB).
    pub size_bytes: usize,
    /// RAM budget for CPU-resident mirror blocks (elastic, see watermarks).
    pub ram_budget_bytes: usize,
    pub mode: PoolMode,
    /// Frames without CPU access before a resource is probed for promotion
    /// (0 disables promotion).
    pub promote_after_frames: u32,
    /// Max pre-created sections kept ready for the fault handler.
    pub slab_capacity: usize,
    pub max_resources: usize,
    /// Start evicting when resident > soft * budget ...
    pub soft_watermark: f32,
    /// ... and stop once resident <= low * budget.
    pub low_watermark: f32,
    /// A block refaulting within this many frames after eviction is "hot"
    /// (gets a second chance on the next eviction sweep).
    pub hot_window_frames: u32,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            size_bytes: 256 * 1024 * 1024,
            ram_budget_bytes: 64 * 1024 * 1024,
            mode: PoolMode::Discrete,
            promote_after_frames: 8,
            slab_capacity: 32,
            max_resources: 4096,
            soft_watermark: 0.75,
            low_watermark: 0.60,
            hot_window_frames: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UmaError {
    BadConfig(&'static str),
    PlaceholderApiUnavailable,
    OutOfAddressSpace,
    OutOfPoolSpace,
    TooManyResources,
    TooManyPools,
    InvalidResource,
    InvalidRange,
    DeviceTooSmall,
    Os(&'static str, u32),
}

impl fmt::Display for UmaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UmaError::BadConfig(s) => write!(f, "bad config: {s}"),
            UmaError::PlaceholderApiUnavailable => write!(f, "placeholder API (Windows 10 1803+) unavailable"),
            UmaError::OutOfAddressSpace => write!(f, "out of virtual address space"),
            UmaError::OutOfPoolSpace => write!(f, "pool has no free range large enough"),
            UmaError::TooManyResources => write!(f, "resource table full"),
            UmaError::TooManyPools => write!(f, "too many pools registered"),
            UmaError::InvalidResource => write!(f, "invalid resource id"),
            UmaError::InvalidRange => write!(f, "invalid range"),
            UmaError::DeviceTooSmall => write!(f, "device memory smaller than pool"),
            UmaError::Os(what, code) => write!(f, "{what} failed (Win32 error {code})"),
        }
    }
}

impl std::error::Error for UmaError {}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ResourceId(pub u32);

#[derive(Clone, Copy, Debug, Default)]
pub struct FlushStats {
    pub pages: usize,
    pub bytes: usize,
    pub nanos: u64,
}

// ---------------------------------------------------------------------------
// Internal metadata
// ---------------------------------------------------------------------------

struct BlockMeta {
    lock: SpinLock,
    mapped: AtomicBool,
    probing: AtomicBool,
    hot: AtomicBool,
    section: AtomicPtr<c_void>,
    alias: AtomicPtr<u8>,
    last_touch: AtomicU32,
    probe_frame: AtomicU32,
    evicted_at: AtomicU32,
    /// resource index + 1 (0 = free block)
    resource: AtomicU32,
    dirty_pages: AtomicU16,
}

impl BlockMeta {
    fn new() -> Self {
        Self {
            lock: SpinLock::new(),
            mapped: AtomicBool::new(false),
            probing: AtomicBool::new(false),
            hot: AtomicBool::new(false),
            section: AtomicPtr::new(null_mut()),
            alias: AtomicPtr::new(null_mut()),
            last_touch: AtomicU32::new(0),
            probe_frame: AtomicU32::new(NEVER),
            evicted_at: AtomicU32::new(NEVER),
            resource: AtomicU32::new(0),
            dirty_pages: AtomicU16::new(0),
        }
    }
}

struct ResourceSlot {
    live: AtomicBool,
    promoted: AtomicBool,
    probing: AtomicBool,
    touched_frame: AtomicU32,
    idle_frames: AtomicU32,
    first_block: AtomicUsize,
    num_blocks: AtomicUsize,
    size: AtomicUsize,
}

impl ResourceSlot {
    fn new() -> Self {
        Self {
            live: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            probing: AtomicBool::new(false),
            touched_frame: AtomicU32::new(0),
            idle_frames: AtomicU32::new(0),
            first_block: AtomicUsize::new(0),
            num_blocks: AtomicUsize::new(0),
            size: AtomicUsize::new(0),
        }
    }
}

/// First-fit allocator over block indices (only used outside exception context).
struct BlockAllocator {
    free: Vec<(usize, usize)>,
}

impl BlockAllocator {
    fn new(n: usize) -> Self {
        Self { free: vec![(0, n)] }
    }

    fn alloc(&mut self, n: usize) -> Option<usize> {
        for i in 0..self.free.len() {
            let (s, l) = self.free[i];
            if l >= n {
                if l == n {
                    self.free.remove(i);
                } else {
                    self.free[i] = (s + n, l - n);
                }
                return Some(s);
            }
        }
        None
    }

    fn release(&mut self, s: usize, n: usize) {
        let pos = self.free.partition_point(|&(fs, _)| fs < s);
        self.free.insert(pos, (s, n));
        if pos + 1 < self.free.len() && self.free[pos].0 + self.free[pos].1 == self.free[pos + 1].0 {
            self.free[pos].1 += self.free[pos + 1].1;
            self.free.remove(pos + 1);
        }
        if pos > 0 && self.free[pos - 1].0 + self.free[pos - 1].1 == self.free[pos].0 {
            self.free[pos - 1].1 += self.free[pos].1;
            self.free.remove(pos);
        }
    }
}

struct SlabEntry {
    section: HANDLE,
    alias: *mut u8,
}

/// Fixed-capacity stack of ready-to-map sections. `Vec` capacity is reserved
/// up front, so push/pop never allocate (safe in exception context).
struct Slab {
    lock: SpinLock,
    entries: UnsafeCell<Vec<SlabEntry>>,
    cap: usize,
}

impl Slab {
    fn new(cap: usize) -> Self {
        Self { lock: SpinLock::new(), entries: UnsafeCell::new(Vec::with_capacity(cap)), cap }
    }
    fn pop(&self) -> Option<SlabEntry> {
        let _g = self.lock.lock();
        unsafe { (*self.entries.get()).pop() }
    }
    fn push(&self, e: SlabEntry) -> Result<(), SlabEntry> {
        let _g = self.lock.lock();
        let v = unsafe { &mut *self.entries.get() };
        if v.len() < self.cap {
            v.push(e);
            Ok(())
        } else {
            Err(e)
        }
    }
    fn len(&self) -> usize {
        let _g = self.lock.lock();
        unsafe { (*self.entries.get()).len() }
    }
}

struct FlushScratch {
    bytes: Vec<u8>,
    ranges: Vec<(usize, usize, usize)>, // (device_offset, scratch_offset, len)
}

impl FlushScratch {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(4 * 1024 * 1024),
            ranges: Vec::with_capacity(256),
        }
    }
}

pub(crate) struct Inner {
    base: *mut u8,
    size: usize,
    nblocks: usize,
    mode: PoolMode,
    cfg: PoolConfig,
    device: Option<Arc<dyn DeviceMemory>>,
    api: Option<&'static PlaceholderApi>,
    process: HANDLE,
    pages: Box<[AtomicU8]>,
    blocks: Box<[BlockMeta]>,
    resources: Box<[ResourceSlot]>,
    alloc: Mutex<BlockAllocator>,
    slab: Slab,
    frame: AtomicU32,
    resident_blocks: AtomicUsize,
    clock_hand: AtomicUsize,
    map_readonly_ok: bool,
    maint: Mutex<()>,
    flush_scratch: Mutex<FlushScratch>,
    refill_mu: Mutex<bool>, // true = stop requested
    refill_cv: Condvar,
    c: Counters,
}

unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Inner {
    #[inline]
    pub(crate) fn contains(&self, addr: usize) -> bool {
        let b = self.base as usize;
        addr >= b && addr < b + self.size
    }

    #[inline]
    fn block_addr(&self, b: usize) -> *mut u8 {
        unsafe { self.base.add(b * BLOCK) }
    }

    #[inline]
    fn page_addr(&self, p: usize) -> *mut u8 {
        unsafe { self.base.add(p * PAGE) }
    }

    #[inline]
    fn prot_for(state: u8) -> u32 {
        match state {
            ST_CLEAN => PAGE_READONLY,
            ST_DIRTY => PAGE_READWRITE,
            _ => PAGE_NOACCESS,
        }
    }

    fn protect(&self, first_page: usize, npages: usize, prot: u32) -> bool {
        if npages == 0 {
            return true;
        }
        let mut old = 0u32;
        add(&self.c.protect_calls, 1);
        unsafe { VirtualProtect(self.page_addr(first_page) as *mut c_void, npages * PAGE, prot, &mut old) != 0 }
    }

    /// Re-derive protection of every page in block `b` from its state (coalesced runs).
    fn apply_block_protection(&self, b: usize) {
        let p0 = b * PAGES_PER_BLOCK;
        let mut i = 0;
        while i < PAGES_PER_BLOCK {
            let st = self.pages[p0 + i].load(Acquire);
            let mut j = i + 1;
            while j < PAGES_PER_BLOCK && self.pages[p0 + j].load(Acquire) == st {
                j += 1;
            }
            self.protect(p0 + i, j - i, Self::prot_for(st));
            i = j;
        }
    }

    fn new_section() -> Option<SlabEntry> {
        unsafe {
            let h = CreateFileMappingW(INVALID_HANDLE_VALUE, null_mut(), PAGE_READWRITE, 0, BLOCK as u32, core::ptr::null());
            if h.is_null() {
                return None;
            }
            let a = MapViewOfFile(h, FILE_MAP_WRITE, 0, 0, BLOCK) as *mut u8;
            if a.is_null() {
                CloseHandle(h);
                return None;
            }
            Some(SlabEntry { section: h, alias: a })
        }
    }

    fn destroy_section(e: SlabEntry) {
        unsafe {
            UnmapViewOfFile(e.alias as *const c_void);
            CloseHandle(e.section);
        }
    }

    fn recycle(&self, e: SlabEntry) {
        if let Err(e) = self.slab.push(e) {
            Self::destroy_section(e);
        }
    }

    fn refill_slab(&self) {
        let target = self.cfg.slab_capacity / 2;
        while self.slab.len() < target {
            match Self::new_section() {
                Some(e) => self.recycle(e),
                None => break,
            }
        }
    }

    /// Checks whether a view mapped `PAGE_READONLY` can later be upgraded to
    /// `PAGE_READWRITE` with `VirtualProtect`. If yes, blocks are mapped
    /// read-only from the start (no window where untracked writes can land).
    fn probe_readonly_upgrade(&self) -> bool {
        let Some(api) = self.api else { return false };
        let Some(e) = Self::new_section() else { return false };
        let addr = self.block_addr(0) as *mut c_void;
        let p = unsafe {
            (api.map_view_of_file3)(e.section, self.process, addr, 0, BLOCK, MEM_REPLACE_PLACEHOLDER, PAGE_READONLY, null_mut(), 0)
        };
        if p.is_null() {
            self.recycle(e);
            return false;
        }
        let mut old = 0u32;
        let ok = unsafe { VirtualProtect(addr, PAGE, PAGE_READWRITE, &mut old) != 0 };
        unsafe {
            (api.unmap_view_of_file2)(self.process, addr, MEM_PRESERVE_PLACEHOLDER);
        }
        self.recycle(e);
        ok
    }

    // -- block residency ----------------------------------------------------

    /// Requires the block lock. Fills a section from the device through the
    /// alias view, then maps it into the placeholder. Never exposes partial data.
    fn map_block(&self, b: usize) -> bool {
        let (Some(dev), Some(api)) = (self.device.as_ref(), self.api) else { return false };
        let meta = &self.blocks[b];
        let entry = match self.slab.pop() {
            Some(e) => {
                add(&self.c.slab_hits, 1);
                e
            }
            None => {
                add(&self.c.slab_misses, 1);
                match Self::new_section() {
                    Some(e) => e,
                    None => {
                        add(&self.c.map_failures, 1);
                        return false;
                    }
                }
            }
        };
        unsafe { dev.download(b * BLOCK, entry.alias, BLOCK) };

        let prot = if self.map_readonly_ok { PAGE_READONLY } else { PAGE_READWRITE };
        let p = unsafe {
            (api.map_view_of_file3)(
                entry.section,
                self.process,
                self.block_addr(b) as *mut c_void,
                0,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                prot,
                null_mut(),
                0,
            )
        };
        if p.is_null() {
            add(&self.c.map_failures, 1);
            self.recycle(entry);
            return false;
        }
        let p0 = b * PAGES_PER_BLOCK;
        for i in 0..PAGES_PER_BLOCK {
            self.pages[p0 + i].store(ST_CLEAN, Release);
        }
        if !self.map_readonly_ok {
            self.protect(p0, PAGES_PER_BLOCK, PAGE_READONLY);
        }
        meta.section.store(entry.section, Release);
        meta.alias.store(entry.alias, Release);
        meta.dirty_pages.store(0, Release);
        meta.probing.store(false, Release);
        meta.mapped.store(true, Release);

        let resident = (self.resident_blocks.fetch_add(1, AcqRel) + 1) * BLOCK;
        max(&self.c.peak_resident_bytes, resident as u64);
        if resident > self.cfg.ram_budget_bytes {
            max(&self.c.budget_overshoot_peak_bytes, (resident - self.cfg.ram_budget_bytes) as u64);
        }
        add(&self.c.block_maps, 1);
        add(&self.c.bytes_device_to_cpu, BLOCK as u64);
        true
    }

    /// Requires the block lock and `dirty_pages == 0` (callers enforce it).
    fn unmap_block(&self, b: usize) -> bool {
        let Some(api) = self.api else { return false };
        let meta = &self.blocks[b];
        let ok = unsafe { (api.unmap_view_of_file2)(self.process, self.block_addr(b) as *mut c_void, MEM_PRESERVE_PLACEHOLDER) != 0 };
        if !ok {
            return false;
        }
        let p0 = b * PAGES_PER_BLOCK;
        for i in 0..PAGES_PER_BLOCK {
            self.pages[p0 + i].store(ST_DEVICE, Release);
        }
        let section = meta.section.swap(null_mut(), AcqRel);
        let alias = meta.alias.swap(null_mut(), AcqRel);
        meta.mapped.store(false, Release);
        meta.probing.store(false, Release);
        meta.dirty_pages.store(0, Release);
        meta.evicted_at.store(self.frame.load(Acquire), Release);
        self.resident_blocks.fetch_sub(1, AcqRel);
        add(&self.c.evictions, 1);
        self.recycle(SlabEntry { section, alias });
        true
    }

    /// Requires the block lock. Downloads every `DEVICE` page of a mapped
    /// block (fixed 64 KiB sync granularity) through the alias, then opens
    /// them read-only.
    fn download_stale_pages(&self, b: usize) {
        let Some(dev) = self.device.as_ref() else { return };
        let alias = self.blocks[b].alias.load(Acquire);
        if alias.is_null() {
            return;
        }
        let p0 = b * PAGES_PER_BLOCK;
        let mut i = 0;
        while i < PAGES_PER_BLOCK {
            if self.pages[p0 + i].load(Acquire) != ST_DEVICE {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < PAGES_PER_BLOCK && self.pages[p0 + j].load(Acquire) == ST_DEVICE {
                j += 1;
            }
            let len = (j - i) * PAGE;
            unsafe { dev.download(b * BLOCK + i * PAGE, alias.add(i * PAGE), len) };
            for k in i..j {
                self.pages[p0 + k].store(ST_CLEAN, Release);
            }
            self.protect(p0 + i, j - i, PAGE_READONLY);
            add(&self.c.bytes_device_to_cpu, len as u64);
            i = j;
        }
    }

    /// Requires the block lock. Protect-then-stage into `scratch` so we can
    /// release `BlockMeta::lock` before submitting the batched PCIe transfer.
    fn collect_block_dirty_pages(&self, b: usize, scratch: &mut FlushScratch) -> usize {
        let meta = &self.blocks[b];
        if meta.dirty_pages.load(Acquire) == 0 || !meta.mapped.load(Acquire) {
            return 0;
        }
        let alias = meta.alias.load(Acquire);
        let p0 = b * PAGES_PER_BLOCK;
        let mut flushed = 0;
        let mut i = 0;
        while i < PAGES_PER_BLOCK {
            if self.pages[p0 + i].load(Acquire) != ST_DIRTY {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < PAGES_PER_BLOCK && self.pages[p0 + j].load(Acquire) == ST_DIRTY {
                j += 1;
            }
            self.protect(p0 + i, j - i, PAGE_READONLY);
            let len = (j - i) * PAGE;
            let scratch_off = scratch.bytes.len();
            let src_slice = unsafe { core::slice::from_raw_parts(alias.add(i * PAGE), len) };
            scratch.bytes.extend_from_slice(src_slice);
            scratch.ranges.push((b * BLOCK + i * PAGE, scratch_off, len));
            for k in i..j {
                self.pages[p0 + k].store(ST_CLEAN, Release);
            }
            flushed += j - i;
            i = j;
        }
        meta.dirty_pages.store(0, Release);
        flushed
    }

    /// Requires the block lock.
    fn start_block_probe(&self, b: usize, frame: u32) -> bool {
        let meta = &self.blocks[b];
        if !meta.mapped.load(Acquire) || meta.dirty_pages.load(Acquire) != 0 || meta.probing.load(Acquire) {
            return false;
        }
        self.protect(b * PAGES_PER_BLOCK, PAGES_PER_BLOCK, PAGE_NOACCESS);
        meta.probe_frame.store(frame, Release);
        meta.probing.store(true, Release);
        add(&self.c.probes_started, 1);
        true
    }

    // -- exception path -------------------------------------------------------

    /// Called by the VEH for an access violation inside this pool.
    /// Returns `true` if execution can be resumed.
    pub(crate) fn on_fault(&self, addr: usize, is_write: bool) -> bool {
        let t0 = Instant::now();
        let off = addr - self.base as usize;
        let b = off / BLOCK;
        let page = off / PAGE;
        if b >= self.nblocks || self.mode != PoolMode::Discrete {
            return false;
        }
        let meta = &self.blocks[b];
        let rid = meta.resource.load(Acquire);
        if rid == 0 {
            return false; // access outside any resource: genuine bug, let it crash
        }
        let Some(slot) = self.resources.get((rid - 1) as usize) else { return false };
        if !slot.live.load(Acquire) {
            return false;
        }
        let frame = self.frame.load(Acquire);
        let mut did_work = false;
        {
            let _g = meta.lock.lock();
            if slot.promoted.swap(false, AcqRel) {
                add(&self.c.demotions, 1);
            }
            slot.touched_frame.store(frame, Release);
            slot.idle_frames.store(0, Release);

            if !meta.mapped.load(Acquire) {
                let ev = meta.evicted_at.load(Acquire);
                if ev != NEVER && frame.wrapping_sub(ev) <= self.cfg.hot_window_frames {
                    meta.hot.store(true, Release);
                    add(&self.c.hot_refaults, 1);
                }
                if !self.map_block(b) {
                    return false;
                }
                did_work = true;
            } else if meta.probing.swap(false, AcqRel) {
                self.apply_block_protection(b);
                add(&self.c.probe_faults, 1);
                did_work = true;
            }

            if self.pages[page].load(Acquire) == ST_DEVICE {
                self.download_stale_pages(b);
                did_work = true;
            }

            if is_write && self.pages[page].load(Acquire) != ST_DIRTY {
                self.pages[page].store(ST_DIRTY, Release);
                self.protect(page, 1, PAGE_READWRITE);
                meta.dirty_pages.fetch_add(1, AcqRel);
                did_work = true;
            }

            if !did_work {
                // Another thread already fixed this page, or protection drifted:
                // self-heal so we can never loop forever on the same fault.
                let st = self.pages[page].load(Acquire);
                self.protect(page, 1, Self::prot_for(st));
            }
            meta.last_touch.store(frame, Release);
        }

        add(&self.c.faults, 1);
        add(if is_write { &self.c.write_faults } else { &self.c.read_faults }, 1);
        if !did_work {
            add(&self.c.spurious_faults, 1);
        }
        let ns = t0.elapsed().as_nanos() as u64;
        add(&self.c.fault_ns_total, ns);
        max(&self.c.fault_ns_max, ns);
        true
    }

    // -- resource management ---------------------------------------------------

    fn slot(&self, id: ResourceId) -> Result<&ResourceSlot, UmaError> {
        match self.resources.get(id.0 as usize) {
            Some(s) if s.live.load(Acquire) => Ok(s),
            _ => Err(UmaError::InvalidResource),
        }
    }

    fn create_resource(&self, size: usize) -> Result<ResourceId, UmaError> {
        if size == 0 {
            return Err(UmaError::InvalidRange);
        }
        let nb = size.div_ceil(BLOCK);
        let mut alloc = self.alloc.lock().unwrap_or_else(|e| e.into_inner());
        let fb = alloc.alloc(nb).ok_or(UmaError::OutOfPoolSpace)?;
        let Some(idx) = self.resources.iter().position(|s| !s.live.load(Acquire)) else {
            alloc.release(fb, nb);
            return Err(UmaError::TooManyResources);
        };
        let f = self.frame.load(Acquire);
        let slot = &self.resources[idx];
        slot.first_block.store(fb, Release);
        slot.num_blocks.store(nb, Release);
        slot.size.store(size, Release);
        slot.promoted.store(false, Release);
        slot.probing.store(false, Release);
        slot.idle_frames.store(0, Release);
        slot.touched_frame.store(f, Release);
        for b in fb..fb + nb {
            let m = &self.blocks[b];
            m.evicted_at.store(NEVER, Release);
            m.hot.store(false, Release);
            m.last_touch.store(f, Release);
            m.resource.store(idx as u32 + 1, Release);
        }
        slot.live.store(true, Release);
        Ok(ResourceId(idx as u32))
    }

    fn destroy_resource(&self, id: ResourceId) -> Result<(), UmaError> {
        let mut alloc = self.alloc.lock().unwrap_or_else(|e| e.into_inner());
        let slot = self.slot(id)?;
        slot.live.store(false, Release);
        let fb = slot.first_block.load(Acquire);
        let nb = slot.num_blocks.load(Acquire);
        for b in fb..fb + nb {
            let m = &self.blocks[b];
            let _g = m.lock.lock();
            if m.mapped.load(Acquire) {
                m.dirty_pages.store(0, Release); // contents are discarded with the resource
                self.unmap_block(b);
            }
            m.resource.store(0, Release);
            m.evicted_at.store(NEVER, Release);
            m.hot.store(false, Release);
        }
        alloc.release(fb, nb);
        Ok(())
    }

    fn gpu_wrote(&self, id: ResourceId, offset: usize, len: usize) -> Result<(), UmaError> {
        let slot = self.slot(id)?;
        let size = slot.size.load(Acquire);
        if offset.checked_add(len).map_or(true, |e| e > size) {
            return Err(UmaError::InvalidRange);
        }
        add(&self.c.gpu_write_calls, 1);
        if self.mode == PoolMode::Unified || len == 0 {
            return Ok(());
        }
        if slot.promoted.load(Acquire) {
            // GPU-only resource: nothing is CPU-resident, O(1).
            add(&self.c.gpu_writes_skipped_promoted, 1);
            return Ok(());
        }
        let Some(dev) = self.device.as_ref() else { return Ok(()) };
        let first = slot.first_block.load(Acquire) * BLOCK + offset;
        let end = first + len;
        let (pstart, pend) = (first / PAGE, end.div_ceil(PAGE));
        let (bstart, bend) = (first / BLOCK, end.div_ceil(BLOCK));

        for b in bstart..bend {
            let meta = &self.blocks[b];
            if !meta.mapped.load(Acquire) {
                continue; // device is the source of truth for non-resident blocks
            }
            let _g = meta.lock.lock();
            if !meta.mapped.load(Acquire) {
                continue;
            }
            let p0 = b * PAGES_PER_BLOCK;
            let (lo, hi) = (pstart.max(p0), pend.min(p0 + PAGES_PER_BLOCK));
            // 1) stop CPU access first
            self.protect(lo, hi - lo, PAGE_NOACCESS);
            // 2) merge unflushed CPU bytes that lie *outside* the GPU-written range
            let alias = meta.alias.load(Acquire);
            let mut fixed = 0u16;
            for p in lo..hi {
                if self.pages[p].load(Acquire) == ST_DIRTY {
                    add(&self.c.gpu_write_conflicts, 1);
                    fixed += 1;
                    let ps = p * PAGE;
                    let pe = ps + PAGE;
                    let block_base = b * BLOCK;
                    unsafe {
                        if ps < first {
                            dev.upload(ps, alias.add(ps - block_base), first - ps);
                        }
                        if end < pe {
                            dev.upload(end, alias.add(end - block_base), pe - end);
                        }
                    }
                }
                self.pages[p].store(ST_DEVICE, Release);
            }
            if fixed > 0 {
                meta.dirty_pages.fetch_sub(fixed, AcqRel);
            }
        }
        Ok(())
    }

    fn flush_cpu_writes(&self) -> FlushStats {
        if self.mode == PoolMode::Unified {
            return FlushStats::default();
        }
        let Some(dev) = self.device.as_ref() else {
            return FlushStats::default();
        };
        let t0 = Instant::now();
        let mut scratch = self.flush_scratch.lock().unwrap_or_else(|e| e.into_inner());
        scratch.bytes.clear();
        scratch.ranges.clear();

        let mut pages = 0;
        for b in 0..self.nblocks {
            if self.blocks[b].dirty_pages.load(Acquire) == 0 {
                continue;
            }
            let _g = self.blocks[b].lock.lock();
            pages += self.collect_block_dirty_pages(b, &mut scratch);
        }

        if pages > 0 {
            unsafe {
                dev.begin_upload_batch();
                for &(dev_off, src_off, len) in &scratch.ranges {
                    dev.queue_upload(dev_off, scratch.bytes.as_ptr().add(src_off), len);
                }
                dev.commit_upload_batch();
            }
            add(&self.c.bytes_cpu_to_device, (pages * PAGE) as u64);
        }

        let nanos = t0.elapsed().as_nanos() as u64;
        add(&self.c.flush_calls, 1);
        add(&self.c.flush_ns_total, nanos);
        add(&self.c.flushed_pages, pages as u64);
        FlushStats { pages, bytes: pages * PAGE, nanos }
    }

    // -- per-frame maintenance (never in exception context) ---------------------

    fn end_frame(&self) {
        let _m = self.maint.lock().unwrap_or_else(|e| e.into_inner());
        let f = self.frame.fetch_add(1, AcqRel).wrapping_add(1);
        if self.mode == PoolMode::Unified {
            return;
        }
        self.promotion_pass(f);
        self.budget_pass(f);
        if self.slab.len() < self.cfg.slab_capacity / 2 {
            self.refill_cv.notify_one();
        }
    }

    fn promotion_pass(&self, f: u32) {
        let after = self.cfg.promote_after_frames;
        if after == 0 {
            return;
        }
        for slot in self.resources.iter() {
            if !slot.live.load(Acquire) || slot.promoted.load(Acquire) {
                continue;
            }
            if f.wrapping_sub(slot.touched_frame.load(Acquire)) <= 1 {
                slot.idle_frames.store(0, Release);
                slot.probing.store(false, Release);
                continue;
            }
            let idle = slot.idle_frames.fetch_add(1, AcqRel) + 1;
            let fb = slot.first_block.load(Acquire);
            let nb = slot.num_blocks.load(Acquire);
            if slot.probing.load(Acquire) {
                // Probe survived a full frame without any CPU touch → promote.
                let mut ok = true;
                for b in fb..fb + nb {
                    let m = &self.blocks[b];
                    let _g = m.lock.lock();
                    if !m.mapped.load(Acquire) {
                        continue;
                    }
                    if m.dirty_pages.load(Acquire) != 0 || !self.unmap_block(b) {
                        ok = false;
                        break;
                    }
                }
                slot.probing.store(false, Release);
                if ok {
                    slot.promoted.store(true, Release);
                    add(&self.c.promotions, 1);
                }
            } else if idle >= after {
                for b in fb..fb + nb {
                    let m = &self.blocks[b];
                    if !m.mapped.load(Acquire) {
                        continue;
                    }
                    let _g = m.lock.lock();
                    self.start_block_probe(b, f);
                }
                slot.probing.store(true, Release);
            }
        }
    }

    /// Elastic CLOCK sweep over clean blocks: probe first, evict only if the
    /// probe survived a whole frame. Dirty blocks are never touched.
    fn budget_pass(&self, f: u32) {
        let budget_blocks = self.cfg.ram_budget_bytes / BLOCK;
        let soft = (budget_blocks as f32 * self.cfg.soft_watermark) as usize;
        let low = (budget_blocks as f32 * self.cfg.low_watermark) as usize;
        if self.resident_blocks.load(Acquire) <= soft {
            return;
        }
        let n = self.nblocks;
        let mut hand = self.clock_hand.load(Acquire) % n;
        for _ in 0..n {
            let b = hand;
            hand = (hand + 1) % n;
            let m = &self.blocks[b];
            if !m.mapped.load(Acquire) || m.dirty_pages.load(Acquire) != 0 {
                continue;
            }
            if f.wrapping_sub(m.last_touch.load(Acquire)) <= 1 {
                continue;
            }
            let Some(_g) = m.lock.try_lock() else { continue };
            if !m.mapped.load(Acquire) || m.dirty_pages.load(Acquire) != 0 {
                continue;
            }
            if m.hot.swap(false, AcqRel) {
                continue; // second chance
            }
            if m.probing.load(Acquire) {
                if m.probe_frame.load(Acquire) != f && self.unmap_block(b) {
                    add(&self.c.budget_evictions, 1);
                }
            } else {
                self.start_block_probe(b, f);
            }
            if self.resident_blocks.load(Acquire) <= low {
                break;
            }
        }
        self.clock_hand.store(hand, Release);
    }

    fn telemetry(&self) -> Telemetry {
        let mut t = Telemetry::default();
        self.c.snapshot_into(&mut t);
        t.resident_bytes = (self.resident_blocks.load(Acquire) * BLOCK) as u64;
        t.budget_bytes = self.cfg.ram_budget_bytes as u64;
        t.slab_entries = self.slab.len() as u64;
        t.frame = self.frame.load(Acquire) as u64;
        t
    }
}

// ---------------------------------------------------------------------------
// Public pool
// ---------------------------------------------------------------------------

/// The translator. Thread-safe; share it with `Arc<UmaPool>`.
pub struct UmaPool {
    inner: Box<Inner>,
    veh_slot: Option<usize>,
    refill_thread: Option<JoinHandle<()>>,
}

impl UmaPool {
    pub fn new(cfg: PoolConfig, device: Option<Arc<dyn DeviceMemory>>) -> Result<Self, UmaError> {
        if cfg.size_bytes == 0 || cfg.size_bytes % BLOCK != 0 {
            return Err(UmaError::BadConfig("size_bytes must be a non-zero multiple of 64 KiB"));
        }
        if cfg.max_resources == 0 || cfg.ram_budget_bytes < BLOCK {
            return Err(UmaError::BadConfig("max_resources > 0 and ram_budget_bytes >= 64 KiB required"));
        }
        if !(0.0..=1.0).contains(&cfg.low_watermark) || cfg.low_watermark > cfg.soft_watermark || cfg.soft_watermark > 1.0 {
            return Err(UmaError::BadConfig("require 0 <= low_watermark <= soft_watermark <= 1"));
        }
        let si = sys::system_info();
        if si.dwPageSize as usize != PAGE || si.dwAllocationGranularity as usize != BLOCK {
            return Err(UmaError::BadConfig("requires 4 KiB pages and 64 KiB allocation granularity"));
        }
        let size = cfg.size_bytes;
        let nblocks = size / BLOCK;
        let process = unsafe { GetCurrentProcess() };

        let (base, api, device) = match cfg.mode {
            PoolMode::Unified => {
                let p = unsafe { VirtualAlloc(null_mut(), size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
                if p.is_null() {
                    return Err(UmaError::Os("VirtualAlloc(unified)", unsafe { GetLastError() }));
                }
                (p as *mut u8, None, None)
            }
            PoolMode::Discrete => {
                let dev = device.ok_or(UmaError::BadConfig("discrete mode needs a DeviceMemory"))?;
                if dev.size() < size {
                    return Err(UmaError::DeviceTooSmall);
                }
                let api = sys::placeholder_api().ok_or(UmaError::PlaceholderApiUnavailable)?;
                let p = unsafe {
                    (api.virtual_alloc2)(null_mut(), null_mut(), size, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, null_mut(), 0)
                } as *mut u8;
                if p.is_null() {
                    return Err(UmaError::OutOfAddressSpace);
                }
                // Split into one placeholder per 64 KiB block.
                for i in 0..nblocks.saturating_sub(1) {
                    let ok = unsafe { VirtualFree(p.add(i * BLOCK) as *mut c_void, BLOCK, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) != 0 };
                    if !ok {
                        let err = unsafe { GetLastError() };
                        unsafe {
                            for k in 0..i {
                                VirtualFree(p.add(k * BLOCK) as *mut c_void, 0, MEM_RELEASE);
                            }
                            VirtualFree(p.add(i * BLOCK) as *mut c_void, 0, MEM_RELEASE);
                        }
                        return Err(UmaError::Os("VirtualFree(split placeholder)", err));
                    }
                }
                (p, Some(api), Some(dev))
            }
        };

        let mut inner = Box::new(Inner {
            base,
            size,
            nblocks,
            mode: cfg.mode,
            device,
            api,
            process,
            pages: (0..size / PAGE).map(|_| AtomicU8::new(ST_DEVICE)).collect(),
            blocks: (0..nblocks).map(|_| BlockMeta::new()).collect(),
            resources: (0..cfg.max_resources).map(|_| ResourceSlot::new()).collect(),
            alloc: Mutex::new(BlockAllocator::new(nblocks)),
            slab: Slab::new(cfg.slab_capacity.max(1)),
            frame: AtomicU32::new(0),
            resident_blocks: AtomicUsize::new(0),
            clock_hand: AtomicUsize::new(0),
            map_readonly_ok: false,
            maint: Mutex::new(()),
            flush_scratch: Mutex::new(FlushScratch::new()),
            refill_mu: Mutex::new(false),
            refill_cv: Condvar::new(),
            c: Counters::default(),
            cfg,
        });

        let mut veh_slot = None;
        let mut refill_thread = None;
        if inner.mode == PoolMode::Discrete {
            inner.map_readonly_ok = inner.probe_readonly_upgrade();
            inner.refill_slab();
            let inner_addr = &*inner as *const Inner as usize;
            match veh::register(inner_addr as *const Inner) {
                Ok(s) => veh_slot = Some(s),
                Err(e) => {
                    drop(UmaPool { inner, veh_slot: None, refill_thread: None });
                    return Err(e);
                }
            }
            refill_thread = std::thread::Builder::new()
                .name("uma-slab-refill".into())
                .spawn(move || {
                    let inner = unsafe { &*(inner_addr as *const Inner) };
                    let mut stop = inner.refill_mu.lock().unwrap_or_else(|e| e.into_inner());
                    while !*stop {
                        stop = inner.refill_cv.wait(stop).unwrap_or_else(|e| e.into_inner());
                        if *stop {
                            break;
                        }
                        drop(stop);
                        inner.refill_slab();
                        stop = inner.refill_mu.lock().unwrap_or_else(|e| e.into_inner());
                    }
                })
                .ok();
        }
        Ok(UmaPool { inner, veh_slot, refill_thread })
    }

    pub fn mode(&self) -> PoolMode {
        self.inner.mode
    }

    /// True when blocks are mapped read-only directly (race-free path).
    pub fn race_free_mapping(&self) -> bool {
        self.inner.mode == PoolMode::Unified || self.inner.map_readonly_ok
    }

    pub fn create_resource(&self, size: usize) -> Result<ResourceId, UmaError> {
        self.inner.create_resource(size)
    }

    pub fn destroy_resource(&self, id: ResourceId) -> Result<(), UmaError> {
        self.inner.destroy_resource(id)
    }

    /// CPU pointer the application uses as if memory were unified.
    pub fn resource_ptr(&self, id: ResourceId) -> Result<*mut u8, UmaError> {
        let s = self.inner.slot(id)?;
        Ok(self.inner.block_addr(s.first_block.load(Acquire)))
    }

    /// Byte offset of the resource inside device memory.
    pub fn resource_device_offset(&self, id: ResourceId) -> Result<usize, UmaError> {
        Ok(self.inner.slot(id)?.first_block.load(Acquire) * BLOCK)
    }

    pub fn resource_size(&self, id: ResourceId) -> Result<usize, UmaError> {
        Ok(self.inner.slot(id)?.size.load(Acquire))
    }

    pub fn is_promoted(&self, id: ResourceId) -> Result<bool, UmaError> {
        Ok(self.inner.slot(id)?.promoted.load(Acquire))
    }

    /// Call after GPU work that wrote `[offset, offset+len)` of `id` completed.
    pub fn gpu_wrote(&self, id: ResourceId, offset: usize, len: usize) -> Result<(), UmaError> {
        self.inner.gpu_wrote(id, offset, len)
    }

    /// Call before submitting GPU work that reads CPU-written data.
    pub fn flush_cpu_writes(&self) -> FlushStats {
        self.inner.flush_cpu_writes()
    }

    /// Per-frame maintenance: promotion, elastic LRU, slab refill.
    pub fn end_frame(&self) {
        self.inner.end_frame()
    }

    pub fn telemetry(&self) -> Telemetry {
        self.inner.telemetry()
    }

    pub fn reset_telemetry(&self) {
        self.inner.c.reset();
        self.inner
            .c
            .peak_resident_bytes
            .store((self.inner.resident_blocks.load(Acquire) * BLOCK) as u64, Relaxed);
    }
}

impl Drop for UmaPool {
    fn drop(&mut self) {
        if let Some(h) = self.refill_thread.take() {
            {
                let mut stop = self.inner.refill_mu.lock().unwrap_or_else(|e| e.into_inner());
                *stop = true;
                self.inner.refill_cv.notify_all();
            }
            let _ = h.join();
        }
        if let Some(s) = self.veh_slot.take() {
            veh::unregister(s);
        }
        let inner = &*self.inner;
        unsafe {
            match inner.mode {
                PoolMode::Unified => {
                    VirtualFree(inner.base as *mut c_void, 0, MEM_RELEASE);
                }
                PoolMode::Discrete => {
                    if let Some(api) = inner.api {
                        for b in 0..inner.nblocks {
                            let m = &inner.blocks[b];
                            if m.mapped.load(Acquire) {
                                (api.unmap_view_of_file2)(inner.process, inner.block_addr(b) as *mut c_void, MEM_PRESERVE_PLACEHOLDER);
                                Inner::destroy_section(SlabEntry {
                                    section: m.section.load(Acquire),
                                    alias: m.alias.load(Acquire),
                                });
                            }
                        }
                    }
                    for b in 0..inner.nblocks {
                        VirtualFree(inner.block_addr(b) as *mut c_void, 0, MEM_RELEASE);
                    }
                    while let Some(e) = inner.slab.pop() {
                        Inner::destroy_section(e);
                    }
                }
            }
        }
    }
}
