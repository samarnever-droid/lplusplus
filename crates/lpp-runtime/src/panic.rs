//! The runtime panic path (Phase 6B.2).
//!
//! Mirrors the v1 C `lpp_panic`: flush stdout, print the banner to stderr,
//! then `exit(101)`. It is internal to the runtime — generated objects
//! reach it only through the runtime's own bounds checks (the C symbol is
//! variadic and not part of the `c_shim` link surface), so this is a plain
//! Rust `-> !` function rather than an exported C ABI entry.

use std::io::Write;

/// Print the C-style panic banner and terminate with exit code 101.
///
/// The banner format matches `lpp_runtime.c::lpp_panic` so differential
/// gates can compare stderr between the two runtimes.
pub fn runtime_panic(reason: &str) -> ! {
    let _ = std::io::stdout().flush();
    let mut err = std::io::stderr();
    let _ = writeln!(
        err,
        "\n==================================================================="
    );
    let _ = writeln!(err, "\u{1f4a5} L++ RUNTIME PANIC");
    let _ = writeln!(
        err,
        "==================================================================="
    );
    let _ = writeln!(err, "Reason: {reason}");
    if std::env::var("LPP_BACKTRACE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("full")) {
        let bt = std::backtrace::Backtrace::force_capture();
        let _ = writeln!(err, "Backtrace:\n{bt}");
    }
    let _ = writeln!(
        err,
        "===================================================================\n"
    );
    let _ = err.flush();
    let _ = std::io::stdout().flush();
    std::process::exit(101);
}

/// Generated code's integer division/modulo-by-zero guard target:
/// the defined L++ panic (the MIR oracle's `DivisionByZero`), never
/// a hardware trap. Exported because generated objects call it
/// directly, unlike the internal [`runtime_panic`].
#[unsafe(no_mangle)]
pub extern "C" fn lpp_panic_div_zero() -> ! {
    runtime_panic("integer division by zero")
}

#[cfg(unix)]
extern "C" fn safe_fault_sigaction(
    _sig: libc::c_int,
    info: *mut libc::siginfo_t,
    _ucontext: *mut libc::c_void,
) {
    let addr = if !info.is_null() {
        unsafe { (*info).si_addr() as usize }
    } else {
        0
    };
    let msg = crate::safe_heap::classify_fault_message(addr);
    unsafe {
        let _ = libc::write(libc::STDOUT_FILENO, msg.as_ptr().cast(), msg.len());
        libc::_exit(99);
    }
}

/// Install a hardware fault handler (`SIGSEGV`/`SIGBUS` via `SA_SIGINFO`) that
/// classifies NULL, stack OOB, heap OOB guard-page, and quarantined-page UAF
/// faults and terminates with exit code `99`.
#[unsafe(no_mangle)]
pub extern "C" fn lpp_install_uaf_trap() {
    #[cfg(unix)]
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = safe_fault_sigaction as *const () as libc::sighandler_t;
        libc::sigemptyset(&raw mut sa.sa_mask);
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigaction(libc::SIGSEGV, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGBUS, &raw const sa, std::ptr::null_mut());
    }
}
