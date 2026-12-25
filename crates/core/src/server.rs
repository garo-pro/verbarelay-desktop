//! The VerbaRelay server's API, behind the [`Transcriber`] trait.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Cancel;
use crate::http::{self, LineStream, StreamError};
use crate::sse::Parser;
use crate::text::sentence;

/// Extensions the app offers and watches for. The server decides by content, and video
/// files work when their sound track uses a codec it knows.
pub const EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "m4b", "aac", "flac", "ogg", "oga", "opus", "webm", "weba", "mka", "caf", "aif", "aiff", "mp4", "m4v",
    "mov", "mkv",
];

pub fn is_recording(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(extension)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transcript {
    pub text: String,
    pub language: String,
    pub model: String,
    pub duration_ms: u64,
    pub segments: Vec<Segment>,
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Job {
    pub path: PathBuf,
    /// Language code; empty detects it.
    pub language: String,
    pub translate: bool,
    /// Computer that should do it; empty lets the server choose.
    pub peer: String,
    pub peer_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Uploading {
        percent: u8,
    },
    /// The server has the recording and waits for a free computer.
    Waiting,
    /// Named computer took a part.
    Assigned {
        peer: String,
    },
    Segment {
        part: u32,
        segment: Segment,
    },
}

/// What a failed job should lead to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Cancelled,
    /// Trying again is pointless: this recording cannot be transcribed.
    Permanent,
    /// Worth another try later.
    Temporary,
    /// The server cannot be reached; try again for as long as it takes.
    Offline,
    /// Address or token are wrong: nothing will work until the settings change.
    Setup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl From<StreamError> for Failure {
    fn from(error: StreamError) -> Self {
        match error {
            StreamError::Cancelled => Self::new(FailureKind::Cancelled, "Cancelled."),
            StreamError::Connection(detail) => {
                Self::new(FailureKind::Offline, format!("The connection to the server failed: {detail}"))
            }
        }
    }
}

/// Something that turns a recording into text.
pub trait Transcriber: Send + Sync {
    fn transcribe(&self, job: &Job, cancel: &Cancel, progress: &mut dyn FnMut(Progress)) -> Result<Transcript, Failure>;
}

/// Turns what someone typed into the server's root address, or says what is wrong. Accepts
/// a bare host, a trailing slash and a pasted `/api/v1` address.
pub fn normalize_url(text: &str, allow_http: bool) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Enter the server address.".into());
    }
    let url = if text.contains("://") { text.to_owned() } else { format!("https://{text}") };
    let (scheme, rest) = url.split_once("://").unwrap_or_default();
    let scheme = scheme.to_ascii_lowercase();
    let rest = rest.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let rest = ["/api/v1/transcriptions", "/api/v1", "/v1"].iter().find_map(|end| rest.strip_suffix(end)).unwrap_or(rest);
    let url = format!("{scheme}://{rest}");
    if rest.contains(char::is_whitespace) || rest.contains('@') || http::host(&url).is_none() {
        return Err("This is not a valid server address.".into());
    }
    match scheme.as_str() {
        "https" => Ok(url),
        "http" if allow_http || http::is_loopback(&url) => Ok(url),
        "http" => Err("This address is not encrypted. Use https, or allow unencrypted addresses in the settings.".into()),
        _ => Err("The address must start with https.".into()),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Peer {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub working: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub version: String,
    #[serde(default)]
    pub peers: Vec<Peer>,
}

impl Status {
    pub fn summary(&self) -> String {
        let names: Vec<String> = self
            .peers
            .iter()
            .map(|peer| {
                let backend = peer.backend.as_deref().filter(|b| !b.is_empty()).map(|b| format!(" ({b})")).unwrap_or_default();
                format!("{}{backend}{}", peer.name, if peer.working { ", busy" } else { "" })
            })
            .collect();
        match names.len() {
            0 => format!("Connected to VerbaRelay {}. No computer is online to transcribe right now.", self.version),
            1 => format!("Connected to VerbaRelay {}. 1 computer is online: {}.", self.version, names[0]),
            n => format!("Connected to VerbaRelay {}. {n} computers are online: {}.", self.version, names.join("; ")),
        }
    }
}

pub struct ServerTranscriber {
    /// Normalized root address.
    pub url: String,
    pub token: String,
}

/// Counts what is read and stops when the job is cancelled.
struct Upload<R> {
    inner: R,
    sent: std::sync::Arc<std::sync::atomic::AtomicU64>,
    cancel: Cancel,
}

impl<R: Read> Read for Upload<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::other("cancelled"));
        }
        let read = self.inner.read(buffer)?;
        self.sent.fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(read)
    }
}

