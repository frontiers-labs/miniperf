//! The host facilities every source is written against.
//!
//! This module is the only place in the profiler where the operating system
//! selects code at compile time. Everything above it — sources, scenarios, the
//! CLI — calls the same functions on every target and finds out at runtime what
//! the host can do: an unsupported facility returns `None`, an empty result, or
//! an `Unsupported` error, and the program still compiles.

use crate::sink::ProcAddr;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use unsupported as imp;

/// One process observed in `/proc`-style process accounting.
#[derive(Clone, Debug, Default)]
pub struct ProcessStat {
    /// Process identifier.
    pub pid: u32,
    /// Parent process identifier.
    pub ppid: u32,
    /// Single-letter process state; `Z` for a zombie.
    pub state: u8,
    /// Command name.
    pub command: String,
    /// Start time in clock ticks, which disambiguates recycled PIDs.
    pub start_ticks: u64,
    /// User CPU time in clock ticks.
    pub user_ticks: u64,
    /// System CPU time in clock ticks.
    pub system_ticks: u64,
    /// Minor page faults taken so far.
    pub minor_faults: u64,
    /// Major page faults taken so far.
    pub major_faults: u64,
    /// Resident set size in pages.
    pub rss_pages: i64,
}

/// Byte and call counts from a process's I/O accounting.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessIo {
    /// Bytes read, including from page cache.
    pub read_bytes: u64,
    /// Bytes written.
    pub write_bytes: u64,
    /// Read syscalls issued.
    pub read_calls: u64,
    /// Write syscalls issued.
    pub write_calls: u64,
}

/// Context switches a process has taken.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessContext {
    /// Switches the process asked for.
    pub voluntary: u64,
    /// Switches the scheduler forced.
    pub involuntary: u64,
}

/// Every process descended from `root_pid`, `root_pid` included.
///
/// `None` where the host exposes no process tree; callers then measure the
/// root process alone and say so in their status.
pub fn process_tree(root_pid: u32) -> Option<Vec<ProcessStat>> {
    imp::process_tree(root_pid)
}

/// Whether this host exposes a process tree at all, without walking it.
pub fn process_tree_supported() -> bool {
    imp::process_tree_supported()
}

/// I/O accounting for one process, all zero where the host does not report it.
pub fn process_io(pid: u32) -> ProcessIo {
    imp::process_io(pid)
}

/// Context-switch counts for one process, all zero where unreported.
pub fn process_context(pid: u32) -> ProcessContext {
    imp::process_context(pid)
}

/// Whether the process is still alive.
pub fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Executable mappings of a live process, for symbolization.
///
/// Empty when the process is gone or the host exposes no mapping interface.
pub fn process_modules(pid: u32) -> Vec<ProcAddr> {
    imp::process_modules(pid)
}

/// Identifier of the calling thread as the kernel reports it.
pub fn current_thread_id() -> u64 {
    imp::current_thread_id()
}

/// Clock ticks per second, for turning `ProcessStat` times into seconds.
pub fn ticks_per_second() -> f64 {
    unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64
}

/// Page size in bytes, for turning `rss_pages` into bytes.
pub fn page_size() -> f64 {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as f64
}

/// RAII guard that catches `SIGINT` and `SIGTERM` via an async-signal-safe
/// atomic flag so recordings and stat sessions can stop counters and flush
/// results cleanly instead of exiting abruptly.
pub struct InterruptGuard {
    #[cfg(unix)]
    prev_sigint: libc::sigaction,
    #[cfg(unix)]
    prev_sigterm: libc::sigaction,
}

#[cfg(unix)]
static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_interrupt_signal(_sig: libc::c_int) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

impl InterruptGuard {
    /// Install `SIGINT` and `SIGTERM` handlers and clear any prior flag.
    pub fn install() -> Self {
        #[cfg(unix)]
        unsafe {
            INTERRUPTED.store(false, std::sync::atomic::Ordering::SeqCst);
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_interrupt_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;

            let mut prev_sigint: libc::sigaction = std::mem::zeroed();
            let mut prev_sigterm: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGINT, &action, &mut prev_sigint);
            libc::sigaction(libc::SIGTERM, &action, &mut prev_sigterm);
            InterruptGuard {
                prev_sigint,
                prev_sigterm,
            }
        }
        #[cfg(not(unix))]
        {
            InterruptGuard {}
        }
    }

    /// Whether `SIGINT` or `SIGTERM` has been received since installation.
    pub fn is_interrupted(&self) -> bool {
        #[cfg(unix)]
        {
            INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::sigaction(libc::SIGINT, &self.prev_sigint, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.prev_sigterm, std::ptr::null_mut());
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported {
    use super::{ProcessContext, ProcessIo, ProcessStat};
    use crate::sink::ProcAddr;

    pub(super) fn process_tree(_root_pid: u32) -> Option<Vec<ProcessStat>> {
        None
    }

    pub(super) fn process_tree_supported() -> bool {
        false
    }

    pub(super) fn process_io(_pid: u32) -> ProcessIo {
        ProcessIo::default()
    }

    pub(super) fn process_context(_pid: u32) -> ProcessContext {
        ProcessContext::default()
    }

    pub(super) fn process_modules(_pid: u32) -> Vec<ProcAddr> {
        Vec::new()
    }

    pub(super) fn current_thread_id() -> u64 {
        0
    }
}
