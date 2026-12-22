//! Noticing termination signals (miniwdl's `TerminationSignalFlag`): the first
//! SIGTERM, SIGQUIT, SIGINT or SIGHUP is recorded for the driver to act on.
//! A second one means "now": what's being stopped stops getting time to.

use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

static RECEIVED: AtomicI32 = AtomicI32::new(0);
static COUNT: AtomicU32 = AtomicU32::new(0);
/// The signals whose handlers are ours, as bits (1 << signal).
static INSTALLED: AtomicU32 = AtomicU32::new(0);

const SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGQUIT, libc::SIGINT, libc::SIGHUP];

extern "C" fn handle(sig: libc::c_int) {
    let _ = RECEIVED.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    COUNT.fetch_add(1, Ordering::SeqCst);
}

/// Install the handlers. A SIGHUP that we were started ignoring stays ignored
/// (as under `nohup`, which is there so that the run outlives the terminal).
pub fn install() {
    for sig in SIGNALS {
        // SAFETY: the handler only touches atomics, which is async-signal-safe,
        // and the structs are valid for sigaction to read and write.
        unsafe {
            if sig == libc::SIGHUP {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) == 0
                    && old.sa_sigaction == libc::SIG_IGN
                {
                    continue;
                }
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART;
            if libc::sigaction(sig, &action, std::ptr::null_mut()) == 0 {
                INSTALLED.fetch_or(1 << sig, Ordering::SeqCst);
            }
        }
    }
}

/// Give the signals `install` took back their default actions.
pub fn restore() {
    let installed = INSTALLED.swap(0, Ordering::SeqCst);
    for sig in SIGNALS {
        if installed & (1 << sig) != 0 {
            // SAFETY: SIG_DFL is a valid disposition for these signals.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
    }
}

/// The first signal received, if any.
pub fn received() -> Option<i32> {
    match RECEIVED.load(Ordering::SeqCst) {
        0 => None,
        s => Some(s),
    }
}

/// Whether more than one signal has come: whoever sent them isn't waiting.
pub fn repeated() -> bool {
    COUNT.load(Ordering::SeqCst) > 1
}
