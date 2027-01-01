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

/// A computer that is online to transcribe, as the server describes it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Peer {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// `cuda`, `vulkan` or `cpu`.
    #[serde(default)]
    pub backend: Option<String>,
    /// The graphics card or processor, such as "NVIDIA GeForce RTX 4070".
    #[serde(default)]
    pub accelerator: Option<String>,
    /// The models it has loaded.
    #[serde(default)]
    pub models: Vec<String>,
    /// Its measured speed in multiples of real time; none until its speed test is done.
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub working: bool,
}

/// Which models the server lets the computers and the requests use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Policy {
    /// Every computer has to use the server's model.
    pub enforce: bool,
    pub default_model: String,
    /// A request may pick another model from `allowed_models`.
    pub allow_request_override: bool,
    pub allowed_models: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Status {
    pub version: String,
    #[serde(default)]
    pub peers: Vec<Peer>,
    /// Missing on servers that do not report it.
    #[serde(default)]
    pub policy: Option<Policy>,
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// One decimal, as people say speeds.
fn number(value: f64) -> String {
    format!("{value:.1}")
}

impl Peer {
    /// The backend as it is written, such as CUDA.
    pub fn backend_name(&self) -> Option<String> {
        let backend = self.backend.as_deref().map(str::trim).filter(|b| !b.is_empty())?;
        Some(match backend.to_ascii_lowercase().as_str() {
            "cuda" => "CUDA".into(),
            "vulkan" => "Vulkan".into(),
            "cpu" => "the processor".into(),
            "metal" => "Metal".into(),
            _ => backend.to_owned(),
        })
    }

    pub fn on_processor(&self) -> bool {
        self.backend.as_deref().is_some_and(|b| b.trim().eq_ignore_ascii_case("cpu"))
    }

    /// "NVIDIA GeForce RTX 4070 via CUDA"; empty when the server does not say.
    pub fn hardware(&self) -> String {
        let accelerator = self.accelerator.as_deref().map(str::trim).filter(|a| !a.is_empty());
        match (accelerator, self.backend_name()) {
            (Some(accelerator), Some(backend)) => format!("{accelerator} via {backend}"),
            (Some(accelerator), None) => accelerator.to_owned(),
            (None, Some(backend)) => format!("via {backend}"),
            (None, None) => String::new(),
        }
    }

    pub fn score_text(&self) -> String {
        match self.score {
            Some(score) => format!("score {}", number(score)),
            None => "no score yet".into(),
        }
    }

    /// One line for a list: name first, because that is what one looks for.
    pub fn line(&self) -> String {
        let mut parts = vec![self.name.clone(), self.score_text(), if self.working { "busy" } else { "idle" }.to_owned()];
        let hardware = self.hardware();
        if !hardware.is_empty() {
            parts.push(hardware);
        }
        parts.join(", ")
    }

    /// Everything the server tells about this computer, one fact per line.
    pub fn details(&self, policy: Option<&Policy>) -> String {
        let mut lines = vec![format!("Name: {}", self.name)];
        lines.push(format!("State: {}", if self.working { "transcribing right now" } else { "idle" }));
        lines.push(match self.score {
            Some(score) => format!("Score: {}, about {} times as fast as real time", number(score), number(score)),
            None => {
                "Score: none yet. The computer has not finished its speed test, which it does with the server's model.".into()
            }
        });
        if let Some(accelerator) = self.accelerator.as_deref().filter(|a| !a.trim().is_empty()) {
            lines.push(format!("Hardware: {}", accelerator.trim()));
        }
        if let Some(backend) = self.backend_name() {
            lines.push(format!("Transcribes with: {backend}"));
        }
        if self.on_processor() {
            lines.push("Note: transcribing on the processor is much slower than on a graphics card.".into());
        }
        lines.push(match self.models.len() {
            0 => "Models loaded: none".into(),
            _ => format!("Models loaded: {}", self.models.join(", ")),
        });
        if let Some(policy) = policy
            && !policy.default_model.is_empty()
            && !self.models.contains(&policy.default_model)
        {
            lines.push(format!("Note: the server's model, {}, is not loaded yet.", policy.default_model));
        }
        if !self.id.is_empty() {
            lines.push(format!("Id: {}", self.id));
        }
        lines.join("\n")
    }

    /// What tells two reports of the same computer apart from two computers.
    fn key(&self) -> &str {
        if self.id.is_empty() { &self.name } else { &self.id }
    }
}

impl Policy {
    pub fn details(&self) -> String {
        let mut lines = Vec::new();
        if !self.default_model.is_empty() {
            let rule = if self.enforce { "every computer uses it" } else { "computers may use their own" };
            lines.push(format!("Model: {}, {rule}", self.default_model));
        }
        lines.push(format!("Requests may choose another model: {}", yes_no(self.allow_request_override)));
        if !self.allowed_models.is_empty() {
            lines.push(format!("Allowed models: {}", self.allowed_models.join(", ")));
        }
        lines.join("\n")
    }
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

    /// The computers, fastest first; those without a score come last.
    pub fn ranked(&self) -> Vec<&Peer> {
        let mut peers: Vec<&Peer> = self.peers.iter().collect();
        peers.sort_by(|a, b| {
            let score = |peer: &Peer| peer.score.unwrap_or(f64::NEG_INFINITY);
            score(b).total_cmp(&score(a)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        peers
    }

    /// The server itself: address, version, how many computers and the model rules.
    pub fn details(&self, url: &str) -> String {
        let mut lines = vec![format!("Address: {url}"), format!("VerbaRelay version: {}", self.version)];
        let busy = self.peers.iter().filter(|peer| peer.working).count();
        lines.push(match self.peers.len() {
            0 => "Computers online: none".into(),
            n => format!("Computers online: {n}, of them busy: {busy}"),
        });
        if let Some(policy) = &self.policy {
            lines.push(policy.details());
        }
        lines.join("\n")
    }

    /// What changed since `before`, as sentences to announce: computers that came or went,
    /// and first scores. Busy and idle change with every job, and scores with every job a
    /// little, so those are left out.
    pub fn changes(&self, before: &Status) -> Vec<String> {
        let mut said = Vec::new();
        for peer in &self.peers {
            match before.peers.iter().find(|old| old.key() == peer.key()) {
                None => said.push(format!("{} is online.", peer.name)),
                Some(old) if old.score.is_none() => {
                    if let Some(score) = peer.score {
                        said.push(format!("{} has a score now: {}.", peer.name, number(score)));
                    }
                }
                Some(_) => {}
            }
        }
        for old in &before.peers {
            if !self.peers.iter().any(|peer| peer.key() == old.key()) {
                said.push(format!("{} went offline.", old.name));
            }
        }
        said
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

    fn status(json: &str) -> Status {
        serde_json::from_str(json).unwrap()
    }

    const FULL: &str = r#"{"version":"0.1.0",
        "policy":{"enforce":true,"default_model":"large-v3-turbo","allow_request_override":true,"allowed_models":["large-v3-turbo","tiny"]},
        "peers":[
            {"id":"b","name":"slow","accelerator":"Intel(R) Core(TM) i5","backend":"cpu","models":["large-v3-turbo"],"score":0.5,"working":false},
            {"id":"c","name":"new","accelerator":"NVIDIA GeForce RTX 5080 Laptop GPU","backend":"cuda","models":["tiny"],"score":null,"working":false},
            {"id":"a","name":"fast","accelerator":"NVIDIA GeForce RTX 4070 SUPER","backend":"cuda","models":["large-v3-turbo"],"score":92.17,"working":true}
        ]}"#;

    #[test]
    fn the_status_is_read_in_full() {
        let status = status(FULL);
        assert_eq!(status.policy.as_ref().unwrap().default_model, "large-v3-turbo");
        assert_eq!(status.peers[2].score, Some(92.17));
        assert_eq!(status.peers[1].score, None);
        // An older server says less, and that still works.
        let old = self::status(r#"{"version":"0.0.9","peers":[{"name":"x"}]}"#);
        assert!(old.policy.is_none());
        assert_eq!(old.peers[0].line(), "x, no score yet, idle");
    }

    #[test]
    fn computers_are_ranked_and_described() {
        let status = status(FULL);
        let names: Vec<&str> = status.ranked().iter().map(|peer| peer.name.as_str()).collect();
        assert_eq!(names, ["fast", "slow", "new"]);
        assert_eq!(status.ranked()[0].line(), "fast, score 92.2, busy, NVIDIA GeForce RTX 4070 SUPER via CUDA");
        let policy = status.policy.as_ref();
        let new = status.peers[1].details(policy);
        assert!(new.contains("Score: none yet"), "{new}");
        assert!(new.contains("large-v3-turbo, is not loaded yet"), "{new}");
        assert!(status.peers[0].details(policy).contains("processor is much slower"));
        assert!(status.details("https://relay.example").contains("Computers online: 3, of them busy: 1"));
        assert!(status.details("https://relay.example").contains("Model: large-v3-turbo, every computer uses it"));
    }

    #[test]
    fn changes_name_computers_that_came_went_or_got_a_score() {
        let before = status(FULL);
        let mut after = before.clone();
        after.peers.retain(|peer| peer.name != "slow");
        after.peers[0].score = Some(80.0);
        after.peers[1].score = Some(91.0);
        after.peers[1].working = false;
        after.peers.push(Peer { id: "d".into(), name: "other".into(), ..Peer::default() });
        assert_eq!(after.changes(&before), ["new has a score now: 80.0.", "other is online.", "slow went offline."]);
        assert!(before.changes(&before).is_empty());
    }

    #[test]
    fn recordings_are_known_by_extension() {
        assert!(is_recording(Path::new("a.OPUS")));
        assert!(!is_recording(Path::new("a.mp3.part")));
        assert!(!is_recording(Path::new("mp3")));
    }
}
