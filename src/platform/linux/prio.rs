//! Thread priority and active-session timer resolution: the game always wins (PRD §3).

/// RAII guard for high-resolution timers. Linux timers are already fine-grained: no-op.
pub struct HighResTimer;

impl HighResTimer {
    pub fn acquire() -> Self {
        Self
    }
}

/// Capture, encode, network and audio threads. Unlike Windows' BELOW_NORMAL, a niced thread always
/// keeps a share of the CPU, so these stay behind the game here.
pub fn streaming(role: &str) {
    below_normal(role);
}

/// Lowers the *calling thread's* priority (nice 10) so the foreground game wins the CPU.
pub fn below_normal(_role: &str) {
    // SAFETY: gettid has no preconditions; on Linux setpriority(PRIO_PROCESS, tid) affects that
    // single thread only. Errors (e.g. RLIMIT_NICE) are ignored on purpose.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        let _ = libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
}
