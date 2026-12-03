//! # uma-translator v0.1
//!
//! Translates a *unified memory* model (console-style: one address space shared
//! by CPU and GPU) onto PCs with separate RAM + VRAM, following the QA-approved
//! architecture: 2 hardware routes, cheap placeholder reservation, per-resource
//! runtime promotion, elastic LRU over clean blocks only, and fixed 64 KiB
//! synchronization granularity.
//!
//! Typical frame loop for the host (hook / emulator):
//! ```text
//! let p = pool.resource_ptr(id)?;        // hand this pointer to "console" code
//! ... CPU code reads/writes p freely ...  // faults are handled transparently
//! pool.flush_cpu_writes();               // before submitting GPU work
//! ... GPU work runs on device memory ...
//! pool.gpu_wrote(id, off, len)?;         // after the GPU fence signals
//! pool.end_frame();                      // promotion + LRU + slab refill
//! ```

#[cfg(not(windows))]
compile_error!("uma-translator v0.1 implements the Windows backend only (Linux memfd + SIGSEGV backend planned for v0.2).");

mod spin;
mod sys;
mod veh;

pub mod backend;
pub mod d3d12_device;
pub mod device;
pub mod ffi;
pub mod pool;
pub mod telemetry;

pub use backend::{detect, BackendInfo};
pub use d3d12_device::D3D12DeviceMemory;
pub use device::{DeviceMemory, SimulatedDiscreteDevice};
pub use pool::{FlushStats, PoolConfig, PoolMode, ResourceId, UmaError, UmaPool, BLOCK, PAGE};
pub use sys::{process_metrics, ProcessMetrics};
pub use telemetry::Telemetry;
