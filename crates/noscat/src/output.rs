//! `println!` and `eprintln!` for the whole CLI, which do not panic when
//! the reader is gone (`noscat mesh members | head -1`): std's do. The
//! rest of the output is dropped and the command goes on, so a running
//! `noscat up` outlives whatever read its output. Any other error (a full
//! disk) still panics, as with std's: output lost to one must not look
//! like success. A closed pipe is `BrokenPipe` on Windows too.

use std::io::{ErrorKind, Result, Write};

macro_rules! println {
    ($($arg:tt)*) => { $crate::output::out(format_args!($($arg)*)) };
}

macro_rules! eprintln {
    ($($arg:tt)*) => { $crate::output::err(format_args!($($arg)*)) };
}

pub fn out(text: std::fmt::Arguments<'_>) {
    check(writeln!(std::io::stdout().lock(), "{text}"), "stdout");
}

pub fn err(text: std::fmt::Arguments<'_>) {
    check(writeln!(std::io::stderr().lock(), "{text}"), "stderr");
}

/// Write `bytes` to stdout as they are.
pub fn raw(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    check(out.write_all(bytes).and_then(|()| out.flush()), "stdout");
}

fn check(result: Result<()>, to: &str) {
    match result {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => panic!("failed printing to {to}: {e}"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_closed_pipe_is_ignored() {
        check(Ok(()), "stdout");
        check(Err(ErrorKind::BrokenPipe.into()), "stdout");
        let full = std::panic::catch_unwind(|| check(Err(ErrorKind::StorageFull.into()), "stdout"));
        assert!(full.is_err());
    }
}
