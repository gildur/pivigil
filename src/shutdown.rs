//! Process-wide termination flag for orderly camera and recording cleanup.
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    // A lock-free atomic store is signal-safe; cleanup stays in the main loop.
    QUIT.store(true, Ordering::Relaxed);
}

/// Install once at startup, before camera threads are created.
pub fn install() -> Result<&'static AtomicBool> {
    // SAFETY: zero initializes the Linux sigaction structure before its fields are set.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = request_shutdown as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: action owns a writable signal mask.
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
        return Err(std::io::Error::last_os_error()).context("initialize shutdown signal mask");
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: action contains a valid C handler backed by a process-lifetime atomic.
        // This executable owns these signal dispositions for the rest of its lifetime.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("install shutdown handler for signal {signal}"));
        }
    }
    Ok(&QUIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termination_signals_request_shutdown() {
        const SIGNAL_ENV: &str = "PIVIGIL_TEST_SHUTDOWN_SIGNAL";
        if let Ok(signal) = std::env::var(SIGNAL_ENV) {
            let signal: libc::c_int = signal.parse().unwrap();
            let quit = install().unwrap();
            crate::process_guard::install().unwrap();
            assert!(!quit.load(Ordering::Relaxed));
            for _ in 0..2 {
                std::thread::spawn(move || {
                    // SAFETY: both tested signals have the installed shutdown handler.
                    assert_eq!(unsafe { libc::raise(signal) }, 0);
                })
                .join()
                .unwrap();
                assert!(quit.load(Ordering::Relaxed));
                quit.store(false, Ordering::Relaxed);
            }
            return;
        }

        // Signal dispositions and the process guard must not affect other tests.
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "shutdown::tests::termination_signals_request_shutdown",
                ])
                .env(SIGNAL_ENV, signal.to_string())
                .status()
                .unwrap();
            assert!(status.success(), "shutdown signal {signal}: {status}");
        }
    }
}
