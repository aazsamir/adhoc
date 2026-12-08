//! The control socket: a small Unix socket the launcher listens on so that
//! `adhoc ctl` can talk to a running instance.
//!
//! The protocol is line based and deliberately dumb, because the only clients
//! are the `ctl` CLI and future scripts:
//!
//! ```text
//! request:  <action> [service name]      one line, no quoting
//! response: <status line> ...            one or more lines, closed after
//!
//!   ok <detail>     the action succeeded
//!   err <message>   the action failed
//! ```
//!
//! Actions: `start <name>`, `stop <name>`, `restart <name>`, `status`, `ping`.
//!
//! The socket belongs to the user only (mode 0600) and lives wherever the
//! config says; `~` is expanded at bind time. A stale socket file left behind
//! by a killed launcher is unlinked before binding, the way systemd does it.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::log::Logger;
use crate::service::Service;
use crate::sys::proc::shutdown_requested;
use crate::sys::socket::poll_readable;

/// How long an accept waits before checking whether it should stop, and how
/// long a client may leave a request half-written before it is dropped.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(200);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Sockets are user-only; nothing else on the machine may drive the launcher.
const SOCKET_MODE: u32 = 0o600;

/// Serves `services` on the Unix socket at `path` until the launcher shuts
/// down. Returns once the socket is bound; the accept loop runs on a thread.
pub fn spawn(path: &str, services: Vec<Arc<Service>>, log: Logger) -> Result<()> {
    let listener = bind(path)?;
    log.info("control socket", &[("path", expand_path(path))]);

    let services = Arc::new(services);
    let log = log.clone();
    thread::spawn(move || accept_loop(&listener, &services, log));
    Ok(())
}

/// Binds the socket: expands `~`, removes a stale socket file, and tightens
/// the permissions.
fn bind(path: &str) -> Result<UnixListener> {
    let path = expand_path(path);
    if let Some(parent) = Path::new(&path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("control_socket: create {}", parent.display()))?;
    }

    // A socket file from a launcher that died without cleanup would make the
    // bind fail with EADDRINUSE forever, so remove it first. A *live* adhoc
    // holding the path is a user error that the bind cannot catch either way.
    let _ = std::fs::remove_file(&path);

    let listener =
        UnixListener::bind(&path).with_context(|| format!("control_socket: bind {path}"))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE))
        .with_context(|| format!("control_socket: chmod {path}"))?;
    Ok(listener)
}

/// Accepts clients until the launcher shuts down, one thread per request.
fn accept_loop(listener: &UnixListener, services: &Arc<Vec<Arc<Service>>>, log: Logger) {
    loop {
        if shutdown_requested() {
            return;
        }
        match poll_readable(listener.as_raw_fd(), ACCEPT_POLL_INTERVAL) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(err) => {
                if !shutdown_requested() {
                    crate::debug!(log, "control accept", err = err);
                }
                return;
            }
        }

        match listener.accept() {
            Ok((stream, _peer)) => {
                let services = Arc::clone(services);
                thread::spawn(move || serve_one(stream, &services));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(err) => {
                if !shutdown_requested() {
                    crate::debug!(log, "control accept", err = err);
                }
                return;
            }
        }
    }
}

