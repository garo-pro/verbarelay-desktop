//! HTTP basics shared by the VerbaRelay client and the AI providers.
//!
//! Requests run on a thread of their own and hand their response over line by line, so the
//! caller can give up at once when the user cancels, whatever the network is doing.

use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body, http::Response};

use crate::Cancel;

/// The largest single line accepted from a server.
const MAX_LINE: u64 = 64 * 1024 * 1024;

/// An agent that trusts what Windows trusts, returns error statuses as responses and never
/// follows redirects: a redirected upload would arrive empty, and a token has no business
/// at another address.
pub fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .user_agent(concat!("verbarelay-desktop/", env!("CARGO_PKG_VERSION")))
        .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into()
}

/// Whether `url` stays on this computer, where unencrypted HTTP is harmless.
pub fn is_loopback(url: &str) -> bool {
    host(url).is_some_and(|host| {
        host == "localhost" || host == "[::1]" || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// The host in an address, in lower case and without user name or port.
pub fn host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = if authority.starts_with('[') { &authority[..=authority.find(']')?] } else { authority.split(':').next()? };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// What went wrong while a response was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    Cancelled,
    /// The request never got an answer, or the connection broke.
    Connection(String),
}

enum Message {
    Status(u16),
    Line(String),
    End,
    Failed(String),
}

/// A response that is still arriving.
pub struct LineStream {
    pub status: u16,
    receiver: Receiver<Message>,
    cancel: Cancel,
    idle: Duration,
}

/// Runs `request` on its own thread and waits for the status. `idle` is the longest silence
/// accepted once the response has started; before that `first` applies.
pub fn stream(
    request: impl FnOnce() -> Result<Response<Body>, String> + Send + 'static,
    cancel: &Cancel,
    first: Duration,
    idle: Duration,
) -> Result<LineStream, StreamError> {
    let (sender, receiver) = sync_channel(256);
    std::thread::spawn(move || {
        let _ = pump(request, &sender);
    });
    let mut stream = LineStream { status: 0, receiver, cancel: cancel.clone(), idle: first };
    match stream.wait()? {
        Message::Status(status) => stream.status = status,
        Message::Failed(text) => return Err(StreamError::Connection(text)),
        Message::Line(_) | Message::End => return Err(StreamError::Connection("no answer".into())),
    }
    stream.idle = idle;
    Ok(stream)
}

/// Sends the response on; an error means that nobody listens any more.
fn pump(
    request: impl FnOnce() -> Result<Response<Body>, String>,
    sender: &SyncSender<Message>,
) -> Result<(), std::sync::mpsc::SendError<Message>> {
    let response = match request() {
        Ok(response) => response,
        Err(text) => return sender.send(Message::Failed(text)),
    };
    sender.send(Message::Status(response.status().as_u16()))?;
    let mut reader = BufReader::new(response.into_body().into_with_config().limit(u64::MAX).reader());
    loop {
        let mut line = Vec::new();
        match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => return sender.send(Message::End),
            Ok(_) => {
                while matches!(line.last(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                sender.send(Message::Line(String::from_utf8_lossy(&line).into_owned()))?;
            }
            Err(error) => return sender.send(Message::Failed(error.to_string())),
        }
    }
}

impl LineStream {
    fn wait(&self) -> Result<Message, StreamError> {
        let started = Instant::now();
        loop {
            if self.cancel.is_cancelled() {
                return Err(StreamError::Cancelled);
            }
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(message) => return Ok(message),
                Err(RecvTimeoutError::Timeout) if started.elapsed() > self.idle => {
                    return Err(StreamError::Connection("the other side stopped answering".into()));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(StreamError::Connection("the connection ended".into()));
                }
            }
        }
    }

    /// The next line without its line break, or `None` at the end.
    pub fn next_line(&mut self) -> Result<Option<String>, StreamError> {
        match self.wait()? {
            Message::Line(line) => Ok(Some(line)),
            Message::End | Message::Status(_) => Ok(None),
            Message::Failed(text) => Err(StreamError::Connection(text)),
        }
    }

    /// Everything that is still to come, for error bodies.
    pub fn rest(&mut self) -> Result<String, StreamError> {
        let mut text = String::new();
        while let Some(line) = self.next_line()? {
            if text.len() < 1024 * 1024 {
                text.push_str(&line);
                text.push('\n');
            }
        }
        Ok(text)
    }
}

/// A plain GET with a time limit, for lists and status.
pub fn get(url: &str, bearer: Option<&str>) -> Result<(u16, String), String> {
    let mut request = agent().get(url);
    if let Some(token) = bearer {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let mut response =
        request.config().timeout_global(Some(Duration::from_secs(30))).build().call().map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let text = response.body_mut().with_config().limit(MAX_LINE).read_to_string().map_err(|error| error.to_string())?;
    Ok((status, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_found_without_user_and_port() {
        assert_eq!(host("https://a@Example.com:8443/x").as_deref(), Some("example.com"));
        assert_eq!(host("http://[::1]:80/").as_deref(), Some("[::1]"));
        assert_eq!(host("nonsense"), None);
    }

    #[test]
    fn loopback_is_not_fooled_by_names() {
        assert!(is_loopback("http://localhost:11434"));
        assert!(is_loopback("http://127.0.0.1:1"));
        assert!(!is_loopback("http://localhost.example.com"));
        assert!(!is_loopback("http://127.0.0.1@example.com"));
        assert!(!is_loopback("http://127.0.0.1.example.com"));
    }
}
