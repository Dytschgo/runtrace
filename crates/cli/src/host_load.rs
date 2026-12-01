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

#[cfg(any(windows, test))]
const MIB: u64 = 1024 * 1024;
pub const WORKING_HEADROOM_MB: u32 = 512;

#[cfg(any(windows, test))]
fn memory_target(config: &BackgroundSync, total: u64, default_cap_mb: Option<u32>) -> u64 {
    config.min_available_memory_mb.map_or_else(
        || {
            let normal = (total / 100 * 15).max(2048 * MIB);
            default_cap_mb.map_or(normal, |mb| normal.min(u64::from(mb) * MIB))
        },
        |mb| u64::from(mb) * MIB,
    )
}

#[test]
fn recovery_and_in_flight_work_use_default_headroom_without_raising_the_target() {
    let mut config = BackgroundSync::default();
    let large = 64 * 1024 * MIB;
    let small = 8 * 1024 * MIB;
    assert!(memory_target(&config, large, None) > 9000 * MIB);
    assert_eq!(memory_target(&config, large, Some(2560)), 2560 * MIB);
    assert_eq!(memory_target(&config, small, Some(2560)), 2048 * MIB);
    assert_eq!(
        memory_target(&config, large, Some(WORKING_HEADROOM_MB)),
        512 * MIB
    );
    config.min_available_memory_mb = Some(12288);
    assert_eq!(memory_target(&config, large, Some(512)), 12288 * MIB);
}

#[cfg(windows)]
pub fn busy(
    config: &BackgroundSync,
    sample_cpu: bool,
    default_cap_mb: Option<u32>,
) -> Option<DeferReason> {
    use std::time::Duration;

    if !config.enabled {
        return None;
    }
    // Check cheap signals first, including on project boundaries. CPU is
    // sampled before the pass so the import's own work cannot trip the gate.
    if let Some(reason) = windows::quick_check(config, default_cap_mb) {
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
    if let Some(reason) = windows::quick_check(config, default_cap_mb) {
        return Some(reason);
    }
    match before.within_limit(after, config.max_cpu_percent) {
        Some(true) => None,
        Some(false) => Some(DeferReason::CpuBusy),
        None => Some(DeferReason::LoadUnavailable),
    }
}

#[cfg(not(windows))]
pub fn busy(_: &BackgroundSync, _: bool, _: Option<u32>) -> Option<DeferReason> {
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

    pub(super) fn quick_check(
        config: &BackgroundSync,
        default_cap_mb: Option<u32>,
    ) -> Option<DeferReason> {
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
            let minimum = memory_target(config, memory.ullTotalPhys, default_cap_mb);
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
