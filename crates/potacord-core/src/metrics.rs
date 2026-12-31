use crate::models::RuntimeMetrics;
use std::time::Instant;

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    fn ft_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    pub fn sample_memory_mb() -> f32 {
        unsafe {
            let mut counters = PROCESS_MEMORY_COUNTERS::default();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb).is_ok() {
                counters.WorkingSetSize as f32 / (1024.0 * 1024.0)
            } else {
                0.0
            }
        }
    }

    pub fn sample_cpu_100ns() -> u64 {
        unsafe {
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .is_ok()
            {
                ft_to_u64(kernel).saturating_add(ft_to_u64(user))
            } else {
                0
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn sample_memory_mb() -> f32 {
        0.0
    }
    pub fn sample_cpu_100ns() -> u64 {
        0
    }
}

pub struct MetricsSampler {
    last_time: Instant,
    last_cpu_100ns: u64,
    num_cpus: f32,
    latest: RuntimeMetrics,
}

impl Default for MetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsSampler {
    pub fn new() -> Self {
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f32)
            .unwrap_or(1.0)
            .max(1.0);
        Self {
            last_time: Instant::now(),
            last_cpu_100ns: imp::sample_cpu_100ns(),
            num_cpus,
            latest: RuntimeMetrics {
                ram_mb: imp::sample_memory_mb(),
                cpu_percent: 0.0,
            },
        }
    }

    /// Samples at most once per second to keep overhead effectively zero.
    pub fn poll(&mut self) -> RuntimeMetrics {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_time);
        if elapsed.as_millis() < 1000 {
            return self.latest;
        }
        let cpu_now = imp::sample_cpu_100ns();
        let delta_cpu_s = (cpu_now.saturating_sub(self.last_cpu_100ns) as f64) * 1e-7;
        let wall_s = elapsed.as_secs_f64().max(0.001);
        let pct = ((delta_cpu_s / wall_s) * 100.0 / (self.num_cpus as f64)) as f32;

        self.last_time = now;
        self.last_cpu_100ns = cpu_now;
        self.latest = RuntimeMetrics {
            ram_mb: imp::sample_memory_mb(),
            cpu_percent: pct.clamp(0.0, 100.0),
        };
        self.latest
    }
}
