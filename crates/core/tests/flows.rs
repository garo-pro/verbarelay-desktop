//! Whole flows against small HTTP servers on this computer: what is sent, how broken
//! connections and refusals are handled, and what the history looks like afterwards.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use verbarelay_desktop_core::Cancel;
use verbarelay_desktop_core::ai::{self, Source};
use verbarelay_desktop_core::config::{AiConfig, Config, ProviderKind, WatchFolder};
use verbarelay_desktop_core::engine::{Engine, Event};
use verbarelay_desktop_core::secrets::{MemorySecrets, OPENROUTER_KEY, SERVER_TOKEN, Secrets};
use verbarelay_desktop_core::server::{FailureKind, Job, Progress, ServerTranscriber, Transcriber};
use verbarelay_desktop_core::store::State;

#[derive(Clone, Debug)]
struct Request {
    line: String,
    headers: String,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Mock {
    fn new(answer: impl Fn(&Request, usize, &mut TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, answer) = (requests.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (seen, answer) = (seen.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut stream = stream.unwrap();
                    let Some(request) = read(&stream) else { return };
                    let index = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(request.clone());
                        seen.len() - 1
                    };
                    answer(&request, index, &mut stream);
                });
            }
        });
        Self { url, requests }
    }
    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn read(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok().filter(|read| *read > 0)?;
    let mut headers = String::new();
    loop {
        let start = headers.len();
        reader.read_line(&mut headers).ok()?;
        if headers[start..].trim().is_empty() {
            break;
        }
    }
    let mut request = Request { line: line.trim().to_owned(), headers, body: Vec::new() };
    let length = request.header("content-length").and_then(|length| length.parse().ok()).unwrap_or(0);
    request.body.resize(length, 0);
    reader.read_exact(&mut request.body).ok()?;
    Some(request)
}

fn reply(stream: &mut TcpStream, status: u16, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Starts an event stream; it ends when the connection does.
fn events(stream: &mut TcpStream, kind: &str, body: &str) {
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nConnection: close\r\n\r\n{body}");
    let _ = stream.flush();
}

const SSE: &str = "text/event-stream";
const START: &str = "event: queued\ndata: {}\n\nevent: assigned\ndata: {\"peer\":\"Desk\",\"part\":0,\"parts\":1}\n\n\
event: segment\ndata: {\"part\":0,\"start_ms\":0,\"end_ms\":900,\"text\":\"Hello\"}\n\n";
const DONE: &str = "event: done\ndata: {\"text\":\"Hello there.\",\"language\":\"en\",\"model\":\"m\",\"duration_ms\":1800,\
\"segments\":[{\"start_ms\":0,\"end_ms\":900,\"text\":\"Hello\"}],\"notices\":[]}\n\n";

fn job(path: &Path) -> Job {
    Job { path: path.into(), language: "de".into(), translate: true, peer: "p1".into(), peer_fallback: false }
}

fn server(mock: &Mock) -> ServerTranscriber {
    ServerTranscriber { url: mock.url.clone(), token: "secret".into() }
}

fn wait_for(what: &str, check: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < until, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_upload_carries_the_file_and_the_choices() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("voice.ogg");
    let content: Vec<u8> = (0..300_000_u32).map(|n| (n * 7) as u8).collect();
    std::fs::write(&file, &content).unwrap();
    let mock = Mock::new(|_, _, stream| events(stream, SSE, &format!(": hi\n\n{START}{DONE}")));
    let mut seen = Vec::new();
    let transcript = server(&mock).transcribe(&job(&file), &Cancel::default(), &mut |step| seen.push(step)).unwrap();
    assert_eq!((transcript.text.as_str(), transcript.duration_ms, transcript.segments.len()), ("Hello there.", 1800, 1));
    assert!(seen.contains(&Progress::Waiting) && seen.contains(&Progress::Assigned { peer: "Desk".into() }));

    let request = &mock.requests()[0];
    assert_eq!(request.line, "POST /api/v1/transcriptions HTTP/1.1");
    assert_eq!(request.header("authorization"), Some("Bearer secret"));
    assert!(request.header("verbarelay-job-id").is_some_and(|id| id.len() == 36));
    assert!(request.body.windows(content.len()).any(|part| part == content), "the file arrives unchanged");
    let text = String::from_utf8_lossy(&request.body);
    for (name, value) in [("stream", "true"), ("language", "de"), ("translate", "true"), ("peer", "p1"), ("peer_mode", "require")]
    {
        assert!(text.contains(&format!("name=\"{name}\"\r\n\r\n{value}\r\n")), "{name}");
    }
}

#[test]
fn a_broken_connection_is_picked_up_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp3");
    std::fs::write(&file, b"x").unwrap();
    let mock = Mock::new(|request, _, stream| {
        if request.line.starts_with("POST") { events(stream, SSE, START) } else { events(stream, SSE, &format!("{START}{DONE}")) }
    });
    let transcript = server(&mock).transcribe(&job(&file), &Cancel::default(), &mut |_| {}).unwrap();
    assert_eq!(transcript.text, "Hello there.");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "uploaded once");
    let id = requests[0].header("verbarelay-job-id").unwrap();
    assert_eq!(requests[1].line, format!("GET /api/v1/transcriptions/{id}/events HTTP/1.1"));
}

