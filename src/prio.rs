//! Thread priority and active-session timer resolution: the game always wins (PRD §3).

use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

static HIGH_RES_USERS: AtomicUsize = AtomicUsize::new(0);

/// RAII guard for 1 ms Windows timer resolution. Held ONLY while actively streaming, watching, or
/// in a voice call — never when idle in the tray — so `recv_timeout` and WebRTC pacing fire on
/// 1 ms boundaries instead of Windows' default 15.6 ms quantum.
///
/// It also opts out of Windows 11 power throttling. Without that, AMD's encoder can take three
/// 15.6 ms ticks per frame even with `timeBeginPeriod`, and a 60 fps stream drops to 20 (measured
/// on an RX 9070 XT: p50 46 ms per frame, 5 ms with the opt-out).
pub struct HighResTimer;

impl HighResTimer {
    pub fn acquire() -> Self {
        if HIGH_RES_USERS.fetch_add(1, Ordering::AcqRel) == 0 {
            unsafe {
                let _ = timeBeginPeriod(1);
                let _ = set_power_throttling(false);
            }
        }
        Self
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if HIGH_RES_USERS.fetch_sub(1, Ordering::AcqRel) == 1 {
            unsafe {
                let _ = timeEndPeriod(1);
                let _ = set_power_throttling(true);
            }
        }
    }
}

/// `allowed` hands the decision back to Windows. Windows 10 before 2004 and 11 before 22H2 may refuse;
/// streaming still works there.
fn set_power_throttling(allowed: bool) -> windows::core::Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if allowed {
            0
        } else {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
        },
        StateMask: 0,
    };
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    }
}

pub fn below_normal(_role: &str) {
    // MMCSS was considered (PRD §7) but its "Capture" task boosts priority above normal, which
    // competes with the game; plain BELOW_NORMAL is what we want. The GPU encoder block does the work.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_accepts_the_throttling_opt_out() {
        super::set_power_throttling(false).unwrap();
        super::set_power_throttling(true).unwrap();
    }
}
