//! Thread priority and active-session timer resolution: never above the game (PRD §3).

use std::sync::Mutex;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
};

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
    fn timeEndPeriod(uperiod: u32) -> u32;
}

static HIGH_RES_USERS: Mutex<usize> = Mutex::new(0);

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
        let mut n = HIGH_RES_USERS.lock().unwrap();
        if *n == 0 {
            unsafe {
                let _ = timeBeginPeriod(1);
                let _ = set_power_throttling(false);
            }
        }
        *n += 1;
        Self
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        let mut n = HIGH_RES_USERS.lock().unwrap();
        *n = n.saturating_sub(1);
        if *n == 0 {
            unsafe {
                let _ = timeEndPeriod(1);
                let _ = set_power_throttling(true);
            }
        }
    }
}

/// `allowed` hands the decision back to Windows. On Windows 10 / 11 before 22H2,
/// `IGNORE_TIMER_RESOLUTION` is rejected with `ERROR_INVALID_PARAMETER`, so fall back to
/// disabling `EXECUTION_SPEED` alone instead of failing the whole opt-out.
fn set_power_throttling(allowed: bool) -> windows::core::Result<()> {
    let apply = |control_mask: u32| -> windows::core::Result<()> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: control_mask,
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
    };
    if allowed {
        apply(0)
    } else {
        apply(
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        )
        .or_else(|_| apply(PROCESS_POWER_THROTTLING_EXECUTION_SPEED))
    }
}

/// For threads a viewer sees or hears: capture, encode, network, audio.
///
/// They run at NORMAL, the same level as the game and never above it (so no MMCSS, PRD §7). They
/// used to be BELOW_NORMAL, but Windows does not run those at all while busier NORMAL threads fill
/// every core. Measured with one busy thread per core: 0 fps for up to 4.7 s and more than half the
/// audio missing, against a steady 60 fps and no gaps at NORMAL. They use about 1% CPU in total.
pub fn streaming(_role: &str) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    }
}

/// For background work nobody notices being late.
pub fn below_normal(_role: &str) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn streaming_threads_run_level_with_the_game() {
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        std::thread::spawn(|| {
            let level = || unsafe { GetThreadPriority(GetCurrentThread()) };
            super::below_normal("test");
            assert_eq!(level(), THREAD_PRIORITY_BELOW_NORMAL.0);
            super::streaming("test");
            assert_eq!(level(), THREAD_PRIORITY_NORMAL.0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn windows_accepts_the_throttling_opt_out() {
        super::set_power_throttling(false).unwrap();
        super::set_power_throttling(true).unwrap();
    }
}