#[test]
fn cancelling_stops_the_job_on_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp3");
    std::fs::write(&file, b"x").unwrap();
    let mock = Mock::new(|request, _, stream| {
        if request.line.starts_with("POST") {
            events(stream, SSE, START);
            std::thread::sleep(Duration::from_secs(10));
        } else {
            reply(stream, 204, "");
        }
    });
    let cancel = Cancel::default();
    let stopper = cancel.clone();
    let started = Instant::now();
    let failure = server(&mock)
        .transcribe(&job(&file), &cancel, &mut |step| {
            if matches!(step, Progress::Segment { .. }) {
                stopper.cancel();
            }
        })
        .unwrap_err();
    assert_eq!(failure.kind, FailureKind::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    wait_for("the stop request", || {
        mock.requests().iter().any(|request| request.line.starts_with("DELETE /api/v1/transcriptions/"))
    });
}

#[test]
fn refusals_lead_to_the_right_reaction() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp3");
    std::fs::write(&file, b"x").unwrap();
    for (status, kind) in [
        (401, FailureKind::Setup),
        (404, FailureKind::Setup),
        (302, FailureKind::Setup),
        (413, FailureKind::Permanent),
        (415, FailureKind::Permanent),
        (429, FailureKind::Offline),
        (503, FailureKind::Offline),
        (500, FailureKind::Temporary),
    ] {
        let mock = Mock::new(move |_, _, stream| reply(stream, status, "{\"error\":\"the reason\"}"));
        let failure = server(&mock).transcribe(&job(&file), &Cancel::default(), &mut |_| {}).unwrap_err();
        assert_eq!(failure.kind, kind, "{status}");
        assert_eq!(mock.requests().iter().filter(|request| request.line.starts_with("POST")).count(), 1, "{status}");
    }
    let mock = Mock::new(|_, _, stream| events(stream, SSE, "event: error\ndata: {\"error\":\"the audio is broken\"}\n\n"));
    let failure = server(&mock).transcribe(&job(&file), &Cancel::default(), &mut |_| {}).unwrap_err();
    assert_eq!(failure.message, "The audio is broken.");
}

// AI

fn openrouter(mock: &Mock) -> AiConfig {
    AiConfig {
        provider: ProviderKind::OpenRouter,
        openrouter_url: mock.url.clone(),
        openrouter_model: "maker/model".into(),
        openrouter_upstream: "place/fast".into(),
        openrouter_zdr: true,
        ..AiConfig::default()
    }
}

fn summarize(config: &AiConfig) -> Result<ai::Outcome, String> {
    let model = ai::model(config, Some("key".into())).unwrap();
    let sources = [Source { name: "a.mp3".into(), language: "en".into(), text: "The meeting is on Monday.".into() }];
    ai::run(&*model, ai::task("summary").unwrap(), &sources, "", "", &Cancel::default(), &mut |_| {})
        .map_err(|error| format!("{error:?}"))
}

fn chunk(value: &Value) -> String {
    format!("data: {value}\n\n")
}

