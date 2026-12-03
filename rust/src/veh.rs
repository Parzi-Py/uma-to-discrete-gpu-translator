//! Process-wide Vectored Exception Handler and pool registry.
//!
//! Lifetime safety: each slot has its own static in-flight counter. The
//! handler increments it *before* loading the pool pointer (SeqCst), and
//! `unregister` nulls the pointer and waits for the counter to drain, so a
//! pool can never be freed while a handler is still using it.

use crate::pool::{Inner, UmaError};
use crate::sys::*;
use core::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::*};
use std::sync::Once;

pub const MAX_POOLS: usize = 64;

static SLOTS: [AtomicPtr<Inner>; MAX_POOLS] = [const { AtomicPtr::new(null_mut()) }; MAX_POOLS];
static INFLIGHT: [AtomicUsize; MAX_POOLS] = [const { AtomicUsize::new(0) }; MAX_POOLS];
static INSTALL: Once = Once::new();
static HANDLER: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub(crate) fn register(p: *const Inner) -> Result<usize, UmaError> {
    INSTALL.call_once(|| unsafe {
        let h = AddVectoredExceptionHandler(1, Some(handler));
        HANDLER.store(h, SeqCst);
    });
    if HANDLER.load(SeqCst).is_null() {
        return Err(UmaError::Os("AddVectoredExceptionHandler", unsafe { GetLastError() }));
    }
    for (i, s) in SLOTS.iter().enumerate() {
        if s.compare_exchange(null_mut(), p as *mut Inner, SeqCst, SeqCst).is_ok() {
            return Ok(i);
        }
    }
    Err(UmaError::TooManyPools)
}

pub(crate) fn unregister(i: usize) {
    SLOTS[i].store(null_mut(), SeqCst);
    while INFLIGHT[i].load(SeqCst) != 0 {
        std::thread::yield_now();
    }
}

unsafe extern "system" fn handler(ep: *mut EXCEPTION_POINTERS) -> i32 {
    if ep.is_null() || (*ep).ExceptionRecord.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let rec = &*(*ep).ExceptionRecord;
    if rec.ExceptionCode != STATUS_ACCESS_VIOLATION || rec.NumberParameters < 2 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // 0 = read, 1 = write, 8 = DEP/execute (never ours)
    let kind = rec.ExceptionInformation[0];
    if kind > 1 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let addr = rec.ExceptionInformation[1];

    for i in 0..MAX_POOLS {
        if SLOTS[i].load(Relaxed).is_null() {
            continue;
        }
        INFLIGHT[i].fetch_add(1, SeqCst);
        let p = SLOTS[i].load(SeqCst);
        let mut result = None;
        if !p.is_null() {
            let inner = &*p;
            if inner.contains(addr) {
                result = Some(inner.on_fault(addr, kind == 1));
            }
        }
        INFLIGHT[i].fetch_sub(1, SeqCst);
        if let Some(handled) = result {
            return if handled { EXCEPTION_CONTINUE_EXECUTION } else { EXCEPTION_CONTINUE_SEARCH };
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}
