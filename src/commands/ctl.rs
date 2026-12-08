//! `adhoc ctl`: the client for the launcher's control socket.
//!
//! It reads the socket path from the config (`control_socket`), unless
//! `--socket` says otherwise, sends one request line and prints the answer.
//!
//! ```text
//! adhoc ctl status
//! adhoc ctl restart llama.cpp
//! adhoc ctl --socket /run/user/1000/adhoc.sock stop web
//! ```

use std::path::Path;

use crate::commands::run::DEFAULT_CONFIG;
use crate::config::Config;
use crate::control;

pub fn cmd_ctl(args: &[String]) -> i32 {
    let parsed = crate::cli::Args::parse(args, &["config", "socket"]);

    // Everything after the first non-flag word is the request itself.
    if parsed.rest.is_empty() {
        eprintln!(
            "usage: adhoc ctl [--socket <path>] [--config <file>] \
             <start|stop|restart <name> | status | ping>"
        );
        return 2;
    }
    let request = parsed.rest.join(" ");

    let socket = match parsed.value("socket") {
        Some(socket) => socket.to_string(),
        None => match Config::load(Path::new(parsed.value_or("config", DEFAULT_CONFIG))) {
            Ok(cfg) if !cfg.control_socket.is_empty() => cfg.control_socket,
            Ok(_) => {
                eprintln!(
                    "{} has no control_socket; set one, or pass --socket <path>",
                    parsed.value_or("config", DEFAULT_CONFIG)
                );
                return 1;
            }
            Err(err) => {
                eprintln!("config: {err}");
                return 1;
            }
        },
    };

    match control::request(&socket, &request) {
        Ok(answer) => {
            // `err ...` goes to stderr and fails the command; anything else
            // (ok ..., status tables) goes to stdout.
            if answer.starts_with("err ") {
                eprintln!("{answer}");
                1
            } else {
                println!("{answer}");
                0
            }
        }
        Err(err) => {
            eprintln!("{err:#}");
            1
        }
    }
}

/// The exit code for a request answer, as a script would see it: 0 for
/// anything that is not an `err`. Kept separate from printing so the meaning
/// is testable.
pub fn exit_code(answer: &str) -> i32 {
    if answer.starts_with("err ") { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn err_answers_fail_and_everything_else_succeeds() {
        assert_eq!(exit_code("ok pong"), 0);
        assert_eq!(exit_code("name\tstate\tpid"), 0);
        assert_eq!(exit_code("err no such service \"ghost\""), 1);
    }
}
