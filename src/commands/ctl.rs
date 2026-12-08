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

use std::path::{Path, PathBuf};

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
        None => match config_path(parsed.value("config")) {
            Some(path) => match Config::load(&path) {
                Ok(cfg) if !cfg.control_socket.is_empty() => cfg.control_socket,
                Ok(_) => {
                    eprintln!(
                        "{} has no control_socket; set one, or pass --socket <path>",
                        path.display()
                    );
                    return 1;
                }
                Err(err) => {
                    eprintln!("config: {err}");
                    return 1;
                }
            },
            None => {
                eprintln!(
                    "no config found (tried {} and {}); pass --config <file> or --socket <path>",
                    DEFAULT_CONFIG,
                    fallback_config().display()
                );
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

/// The config `ctl` reads when `--config` was not given: `adhoc.yaml` in the
/// current directory, or `~/.config/adhoc.yaml` where `make install-service`
/// puts it. `None` when neither exists.
fn config_path(explicit: Option<&str>) -> Option<PathBuf> {
    match explicit {
        Some(path) => return Some(PathBuf::from(path)),
        None if Path::new(DEFAULT_CONFIG).exists() => return Some(PathBuf::from(DEFAULT_CONFIG)),
        None => {}
    }
    let fallback = fallback_config();
    fallback.exists().then_some(fallback)
}

fn fallback_config() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join(".config/adhoc.yaml")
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

    #[test]
    fn an_explicit_config_is_used_as_given() {
        assert_eq!(
            config_path(Some("/somewhere/other.yaml")),
            Some(PathBuf::from("/somewhere/other.yaml"))
        );
    }

    #[test]
    fn the_fallback_is_the_installed_config_location() {
        // No HOME games here: just check the shape of the fallback path.
        let path = fallback_config();
        assert!(path.ends_with(".config/adhoc.yaml"), "{path:?}");

        // A missing explicit path is reported by Config::load, not swallowed:
        // config_path returns it untouched.
        assert_eq!(
            config_path(Some("/definitely/not/here.yaml")),
            Some(PathBuf::from("/definitely/not/here.yaml"))
        );
    }
}
