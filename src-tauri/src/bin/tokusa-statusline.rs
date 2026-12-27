//! Called by Claude Code as its status line command. Without arguments it prints the limits.
//! With `--wrap-exe` or `--wrap-cmd` it runs the status line the user already had, passes the
//! input on to it and prints nothing itself. See `statusline_forward`.

use std::io::{stdin, stdout, IsTerminal, Write};

use tokusa_lib::claude_limits::{now_ms, parse_status, record, status_text};
use tokusa_lib::statusline_forward::{run_wrapped, Call, BAD_CALL};

fn main() {
    let code = match Call::from_args(std::env::args_os().skip(1)) {
        Some(Call::Standalone) => {
            standalone();
            0
        }
        Some(Call::Wrapped(target)) => run_wrapped(target, stdin()),
        None => BAD_CALL,
    };
    std::process::exit(code as i32);
}

fn standalone() {
    let received_ms = now_ms();
    let input = stdin();
    // Started by hand, there is nothing to wait for.
    let limits = if input.is_terminal() {
        None
    } else {
        parse_status(input.lock(), received_ms).unwrap_or(None)
    };
    let mut out = stdout().lock();
    let _ = writeln!(out, "{}", status_text(limits.as_ref())).and_then(|()| out.flush());
    if let Some(limits) = limits {
        let _ = record(limits);
    }
}
