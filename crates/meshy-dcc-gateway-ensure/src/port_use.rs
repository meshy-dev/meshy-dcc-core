//! Who holds the gateway's port, for a person to read.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Serialize;

use crate::port_holders::{hidden_console, listener_pids_on_port};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PortState {
    /// Nothing listens.
    Free,
    /// A Meshy DCC gateway answers.
    MeshyDcc,
    /// A Meshy DCC process listens but does not answer as a gateway.
    MeshyDccNotResponding,
    /// Some other program listens.
    OtherProgram,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortHolder {
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What a look at the port found.
#[derive(Debug, Clone, Serialize)]
pub struct PortUse {
    pub state: PortState,
    /// The listening processes the system lets this user see.
    pub holders: Vec<PortHolder>,
    /// What is wrong and what to do about it, when something is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Look at `host:port` without changing anything.
pub async fn inspect_port(host: &str, port: u16) -> PortUse {
    let answers = crate::gateway_health_ok(host, port).await;
    let holders: Vec<PortHolder> = match answers || accepts_connections(host, port).await {
        true => listener_pids_on_port(port)
            .into_iter()
            .map(|pid| PortHolder {
                pid,
                name: process_name(pid),
            })
            .collect(),
        false => return describe(PortState::Free, port, Vec::new()),
    };
    let state = if answers {
        PortState::MeshyDcc
    } else if holders.iter().any(PortHolder::is_meshy_dcc) {
        PortState::MeshyDccNotResponding
    } else {
        PortState::OtherProgram
    };
    describe(state, port, holders)
}

/// A refused connection is the only proof that nothing listens: a program that
/// is stuck times out instead.
async fn accepts_connections(host: &str, port: u16) -> bool {
    let host = if host == "0.0.0.0" { "127.0.0.1" } else { host };
    // Windows reports a refusal after about 2 s.
    let connect = tokio::net::TcpStream::connect(format!("{host}:{port}"));
    match tokio::time::timeout(Duration::from_secs(3), connect).await {
        Ok(connected) => connected.is_ok(),
        Err(_) => true,
    }
}

impl PortHolder {
    fn is_meshy_dcc(&self) -> bool {
        self.name
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("meshy-dcc"))
    }
}

fn describe(state: PortState, port: u16, holders: Vec<PortHolder>) -> PortUse {
    let message = match state {
        PortState::Free | PortState::MeshyDcc => None,
        PortState::MeshyDccNotResponding => Some(format!(
            "Meshy DCC is running on port {port} but does not respond. \
             Run `meshy-dcc gateway restart`, or restart the computer."
        )),
        PortState::OtherProgram => {
            let program = match holders.first() {
                Some(PortHolder {
                    pid,
                    name: Some(name),
                }) => format!("{name} (process {pid})"),
                Some(PortHolder { pid, name: None }) => format!("another program (process {pid})"),
                None => "another program".to_string(),
            };
            Some(format!(
                "Port {port} is in use by {program}, so Meshy DCC cannot start. \
                 Quit that program, then try again."
            ))
        }
    };
    PortUse {
        state,
        holders,
        message,
    }
}

/// The file name of the program `pid` runs.
fn process_name(pid: u32) -> Option<String> {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("tasklist");
        command.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        command
    } else {
        let mut command = Command::new("ps");
        command.args(["-p", &pid.to_string(), "-o", "comm="]);
        command
    };
    hidden_console(&mut command);
    let output = command.stdin(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.trim();
    let name = if cfg!(windows) {
        // `"python.exe","1234",...`; anything else is a "no such task" notice.
        line.strip_prefix('"')?.split_once('"')?.0
    } else {
        line.rsplit('/').next()?
    };
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn serve(body: &'static str) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 1024]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    #[tokio::test]
    async fn another_program_on_the_port_is_named() {
        // It answers `/health` with 200, as any web server may.
        let port = serve(r#"{"ok":true}"#);
        let found = inspect_port("127.0.0.1", port).await;
        assert_eq!(found.state, PortState::OtherProgram);
        assert_eq!(found.holders[0].pid, std::process::id());
        let message = found.message.unwrap();
        assert!(
            message.contains(&format!("Port {port} is in use by "))
                && message.contains(&format!("process {}", std::process::id())),
            "{message}"
        );
    }

    /// Whatever is on the port must not send this request anywhere else.
    #[tokio::test]
    async fn a_redirect_to_a_gateway_is_another_program() {
        let gateway = serve(r#"{"ok":true,"service":"meshy-dcc-gateway"}"#);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 1024]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{gateway}/health\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        let found = inspect_port("127.0.0.1", port).await;
        assert_eq!(found.state, PortState::OtherProgram);
    }

    #[tokio::test]
    async fn a_gateway_and_a_free_port_are_no_problem() {
        let port = serve(r#"{"ok":true,"service":"meshy-dcc-gateway"}"#);
        let found = inspect_port("127.0.0.1", port).await;
        assert_eq!((found.state, found.message), (PortState::MeshyDcc, None));

        let free = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let found = inspect_port("127.0.0.1", free).await;
        assert_eq!((found.state, found.message), (PortState::Free, None));
    }

    #[test]
    fn a_stuck_gateway_is_not_called_another_program() {
        let stuck = PortHolder {
            pid: 7,
            name: Some("meshy-dcc.exe".into()),
        };
        assert!(stuck.is_meshy_dcc());
        let found = describe(PortState::MeshyDccNotResponding, 19765, vec![stuck]);
        assert!(found.message.unwrap().contains("does not respond"));
    }
}
