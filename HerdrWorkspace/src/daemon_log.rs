//! Synchronous line formatting also covers early service setup, before it is safe
//! to start threads. Leave CLI output (including test capture) to std.
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
    std::panic::set_hook(Box::new(|info| {
        let mut message = format!("{info}");
        let trace = std::backtrace::Backtrace::capture();
        if trace.status() == std::backtrace::BacktraceStatus::Captured {
            message.push_str(&format!("\n{trace}"));
        }
        emit(true, message);
    }));
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn lines(message: &str, now: SystemTime, pid: u32) -> String {
    use std::fmt::Write;
    let utc: chrono::DateTime<chrono::Utc> = now.into();
    let prefix = format!(
        "{} v{} [pid={pid}] ",
        utc.format("%Y-%m-%dT%H:%M:%SZ"),
        env!("CARGO_PKG_VERSION")
    );
    let mut output = String::new();
    for line in message.split('\n') {
        writeln!(output, "{prefix}{line}").unwrap();
    }
    output
}

pub(crate) fn emit(stderr: bool, message: String) {
    // Collect all partial Display writes before splitting, and serialize both
    // streams because launchd can point them at the same file.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let output = lines(&message, SystemTime::now(), std::process::id());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if stderr {
        let _ = io::stderr().lock().write_all(output.as_bytes());
    } else {
        let _ = io::stdout().lock().write_all(output.as_bytes());
    }
}

macro_rules! eprintln {
    () => { eprintln!("") };
    ($($arg:tt)+) => {{
        if $crate::daemon_log::enabled() {
            $crate::daemon_log::emit(true, format!($($arg)+))
        } else {
            ::std::eprintln!($($arg)+)
        }
    }};
}

macro_rules! println {
    () => { println!("") };
    ($($arg:tt)+) => {{
        if $crate::daemon_log::enabled() {
            $crate::daemon_log::emit(false, format!($($arg)+))
        } else {
            ::std::println!($($arg)+)
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_multiline_partial_writes_and_empty_lines() {
        struct Fragments;
        impl std::fmt::Display for Fragments {
            fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("par")?;
                out.write_str("tial\n\nnext")?;
                out.write_str(" line\n")
            }
        }
        let p = format!("1970-01-01T00:00:00Z v{} [pid=1234] ", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            lines(&format!("{Fragments}"), SystemTime::UNIX_EPOCH, 1234),
            format!("{p}partial\n{p}\n{p}next line\n{p}\n")
        );
    }
}
