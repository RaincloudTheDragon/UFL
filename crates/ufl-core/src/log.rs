//! Colored stderr logging for `cargo run` / console hosts (ANSI; VT enabled on Windows).

use std::fmt::Display;
use std::io::Write;
use std::sync::Once;

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";
const BRIGHT_RED: &str = "\x1b[91m";
const BRIGHT_GREEN: &str = "\x1b[92m";
const BRIGHT_YELLOW: &str = "\x1b[93m";
const BRIGHT_BLUE: &str = "\x1b[94m";
const BRIGHT_MAGENTA: &str = "\x1b[95m";
const BRIGHT_CYAN: &str = "\x1b[96m";

/// Stable palette so parallel workers stay visually distinct in interleaved output.
const WORKER_COLORS: &[&str] = &[
    CYAN,
    MAGENTA,
    YELLOW,
    GREEN,
    BLUE,
    BRIGHT_CYAN,
    BRIGHT_MAGENTA,
    BRIGHT_YELLOW,
    BRIGHT_GREEN,
    BRIGHT_BLUE,
];

static ANSI_READY: Once = Once::new();

/// Enable ANSI escape processing on Windows consoles (no-op elsewhere / if not a console).
pub fn enable_ansi() {
    ANSI_READY.call_once(|| {
        #[cfg(windows)]
        enable_windows_vt();
    });
}

#[cfg(windows)]
fn enable_windows_vt() {
    // ENABLE_VIRTUAL_TERMINAL_PROCESSING so Windows Terminal / conhost render colors.
    extern "system" {
        fn GetStdHandle(n_std_handle: i32) -> *mut std::ffi::c_void;
        fn GetConsoleMode(h_console: *mut std::ffi::c_void, lp_mode: *mut u32) -> i32;
        fn SetConsoleMode(h_console: *mut std::ffi::c_void, dw_mode: u32) -> i32;
    }
    const STD_ERROR_HANDLE: i32 = -12;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    // SAFETY: standard Win32 console handles; failure just leaves colors off.
    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        if handle.is_null() || handle == (-1isize as *mut _) {
            return;
        }
        let mut mode = 0u32;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return;
        }
        let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
    }
}

fn worker_color(name: &str) -> &'static str {
    let hash = name.bytes().fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    WORKER_COLORS[(hash as usize) % WORKER_COLORS.len()]
}

fn paint_body(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.starts_with("warn") || lower.contains("skip tool") {
        format!("{YELLOW}{msg}{RESET}")
    } else if lower.contains("failed to")
        || lower.starts_with("error")
        || lower.contains("failure")
    {
        format!("{BRIGHT_RED}{msg}{RESET}")
    } else if lower.contains("deployed")
        || lower.contains("started successfully")
        || lower.contains("revived")
        || lower.contains("ensure done")
        || (lower.contains(" finished:") && lower.contains(" ok") && !lower.contains("failed to"))
    {
        format!("{BRIGHT_GREEN}{msg}{RESET}")
    } else if lower.starts_with("deploy")
        || lower.starts_with("start:")
        || lower.starts_with("revive:")
        || lower.starts_with("remote os")
        || lower.starts_with("ensured")
        || lower.starts_with("attaching")
        || lower.starts_with("stopping")
        || lower.starts_with("starting")
    {
        format!("{CYAN}{msg}{RESET}")
    } else {
        msg.to_string()
    }
}

fn write_line(line: &str) {
    enable_ansi();
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

/// Generic tagged line: `[UFL] kind: msg` (kind colored by severity heuristic).
pub fn line(kind: &str, msg: impl Display) {
    let msg = msg.to_string();
    let kind_l = kind.to_ascii_lowercase();
    let kind_color = if kind_l.contains("error") || kind_l.contains("panic") {
        BRIGHT_RED
    } else if kind_l.contains("warn") {
        YELLOW
    } else if kind_l == "info" {
        GREEN
    } else {
        DIM
    };
    write_line(&format!(
        "{DIM}[UFL]{RESET} {BOLD}{kind_color}{kind}{RESET}: {}",
        paint_body(&msg)
    ));
}

/// Worker-scoped step: `[UFL] [name] msg` with a stable per-worker color on the name.
pub fn worker(name: &str, msg: impl Display) {
    let msg = msg.to_string();
    let c = worker_color(name);
    write_line(&format!(
        "{DIM}[UFL]{RESET} {c}{BOLD}[{name}]{RESET} {}",
        paint_body(&msg)
    ));
}

/// Untagged core progress line (already includes its own wording).
pub fn plain(msg: impl Display) {
    let msg = msg.to_string();
    write_line(&format!("{DIM}[UFL]{RESET} {}", paint_body(&msg)));
}