/// Handles one request and writes the answer.
fn serve_one(mut stream: UnixStream, services: &Arc<Vec<Arc<Service>>>) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));

    let mut line = String::new();
    let answer = match BufReader::new(&stream).read_line(&mut line) {
        Ok(0) => "err empty request".to_string(),
        Ok(_) => execute(&line, services),
        Err(err) => format!("err read request: {err}"),
    };

    let _ = stream.set_read_timeout(None);
    let _ = stream.write_all(answer.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

/// Turns one request line into the response lines.
pub fn execute(request: &str, services: &[Arc<Service>]) -> String {
    let mut parts = request.split_whitespace();
    let action = match parts.next() {
        Some(action) => action,
        None => return "err usage: start|stop|restart <name> | status | ping".to_string(),
    };
    // Everything after the action is the service name; joining it back lets
    // names contain spaces without any quoting rules.
    let name = parts.collect::<Vec<_>>().join(" ");

    match action {
        "ping" => "ok pong".to_string(),
        "status" => status(services),
        "start" | "stop" | "restart" => {
            if name.is_empty() {
                return format!("err {action} needs a service name");
            }
            match find(services, &name) {
                None => format!("err no such service {name:?}"),
                Some(service) => match action {
                    "start" => match service.ensure_running() {
                        Ok(()) => format!("ok {} is running (pid {})", name, service.pid()),
                        Err(err) => format!("err start {name}: {err}"),
                    },
                    "stop" => {
                        service.stop();
                        format!("ok {name} stopped")
                    }
                    _ => match service.restart() {
                        Ok(()) => format!("ok {name} restarted (pid {})", service.pid()),
                        Err(err) => format!("err restart {name}: {err}"),
                    },
                },
            }
        }
        other => format!("err unknown action {other:?} (start|stop|restart|status|ping)"),
    }
}

/// One line per service: name, state, pid, idle timeout.
fn status(services: &[Arc<Service>]) -> String {
    let mut out = String::from("name\tstate\tpid\tidle_timeout");
    for service in services {
        out.push_str(&format!(
            "\n{}\t{}\t{}\t{}",
            service.cfg().name,
            service.state_name(),
            service.pid(),
            service.cfg().idle()
        ));
    }
    out
}

fn find(services: &[Arc<Service>], name: &str) -> Option<Arc<Service>> {
    services
        .iter()
        .find(|service| service.cfg().name == name)
        .cloned()
}

/// Expands a leading `~` to the home directory.
pub fn expand_path(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => match home_dir() {
            Some(home) => format!("{home}/{rest}"),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|home| !home.is_empty())
}

/// Connects to the control socket and exchanges one request. Used by
/// `adhoc ctl` and by the tests.
pub fn request(socket: &str, request: &str) -> Result<String> {
    let socket = expand_path(socket);
    let mut stream = UnixStream::connect(&socket)
        .with_context(|| format!("connect {socket} (is adhoc running?)"))?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;

    stream
        .write_all(request.as_bytes())
        .context("write request")?;
    stream.write_all(b"\n").context("write request")?;
    stream.flush().context("write request")?;

    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .context("read response")?;
    // The trailing newline from the server is protocol, not content.
    if answer.ends_with('\n') {
        answer.pop();
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Duration as Timeout, ListenList, ServiceConfig};
    use std::net::TcpListener;

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn service_cfg(name: &str, command: &[&str]) -> ServiceConfig {
        ServiceConfig {
            name: name.to_string(),
            listen: ListenList(vec![format!("127.0.0.1:{}", free_port())]),
            command: command.iter().map(|part| part.to_string()).collect(),
            isolation: "port".to_string(),
            log: "discard".to_string(),
            startup_timeout: Some(Timeout::from_secs(5)),
            stop_timeout: Some(Timeout::from_secs(2)),
            ..Default::default()
        }
    }

    fn services() -> Vec<Arc<Service>> {
        vec![
            Arc::new(
                Service::new(
                    service_cfg("web", &["sleep", "30"]),
                    "",
                    &Logger::new(false),
                )
                .unwrap(),
            ),
            Arc::new(
                Service::new(
                    service_cfg("llama.cpp", &["sleep", "30"]),
                    "",
                    &Logger::new(false),
                )
                .unwrap(),
            ),
        ]
    }

    #[test]
    fn unknown_actions_and_names_are_rejected() {
        let services = services();
        assert!(execute("", &services).starts_with("err"));
        assert!(execute("nonsense", &services).contains("unknown action"));
        assert!(execute("restart", &services).contains("needs a service name"));
        assert!(execute("restart ghost", &services).contains("no such service"));
    }

    #[test]
    fn status_and_ping_answer_without_touching_services() {
        let services = services();
        assert_eq!(execute("ping", &services), "ok pong");

        let status = execute("status", &services);
        let lines: Vec<_> = status.lines().collect();
        assert_eq!(lines[0], "name\tstate\tpid\tidle_timeout");
        assert_eq!(lines.len(), 3, "{status}");
        assert!(lines[1].starts_with("web\tstopped\t"), "{status}");
    }

    #[test]
    fn a_stale_socket_file_does_not_block_the_bind() {
        let dir = std::env::temp_dir().join(format!("adhoc-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.sock");
        std::fs::write(&path, b"not a socket").unwrap();

        // A plain file at the path must not stop the bind.
        bind(path.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn request_round_trips_over_a_real_socket() {
        let dir = std::env::temp_dir().join(format!("adhoc-ctl-io-{}", std::process::id()));
        let path = dir.join("control.sock");
        let services = services();

        spawn(path.to_str().unwrap(), services.clone(), Logger::new(false)).unwrap();

        // The thread binds asynchronously? No: spawn binds before returning.
        let answer = request(path.to_str().unwrap(), "ping").unwrap();
        assert_eq!(answer, "ok pong");

        let answer = request(path.to_str().unwrap(), "status").unwrap();
        assert!(answer.starts_with("name\tstate"), "{answer}");

        let answer = request(path.to_str().unwrap(), "restart ghost").unwrap();
        assert!(answer.contains("no such service"), "{answer}");

        for service in &services {
            service.shutdown();
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tilde_is_expanded() {
        assert_eq!(expand_path("/abs/path"), "/abs/path");
        if home_dir().is_some() {
            assert!(expand_path("~/x").starts_with('/'));
        }
    }
}