impl ServerTranscriber {
    fn api(&self, path: &str) -> String {
        format!("{}/api/v1/{path}", self.url)
    }

    /// Checks address and token and lists the computers that are online.
    pub fn status(&self) -> Result<Status, Failure> {
        let (status, body) =
            http::get(&self.api("status"), Some(&self.token)).map_err(|error| Failure::from(StreamError::Connection(error)))?;
        if status != 200 {
            return Err(http_failure(status, &body));
        }
        serde_json::from_str(&body)
            .map_err(|_| Failure::new(FailureKind::Setup, "The server answered, but it does not look like VerbaRelay."))
    }

    fn upload(&self, job: &Job, id: &str, cancel: &Cancel, progress: &mut dyn FnMut(Progress)) -> Result<LineStream, Failure> {
        let unreadable =
            |error: std::io::Error| Failure::new(FailureKind::Permanent, format!("The file could not be read: {error}"));
        let file = File::open(&job.path).map_err(unreadable)?;
        let size = file.metadata().map_err(unreadable)?.len();
        if size == 0 {
            return Err(Failure::new(FailureKind::Permanent, "The file is empty."));
        }
        let name = job.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let boundary = format!("verbarelay-{}", uuid::Uuid::new_v4().simple());
        let (head, tail) = multipart(&boundary, &fields(job), &name);
        let total = (head.len() + tail.len()) as u64 + size;
        let sent = std::sync::Arc::<std::sync::atomic::AtomicU64>::default();
        let mut body = Upload {
            // `take` keeps the announced length right even if the file grows meanwhile.
            inner: std::io::Cursor::new(head).chain(file.take(size)).chain(std::io::Cursor::new(tail)),
            sent: sent.clone(),
            cancel: cancel.clone(),
        };
        let request = http::agent()
            .post(self.api("transcriptions"))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "text/event-stream")
            .header("VerbaRelay-Job-Id", id)
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .header("Content-Length", total.to_string());
        // The upload blocks its own thread; a second one reports how far it is.
        let (done_sender, done) = std::sync::mpsc::channel();
        let upload_cancel = cancel.clone();
        std::thread::spawn(move || {
            let result = http::stream(
                move || request.send(ureq::SendBody::from_reader(&mut body)).map_err(|error| error.to_string()),
                &upload_cancel,
                // Only a limit against hanging for ever: big files on slow lines take hours.
                Duration::from_secs(6 * 3600),
                // The server sends a comment every 15 seconds.
                Duration::from_secs(120),
            );
            let _ = done_sender.send(result);
        });
        let mut reported = None;
        loop {
            match done.recv_timeout(Duration::from_millis(200)) {
                Ok(result) => return result.map_err(Failure::from),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let percent = (sent.load(std::sync::atomic::Ordering::Relaxed) * 100 / total).min(100) as u8;
                    if reported != Some(percent) {
                        reported = Some(percent);
                        progress(Progress::Uploading { percent });
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Failure::new(FailureKind::Temporary, "The upload stopped unexpectedly."));
                }
            }
        }
    }

    /// Picks up the events of a kept job again after the connection broke.
    fn resume(&self, id: &str, cancel: &Cancel) -> Result<LineStream, Failure> {
        let request = http::agent()
            .get(self.api(&format!("transcriptions/{id}/events")))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "text/event-stream");
        http::stream(
            move || request.call().map_err(|error| error.to_string()),
            cancel,
            Duration::from_secs(60),
            Duration::from_secs(120),
        )
        .map_err(Failure::from)
    }

    /// Tells the server to stop a kept job, without waiting for the answer.
    fn stop(&self, id: &str) {
        let url = self.api(&format!("transcriptions/{id}"));
        let token = format!("Bearer {}", self.token);
        std::thread::spawn(move || {
            let _ = http::agent()
                .delete(&url)
                .header("Authorization", token)
                .config()
                .timeout_global(Some(Duration::from_secs(10)))
                .build()
                .call();
        });
    }

    fn run(&self, job: &Job, id: &str, cancel: &Cancel, progress: &mut dyn FnMut(Progress)) -> Result<Transcript, Failure> {
        let mut stream = self.upload(job, id, cancel, progress)?;
        if stream.status != 200 {
            let status = stream.status;
            return Err(http_failure(status, &stream.rest()?));
        }
        let mut accepted = false;
        let mut tries = 0;
        loop {
            let broken = match read_events(&mut stream, &mut accepted, progress) {
                Ok(transcript) => return Ok(transcript),
                Err(failure) if failure.kind == FailureKind::Offline && accepted => failure,
                Err(failure) => return Err(failure),
            };
            // The server keeps the job; only the line is gone.
            loop {
                tries += 1;
                if tries > 6 {
                    return Err(broken);
                }
                let until = std::time::Instant::now() + Duration::from_secs(2 * tries);
                while std::time::Instant::now() < until {
                    if cancel.is_cancelled() {
                        return Err(StreamError::Cancelled.into());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                match self.resume(id, cancel) {
                    Ok(resumed) if resumed.status == 200 => {
                        stream = resumed;
                        break;
                    }
                    Err(failure) if failure.kind == FailureKind::Cancelled => return Err(failure),
                    // A server without kept jobs, or one that was restarted: start over.
                    Ok(resumed) if resumed.status == 404 => {
                        return Err(Failure::new(
                            FailureKind::Temporary,
                            "The connection broke and the server no longer has the job.",
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
}

impl Transcriber for ServerTranscriber {
    fn transcribe(&self, job: &Job, cancel: &Cancel, progress: &mut dyn FnMut(Progress)) -> Result<Transcript, Failure> {
        let id = uuid::Uuid::new_v4().to_string();
        let result = self.run(job, &id, cancel, progress);
        if matches!(&result, Err(failure) if failure.kind != FailureKind::Setup) {
            // Kept jobs go on without a listener, so one that is given up must be stopped.
            self.stop(&id);
        }
        result
    }
}

fn fields(job: &Job) -> Vec<(&'static str, String)> {
    let mut fields = vec![("stream", "true".to_owned())];
    if !job.language.is_empty() {
        fields.push(("language", job.language.clone()));
    }
    if job.translate {
        fields.push(("translate", "true".into()));
    }
    if !job.peer.is_empty() {
        fields.push(("peer", job.peer.clone()));
        fields.push(("peer_mode", if job.peer_fallback { "prefer" } else { "require" }.into()));
    }
    fields
}

/// What goes before and after the file in the request body.
fn multipart(boundary: &str, fields: &[(&str, String)], file_name: &str) -> (Vec<u8>, Vec<u8>) {
    let mut head = String::new();
    for (name, value) in fields {
        head += &format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
    }
    // Quotes and line breaks would end the header early; the name is only a hint anyway.
    let name: String = file_name.chars().map(|c| if c.is_control() || c == '"' || c == '\\' { '_' } else { c }).collect();
    head += &format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    );
    (head.into_bytes(), format!("\r\n--{boundary}--\r\n").into_bytes())
}

/// Reads events until `done`. `accepted` is set once the server has the whole recording.
fn read_events(stream: &mut LineStream, accepted: &mut bool, progress: &mut dyn FnMut(Progress)) -> Result<Transcript, Failure> {
    #[derive(Deserialize)]
    struct Assigned {
        peer: String,
    }
    #[derive(Deserialize)]
    struct Part {
        #[serde(default)]
        part: u32,
        #[serde(flatten)]
        segment: Segment,
    }
    #[derive(Deserialize)]
    struct Failed {
        error: String,
    }
    fn parse<T: serde::de::DeserializeOwned>(data: &str) -> Result<T, Failure> {
        serde_json::from_str(data)
            .map_err(|_| Failure::new(FailureKind::Temporary, "The server sent an answer this app cannot read."))
    }
    let mut parser = Parser::default();
    loop {
        let line = stream.next_line()?;
        // The end of the stream also ends an event without a blank line after it.
        let event = parser.feed(line.as_deref().unwrap_or_default());
        if let Some(event) = event {
            match event.name.as_str() {
                "queued" => {
                    *accepted = true;
                    progress(Progress::Waiting);
                }
                "assigned" => progress(Progress::Assigned { peer: parse::<Assigned>(&event.data)?.peer }),
                "segment" => {
                    let part: Part = parse(&event.data)?;
                    progress(Progress::Segment { part: part.part, segment: part.segment });
                }
                "done" => return parse(&event.data),
                "error" => {
                    let failed: Failed = parse(&event.data)?;
                    return Err(Failure::new(FailureKind::Temporary, sentence(&failed.error)));
                }
                _ => {}
            }
        }
        if line.is_none() {
            return Err(Failure::new(FailureKind::Offline, "The connection ended before the transcript was complete."));
        }
    }
}

fn http_failure(status: u16, body: &str) -> Failure {
    #[derive(Deserialize)]
    struct Envelope {
        error: String,
    }
    let words = serde_json::from_str::<Envelope>(body).ok().map(|envelope| sentence(&envelope.error));
    let (kind, text) = match status {
        401 | 403 => (FailureKind::Setup, "The server did not accept the API token.".into()),
        404 => (FailureKind::Setup, "There is no VerbaRelay server at this address.".into()),
        300..=399 => (FailureKind::Setup, "The server address leads to another address. Enter the final one.".into()),
        413 => (FailureKind::Permanent, "The file is larger than the server accepts.".into()),
        400 | 415 | 422 => (FailureKind::Permanent, words.unwrap_or_else(|| "The server could not use this file.".into())),
        // Busy, or no computer is online: worth waiting for as long as it takes.
        429 | 502..=504 => (FailureKind::Offline, words.unwrap_or_else(|| "The server is busy.".into())),
        _ => (FailureKind::Temporary, words.unwrap_or_else(|| format!("The server answered with status {status}."))),
    };
    Failure { kind, message: text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_normalized() {
        let ok = |text| normalize_url(text, false).unwrap();
        assert_eq!(ok(" example.com:8443/ "), "https://example.com:8443");
        assert_eq!(ok("https://example.com/relay/api/v1/"), "https://example.com/relay");
        assert_eq!(ok("HTTP://127.0.0.1:8080"), "http://127.0.0.1:8080");
        for bad in ["", "http://example.com", "ftp://example.com", "https://", "https://a b", "https://user@host"] {
            assert!(normalize_url(bad, false).is_err(), "{bad}");
        }
        assert!(normalize_url("http://example.com", true).is_ok());
    }

    #[test]
    fn file_names_cannot_break_the_request() {
        let (head, _) = multipart("b", &[], "a\"\r\nX: y.mp3");
        let head = String::from_utf8(head).unwrap();
        assert!(head.contains("filename=\"a___X: y.mp3\""));
    }

    #[test]
    fn recordings_are_known_by_extension() {
        assert!(is_recording(Path::new("a.OPUS")));
        assert!(!is_recording(Path::new("a.mp3.part")));
        assert!(!is_recording(Path::new("mp3")));
    }
}
