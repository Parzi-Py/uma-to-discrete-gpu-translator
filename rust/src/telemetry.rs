//! Lock-free telemetry counters (safe to bump from exception context).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[inline]
pub fn add(c: &AtomicU64, v: u64) {
    c.fetch_add(v, Relaxed);
}

#[inline]
pub fn max(c: &AtomicU64, v: u64) {
    c.fetch_max(v, Relaxed);
}

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        #[derive(Default)]
        pub struct Counters { $(pub $name: AtomicU64,)* }

        /// Plain snapshot, `#[repr(C)]` so it can cross the C ABI unchanged.
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct Telemetry {
            $(pub $name: u64,)*
            pub resident_bytes: u64,
            pub budget_bytes: u64,
            pub slab_entries: u64,
            pub frame: u64,
        }

        impl Counters {
            pub fn snapshot_into(&self, t: &mut Telemetry) { $(t.$name = self.$name.load(Relaxed);)* }
            pub fn reset(&self) { $(self.$name.store(0, Relaxed);)* }
        }

        impl Telemetry {
            pub fn to_json(&self) -> String {
                let mut s = String::from("{");
                $( s.push_str(&format!("\"{}\":{},", stringify!($name), self.$name)); )*
                s.push_str(&format!(
                    "\"resident_bytes\":{},\"budget_bytes\":{},\"slab_entries\":{},\"frame\":{},\"avg_fault_us\":{:.3}}}",
                    self.resident_bytes, self.budget_bytes, self.slab_entries, self.frame, self.avg_fault_us()
                ));
                s
            }
        }
    };
}

counters!(
    faults,
    read_faults,
    write_faults,
    probe_faults,
    spurious_faults,
    fault_ns_total,
    fault_ns_max,
    bytes_device_to_cpu,
    bytes_cpu_to_device,
    block_maps,
    evictions,
    budget_evictions,
    hot_refaults,
    promotions,
    demotions,
    probes_started,
    gpu_write_calls,
    gpu_writes_skipped_promoted,
    gpu_write_conflicts,
    flush_calls,
    flush_ns_total,
    flushed_pages,
    protect_calls,
    slab_hits,
    slab_misses,
    map_failures,
    peak_resident_bytes,
    budget_overshoot_peak_bytes,
);

impl Telemetry {
    pub fn avg_fault_us(&self) -> f64 {
        if self.faults == 0 {
            0.0
        } else {
            self.fault_ns_total as f64 / self.faults as f64 / 1000.0
        }
    }
}
