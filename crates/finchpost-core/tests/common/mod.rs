//! Helpers for tests against the Dovecot of `tests/dovecot/up.sh`. `std` only, like `proxy.rs`.

#![allow(dead_code)]

pub mod proxy;

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The password of every user of the test server.
pub const PASSWORD: &str = "finchpost-test";

/// The address in `var`. `None` means the test has to skip; on Linux CI that is a failure.
pub fn server(var: &str) -> Option<SocketAddr> {
    let Ok(value) = std::env::var(var) else {
        let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
        assert!(!required, "{var} must be set on Linux CI");
        // Written past the test harness, which captures `eprintln!` of a passing test.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: {var} is not set, see tests/dovecot/up.sh"
        );
        return None;
    };
    Some(value.to_socket_addrs().unwrap().next().unwrap())
}

/// A user nobody else has: the server accepts any name and keeps its mail between test runs.
pub fn user(test: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{test}-{}-{nanos}@example.org", std::process::id())
}

/// A second, plain-text session that seeds and changes mail, as another mail client would.
pub struct Client {
    stream: BufReader<TcpStream>,
    tags: u32,
}

impl Client {
    pub fn login(addr: SocketAddr, user: &str) -> Client {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut client = Client {
            stream: BufReader::new(stream),
            tags: 0,
        };
        client.line();
        client.cmd(&format!("LOGIN {user} {PASSWORD}"));
        client
    }

    /// Runs one command and returns the untagged lines. Panics unless the server says `OK`.
    pub fn cmd(&mut self, command: &str) -> Vec<String> {
        let tag = self.send(command);
        self.finish(&tag)
    }

    /// `APPEND` with optional flags, such as `\Seen`.
    pub fn append(&mut self, folder: &str, flags: &str, message: &[u8]) {
        let tag = self.send(&format!("APPEND {folder} ({flags}) {{{}}}", message.len()));
        let go = self.line();
        assert!(go.starts_with('+'), "{go}");
        let socket = self.stream.get_mut();
        socket.write_all(message).unwrap();
        socket.write_all(b"\r\n").unwrap();
        self.finish(&tag);
    }

    fn send(&mut self, command: &str) -> String {
        self.tags += 1;
        let tag = format!("t{}", self.tags);
        write!(self.stream.get_mut(), "{tag} {command}\r\n").unwrap();
        tag
    }

    fn finish(&mut self, tag: &str) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let line = self.line();
            if let Some(status) = line.strip_prefix(&format!("{tag} ")) {
                assert!(status.starts_with("OK"), "{status}");
                return lines;
            }
            lines.push(line);
        }
    }

    fn line(&mut self) -> String {
        let mut line = Vec::new();
        self.stream.read_until(b'\n', &mut line).unwrap();
        assert!(!line.is_empty(), "the server closed the connection");
        String::from_utf8_lossy(&line).trim_end().to_owned()
    }
}