#[test]
fn openrouter_gets_the_choice_of_provider_and_retention() {
    let mock = Mock::new(|_, _, stream| {
        let first = chunk(&json!({"provider": "Place", "choices": [{"delta": {"content": "On "}}]}));
        let last = chunk(&json!({"choices": [{"delta": {"content": "Monday."}, "finish_reason": "stop"}]}));
        events(stream, SSE, &format!(": OPENROUTER PROCESSING\n\n{first}{last}data: [DONE]\n\n"));
    });
    let outcome = summarize(&openrouter(&mock)).unwrap();
    assert_eq!(outcome.text, "On Monday.");
    assert!(outcome.origin.contains("Place"), "{}", outcome.origin);
    let body = mock.requests()[0].json();
    assert_eq!(body["provider"], json!({"only": ["place/fast"], "allow_fallbacks": false, "zdr": true}));
    assert_eq!(body["model"], "maker/model");
}

#[test]
fn without_a_zero_retention_route_there_is_an_error_and_no_second_try() {
    let mock = Mock::new(|_, _, stream| {
        reply(
            stream,
            404,
            "{\"error\":{\"code\":404,\"message\":\"No endpoints found matching your data policy (Zero data retention)\"}}",
        );
    });
    let error = summarize(&openrouter(&mock)).unwrap_err();
    assert!(error.contains("Zero data retention"), "{error}");
    std::thread::sleep(Duration::from_millis(500));
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].json()["provider"]["zdr"], true);
}

#[test]
fn an_error_in_the_middle_is_not_taken_for_an_answer() {
    let mock = Mock::new(|_, _, stream| {
        let first = chunk(&json!({"choices": [{"delta": {"content": "Half an"}}]}));
        let last = chunk(
            &json!({"error": {"code": 502, "message": "Provider disconnected"}, "choices": [{"delta": {"content": ""}, "finish_reason": "error"}]}),
        );
        events(stream, SSE, &format!("{first}{last}"));
    });
    let error = summarize(&openrouter(&mock)).unwrap_err();
    assert!(error.contains("Provider disconnected"), "{error}");
    // The same when the connection just ends.
    let mock = Mock::new(|_, _, stream| events(stream, SSE, &chunk(&json!({"choices": [{"delta": {"content": "Half an"}}]}))));
    summarize(&openrouter(&mock)).unwrap_err();
}

#[test]
fn ollama_gets_a_context_window_that_fits() {
    let mock = Mock::new(|_, _, stream| {
        let lines = [
            json!({"message": {"role": "assistant", "content": "On "}, "done": false}),
            json!({"message": {"role": "assistant", "content": "Monday."}, "done": true, "done_reason": "stop"}),
        ];
        events(stream, "application/x-ndjson", &lines.map(|line| format!("{line}\n")).concat());
    });
    let config = AiConfig {
        provider: ProviderKind::Ollama,
        ollama_url: mock.url.clone(),
        ollama_model: "small".into(),
        ollama_context: 8192,
        ..AiConfig::default()
    };
    assert_eq!(summarize(&config).unwrap().text, "On Monday.");
    let requests = mock.requests();
    let chat = requests.iter().find(|request| request.line.starts_with("POST /api/chat")).unwrap();
    assert_eq!(chat.json()["options"]["num_ctx"], 8192);
}

// Everything together

fn next(events: &Receiver<Event>, what: &str, wanted: impl Fn(&Event) -> bool) -> Event {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let event =
            events.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("timed out: {what}"));
        if wanted(&event) {
            return event;
        }
    }
}

fn start(dir: &Path, config: &Config) -> (Engine, Receiver<Event>) {
    let secrets = Arc::new(MemorySecrets::default());
    secrets.set(SERVER_TOKEN, "secret").unwrap();
    secrets.set(OPENROUTER_KEY, "key").unwrap();
    let (sender, events) = mpsc::channel();
    let engine = Engine::start(dir, config.clone(), secrets, move |event| drop(sender.send(event))).unwrap();
    (engine, events)
}

