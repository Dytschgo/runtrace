use serde::Serialize;
use t3ui_core::config::BackgroundSync;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum DeferReason {
    UserActive,
    CpuBusy,
    MemoryPressure,
    LoadUnavailable,
    TimeBudget,
}

/// After a sustained deferral, the default physical-memory target can shrink
/// to the writer's budget plus headroom. An explicit operator floor remains
/// in force. Inside a pass, this also keeps the writer from tripping the soft
/// target with allocations already admitted at the start of the pass.
pub fn collection_limits(
    config: &BackgroundSync,
    memory_mb: u32,
    use_headroom: bool,
) -> BackgroundSync {
    let mut limits = config.clone();
    if use_headroom && limits.min_available_memory_mb.is_none() {
        limits.min_available_memory_mb = Some(memory_mb.saturating_add(512).max(2048));
    }
    limits
}

#[test]
fn recovery_lowers_the_default_memory_target_but_keeps_an_explicit_floor() {
    let mut config = BackgroundSync::default();
    assert_eq!(
        collection_limits(&config, 2048, false).min_available_memory_mb,
        None
    );
    assert_eq!(
        collection_limits(&config, 2048, true).min_available_memory_mb,
        Some(2560)
    );
    config.min_available_memory_mb = Some(12288);
    assert_eq!(
        collection_limits(&config, 2048, true).min_available_memory_mb,
        Some(12288)
    );
}

#[cfg(windows)]
pub fn busy(config: &BackgroundSync, sample_cpu: bool) -> Option<DeferReason> {
    use std::time::Duration;

    if !config.enabled {
        return None;
    }
    // Check cheap signals first, including on project boundaries. CPU is
    // sampled before the pass so the import's own work cannot trip the gate.
    if let Some(reason) = windows::quick_check(config) {
        return Some(reason);
    }
    if !sample_cpu || config.max_cpu_percent == 100 {
        return None;
    }
    let Some(before) = windows::cpu_times() else {
        return Some(DeferReason::LoadUnavailable);
    };
    std::thread::sleep(Duration::from_millis(500));
    let Some(after) = windows::cpu_times() else {
        return Some(DeferReason::LoadUnavailable);
    };
    if let Some(reason) = windows::quick_check(config) {
        return Some(reason);
    }
    match before.within_limit(after, config.max_cpu_percent) {
        Some(true) => None,
        Some(false) => Some(DeferReason::CpuBusy),
        None => Some(DeferReason::LoadUnavailable),
    }
}

#[cfg(not(windows))]
pub fn busy(_: &BackgroundSync, _: bool) -> Option<DeferReason> {
    None
}

#[cfg(windows)]
mod windows {
    use super::*;
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            SystemInformation::{GetTickCount, GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::GetSystemTimes,
        },
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };

    pub(super) fn quick_check(config: &BackgroundSync) -> Option<DeferReason> {
        if config.idle_seconds > 0 {
            let mut input = LASTINPUTINFO {
                cbSize: size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            // The struct is initialized and remains valid through the call.
            if unsafe { GetLastInputInfo(&mut input) } == 0 {
                return Some(DeferReason::LoadUnavailable);
            }
            let idle_ms = unsafe { GetTickCount() }.wrapping_sub(input.dwTime);
            if idle_ms < config.idle_seconds * 1000 {
                return Some(DeferReason::UserActive);
            }
        }
        if config.min_available_memory_mb != Some(0) {
            let mut memory = MEMORYSTATUSEX {
                dwLength: size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            // The struct is initialized and remains valid through the call.
            if unsafe { GlobalMemoryStatusEx(&mut memory) } == 0 {
                return Some(DeferReason::LoadUnavailable);
            }
            const MIB: u64 = 1024 * 1024;
            let minimum = match config.min_available_memory_mb {
                Some(mib) => u64::from(mib) * MIB,
                None => (memory.ullTotalPhys / 100 * 15).max(2048 * MIB),
            };
            if memory.ullAvailPhys < minimum {
                return Some(DeferReason::MemoryPressure);
            }
        }
        None
    }

    pub(super) struct CpuTimes {
        idle: u64,
        total: u64,
    }

    impl CpuTimes {
        pub(super) fn within_limit(self, later: Self, limit: u8) -> Option<bool> {
            let total = later.total.checked_sub(self.total)?;
            let idle = later.idle.checked_sub(self.idle)?;
            let busy = total.checked_sub(idle)?;
            (total > 0).then(|| 100 * u128::from(busy) <= u128::from(limit) * u128::from(total))
        }
    }

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let mut idle = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // The three initialized output structs remain valid through the call.
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        // Kernel time includes idle time.
        Some(CpuTimes {
            idle: ticks(idle),
            total: ticks(kernel).checked_add(ticks(user))?,
        })
    }
}
