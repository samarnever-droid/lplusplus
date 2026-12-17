use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static PENDING: AtomicU8 = AtomicU8::new(0);

extern "C" fn record_signal(signal: libc::c_int) {
    for (index, candidate) in SIGNALS.into_iter().enumerate() {
        if candidate == signal {
            PENDING.fetch_or(1 << index, Ordering::Relaxed);
            break;
        }
    }
}

struct Handlers(Vec<(libc::c_int, libc::sigaction)>);

impl Handlers {
    fn install() -> io::Result<Self> {
        PENDING.store(0, Ordering::Relaxed);
        let mut handlers = Self(Vec::with_capacity(SIGNALS.len()));
        for signal in SIGNALS {
            // SAFETY: Both structures are valid writable storage for sigaction;
            // the handler performs only a lock-free atomic operation.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut previous: libc::sigaction = std::mem::zeroed();
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_sigaction = record_signal as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                if libc::sigaction(signal, &action, &mut previous) == -1 {
                    return Err(io::Error::last_os_error());
                }
                handlers.0.push((signal, previous));
            }
        }
        Ok(handlers)
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (signal, previous) in &self.0 {
            // SAFETY: Each action was returned by sigaction for this signal.
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}

pub(crate) fn run(exe: &Path) -> io::Result<ExitStatus> {
    let _handlers = Handlers::install()?;
    let mut child = crate::compile::retry_executable(|| Command::new(exe).spawn())?;
    // Leave the child in the foreground process group so it can use the terminal.
    // Only this thread reaps it; the PID cannot be reused while we forward signals.
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let pending = PENDING.swap(0, Ordering::Relaxed);
        for (index, signal) in SIGNALS.into_iter().enumerate() {
            if pending & (1 << index) != 0 {
                // SAFETY: This PID belongs to our unreaped child.
                unsafe { libc::kill(child.id() as libc::pid_t, signal) };
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