#[test]
fn a_watched_recording_is_transcribed_and_summarized_once() {
    let (data, watched) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(watched.path().join("old.mp3"), b"from before").unwrap();
    let relay = Mock::new(|_, _, stream| events(stream, SSE, &format!("{START}{DONE}")));
    let router = Mock::new(|_, _, stream| {
        events(stream, SSE, &chunk(&json!({"choices": [{"delta": {"content": "A greeting."}, "finish_reason": "stop"}]})));
    });
    let mut config = Config { server_url: relay.url.clone(), settle_seconds: 1, ai: openrouter(&router), ..Config::default() };
    config.folders.push(WatchFolder { path: watched.path().into(), ..WatchFolder::default() });

    let (engine, events) = start(data.path(), &config);
    // The files from before must be on record first.
    wait_for("the first look", || engine.store(|store| store.handled()).unwrap().len() == 1);
    std::fs::write(watched.path().join("new.mp3"), b"new").unwrap();
    next(&events, "transcript", |event| matches!(event, Event::Finished { .. }));
    let summary = next(&events, "summary", |event| matches!(event, Event::AiFinished { automatic: true, .. }));
    let Event::AiFinished { result, .. } = summary else { unreachable!() };
    assert_eq!(engine.store(|store| store.result(result)).unwrap().unwrap().text, "A greeting.");
    let rows = engine.store(|store| store.search("", 10)).unwrap();
    assert_eq!(rows.iter().map(|row| (row.name.as_str(), row.state)).collect::<Vec<_>>(), [("new.mp3", State::Done)]);
    engine.shut_down();
    drop(engine);

    let (engine, _events) = start(data.path(), &config);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(engine.store(|store| store.search("", 10)).unwrap().len(), 1);
    assert_eq!((relay.requests().len(), router.requests().len()), (1, 1));
    engine.shut_down();
}

#[test]
fn a_wrong_token_stops_the_queue_until_the_settings_change() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = ["a.mp3", "b.mp3", "c.mp3"].iter().map(|name| dir.path().join(name)).collect();
    for file in &files {
        std::fs::write(file, file.to_string_lossy().as_bytes()).unwrap();
    }
    let good = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let open = good.clone();
    let relay = Mock::new(move |_, _, stream| {
        if open.load(std::sync::atomic::Ordering::Relaxed) {
            events(stream, SSE, &format!("{START}{DONE}"));
        } else {
            reply(stream, 401, "{\"error\":\"no\"}");
        }
    });
    let config = Config { server_url: relay.url.clone(), parallel: 1, ..Config::default() };
    let (engine, _events) = start(&dir.path().join("data"), &config);
    engine.add_files(&files).unwrap();
    wait_for("the block", || engine.blocked().is_some());
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(relay.requests().len(), 1, "no hammering with a wrong token");
    good.store(true, std::sync::atomic::Ordering::Relaxed);
    engine.set_config(config);
    wait_for("all transcripts", || {
        engine.store(|store| store.search("", 10)).unwrap().iter().all(|row| row.state == State::Done)
    });
    assert_eq!(engine.blocked(), None);
    engine.shut_down();
}

#[test]
fn deleting_a_recording_while_it_is_transcribed_is_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp3");
    std::fs::write(&file, b"x").unwrap();
    let relay = Mock::new(|request, _, stream| {
        if request.line.starts_with("POST") {
            events(stream, SSE, START);
            std::thread::sleep(Duration::from_secs(3));
        } else {
            reply(stream, 204, "");
        }
    });
    let (engine, events) = start(&dir.path().join("data"), &Config { server_url: relay.url.clone(), ..Config::default() });
    let id = engine.add_files(std::slice::from_ref(&file)).unwrap()[0];
    next(&events, "first words", |event| matches!(event, Event::Partial { .. }));
    engine.delete(id).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(engine.store(|store| store.search("", 10)).unwrap().is_empty());
    for event in events.try_iter() {
        assert!(!matches!(event, Event::Problem(_) | Event::Failed { .. }), "{event:?}");
    }
    assert!(file.exists());
    engine.shut_down();
}

#[test]
fn a_held_engine_starts_nothing_new() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.mp3");
    std::fs::write(&file, b"x").unwrap();
    let relay = Mock::new(|_, _, stream| events(stream, SSE, &format!("{START}{DONE}")));
    let (engine, events) = start(&dir.path().join("data"), &Config { server_url: relay.url.clone(), ..Config::default() });
    engine.hold(true);
    engine.add_files(std::slice::from_ref(&file)).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(relay.requests().is_empty() && !engine.is_busy());
    engine.hold(false);
    next(&events, "transcript", |event| matches!(event, Event::Finished { .. }));
    engine.shut_down();
}
