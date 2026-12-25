//! Runs everything in the background: transcriptions, watched folders and AI tasks. The
//! window calls methods and gets [`Event`]s back.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use crate::Cancel;
use crate::ai::{self, AiError, ChatModel, Shape, Source, Task};
use crate::config::Config;
use crate::secrets::{OPENROUTER_KEY, SERVER_TOKEN, Secrets};
use crate::server::{Failure, FailureKind, Job, Progress, ServerTranscriber, Transcriber};
use crate::store::{self, NewResult, State, Store, now};
use crate::text::paragraphs;
use crate::watch::{self, Signal};

/// Workers for transcriptions; the settings say how many of them are used.
pub const MAX_PARALLEL: usize = 4;
/// Attempts for a recording that the server accepted but could not finish.
const MAX_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A recording is new in the list. `watched` tells where it came from.
    Added {
        id: i64,
        watched: bool,
    },
    /// The state of a recording changed.
    Changed {
        id: i64,
    },
    /// A short description of what happens with it right now.
    Progress {
        id: i64,
        text: String,
    },
    /// The text so far.
    Partial {
        id: i64,
        text: String,
    },
    Finished {
        id: i64,
    },
    /// It ended without a transcript. `retry` means that it will be tried again by itself.
    Failed {
        id: i64,
        message: String,
        retry: bool,
    },
    /// What the AI is doing; `None` when it has nothing left to do.
    AiProgress(Option<String>),
    AiFinished {
        result: i64,
        sources: Vec<i64>,
        automatic: bool,
    },
    AiFailed {
        message: String,
        automatic: bool,
    },
    /// Something the user should know that belongs to no recording.
    Problem(String),
}

pub type TranscriberFactory = Box<dyn Fn(&Config, &dyn Secrets) -> Result<Box<dyn Transcriber>, String> + Send + Sync>;
pub type ModelFactory = Box<dyn Fn(&Config, &dyn Secrets) -> Result<Box<dyn ChatModel>, String> + Send + Sync>;

/// The server from the settings.
pub fn server(config: &Config, secrets: &dyn Secrets) -> Result<Box<dyn Transcriber>, String> {
    if config.server_url.is_empty() {
        return Err("No VerbaRelay server is set up yet. Open the settings, page Server.".into());
    }
    let token = secrets.get(SERVER_TOKEN).ok_or("The server's API token is missing. Open the settings, page Server.")?;
    Ok(Box::new(ServerTranscriber { url: config.server_url.clone(), token }))
}

fn model(config: &Config, secrets: &dyn Secrets) -> Result<Box<dyn ChatModel>, String> {
    ai::model(&config.ai, secrets.get(OPENROUTER_KEY))
}

struct AiJob {
    task: &'static Task,
    recordings: Vec<i64>,
    input: String,
    automatic: bool,
}

#[derive(Default)]
struct AiQueue {
    jobs: VecDeque<AiJob>,
    running: Option<(Cancel, bool)>,
}

/// Folder for copies of files from the share sheet.
const SHARED: &str = "shared";

/// Makes a new folder for the files of one share.
pub fn new_shared_folder(dir: &Path) -> std::io::Result<PathBuf> {
    let folder = dir.join(SHARED).join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&folder)?;
    std::path::absolute(folder)
}

struct Inner {
    dir: PathBuf,
    store: Mutex<Store>,
    config: RwLock<Config>,
    secrets: Arc<dyn Secrets>,
    events: Box<dyn Fn(Event) + Send + Sync>,
    transcriber: TranscriberFactory,
    model: ModelFactory,
    /// Jobs being worked on. The condition variable wakes the workers.
    running: Mutex<HashMap<i64, Cancel>>,
    wake: Condvar,
    /// Why nothing is sent at the moment, and until when.
    blocked: Mutex<Option<(String, Instant)>>,
    /// Set while no new work may start, because the program is about to be replaced.
    held: AtomicBool,
    ai: Mutex<AiQueue>,
    ai_wake: Condvar,
    stop: Cancel,
}

pub struct Engine {
    inner: Arc<Inner>,
    watcher: Sender<Signal>,
}

impl Engine {
    pub fn start(
        dir: &Path,
        config: Config,
        secrets: Arc<dyn Secrets>,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::start_with(dir, config, secrets, events, Box::new(server), Box::new(model))
    }

    pub fn start_with(
        dir: &Path,
        config: Config,
        secrets: Arc<dyn Secrets>,
        events: impl Fn(Event) + Send + Sync + 'static,
        transcriber: TranscriberFactory,
        model: ModelFactory,
    ) -> Result<Self, String> {
        let open = || -> Result<Store, String> {
            std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
            let store = Store::open(&dir.join("history.db")).map_err(|error| error.to_string())?;
            store.recover().map_err(|error| error.to_string())?;
            Ok(store)
        };
        let store = open().map_err(|error| format!("The history in {} could not be opened: {error}", dir.display()))?;
        let summaries = store.wanting_summary().unwrap_or_default();
        let inner = Arc::new(Inner {
            dir: std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned()),
            store: store.into(),
            config: config.clone().into(),
            secrets,
            events: Box::new(events),
            transcriber,
            model,
            running: Mutex::default(),
            wake: Condvar::new(),
            blocked: Mutex::default(),
            held: AtomicBool::new(false),
            ai: Mutex::default(),
            ai_wake: Condvar::new(),
            stop: Cancel::default(),
        });
        for id in summaries {
            if config.ai.auto_summary && config.ai.is_ready() {
                inner.queue_summary(id);
            } else {
                let _ = inner.with_store(|store| store.summary_settled(id));
            }
        }
        for index in 0..MAX_PARALLEL {
            let inner = inner.clone();
            std::thread::spawn(move || inner.transcribe_loop(index));
        }
        std::thread::spawn({
            let inner = inner.clone();
            move || inner.ai_loop()
        });
        let (watcher, signals) = channel();
        std::thread::spawn({
            let inner = inner.clone();
            move || watch::run(&*inner, &signals)
        });
        let engine = Self { inner, watcher };
        engine.configure_watcher(&config);
        Ok(engine)
    }

    fn configure_watcher(&self, config: &Config) {
        let _ = self.watcher.send(Signal::Configure {
            folders: config.folders.clone(),
            settle: Duration::from_secs(config.settle_seconds.clamp(1, 600)),
        });
    }

    pub fn config(&self) -> Config {
        self.inner.config.read().unwrap().clone()
    }

    pub fn secrets(&self) -> &dyn Secrets {
        &*self.inner.secrets
    }

    /// Uses new settings (and secrets, which are read again) from now on.
    pub fn set_config(&self, config: Config) {
        let old = std::mem::replace(&mut *self.inner.config.write().unwrap(), config.clone());
        *self.inner.blocked.lock().unwrap() = None;
        let _ = self.inner.with_store(|store| store.hurry());
        if old.folders != config.folders || old.settle_seconds != config.settle_seconds {
            self.configure_watcher(&config);
        }
        self.inner.wake_workers();
    }

    /// Reads from or writes to the history.
    pub fn store<T>(&self, work: impl FnOnce(&mut Store) -> store::Result<T>) -> Result<T, String> {
        self.inner.with_store(work)
    }

    /// Queues files the user chose. Returns the ids; files already waiting are left out.
    pub fn add_files(&self, paths: &[PathBuf]) -> Result<Vec<i64>, String> {
        let ids = self.inner.with_store(|store| {
            let mut ids = Vec::new();
            for path in paths {
                if !store.is_pending(path)? {
                    ids.push(store.add(path)?);
                }
            }
            Ok(ids)
        })?;
        for id in &ids {
            self.inner.send(Event::Added { id: *id, watched: false });
        }
        self.inner.wake_workers();
        Ok(ids)
    }

    pub fn retry(&self, id: i64) -> Result<bool, String> {
        *self.inner.blocked.lock().unwrap() = None;
        let changed = self.inner.with_store(|store| store.retry(id))?;
        self.inner.send(Event::Changed { id });
        self.inner.wake_workers();
        Ok(changed)
    }

    /// Stops a recording that is waiting or being worked on.
    pub fn cancel(&self, id: i64) -> Result<(), String> {
        // Under this lock a worker cannot take the recording in between.
        let running = self.inner.running.lock().unwrap();
        if let Some(cancel) = running.get(&id) {
            cancel.cancel();
            return Ok(());
        }
        self.inner.with_store(|store| {
            if store.recording(id)?.is_some_and(|recording| recording.state == State::Queued) {
                store.set_state(id, State::Cancelled, "", 0)?;
            }
            Ok(())
        })?;
        self.inner.send(Event::Changed { id });
        Ok(())
    }

    /// Deletes a recording from the history. The file stays, unless it is the app's own copy
    /// of something that was shared with it.
    pub fn delete(&self, id: i64) -> Result<(), String> {
        let running = self.inner.running.lock().unwrap();
        if let Some(cancel) = running.get(&id) {
            cancel.cancel();
        }
        let recording = self.inner.with_store(|store| {
            let recording = store.recording(id)?;
            store.delete_recording(id)?;
            Ok(recording)
        })?;
        if let Some(path) = recording.map(|recording| recording.path)
            && path.starts_with(self.inner.dir.join(SHARED))
        {
            let _ = std::fs::remove_file(&path);
            // Only succeeds once the last file of the same share is gone.
            let _ = path.parent().map(std::fs::remove_dir);
        }
        Ok(())
    }

    /// Why recordings are waiting although a server is set up, or that none is.
    pub fn blocked(&self) -> Option<String> {
        self.inner.blocked.lock().unwrap().as_ref().map(|blocked| blocked.0.clone())
    }

    /// While held, nothing new is started: recordings and AI tasks wait. What runs already
    /// carries on.
    pub fn hold(&self, held: bool) {
        self.inner.held.store(held, Ordering::SeqCst);
        self.inner.wake_workers();
        // Taking the lock keeps the AI thread from missing this between its check and its wait.
        drop(self.inner.ai.lock().unwrap());
        self.inner.ai_wake.notify_all();
    }

    /// Whether quitting now would interrupt something: a transcription, an AI task, or one
    /// the user asked for that is still waiting.
    pub fn is_busy(&self) -> bool {
        if !self.inner.running.lock().unwrap().is_empty() {
            return true;
        }
        let queue = self.inner.ai.lock().unwrap();
        queue.running.is_some() || queue.jobs.iter().any(|job| !job.automatic)
    }

    /// Queues an AI task the user asked for, before automatic ones.
    pub fn run_task(&self, task: &'static Task, recordings: Vec<i64>, input: String) -> Result<(), String> {
        // Says at once what is missing instead of after a wait in the queue.
        (self.inner.model)(&self.config(), &*self.inner.secrets)?;
        let mut queue = self.inner.ai.lock().unwrap();
        let place = queue.jobs.iter().position(|job| job.automatic).unwrap_or(queue.jobs.len());
        queue.jobs.insert(place, AiJob { task, recordings, input, automatic: false });
        drop(queue);
        self.inner.ai_wake.notify_all();
        Ok(())
    }

    /// Stops the running AI task and forgets the waiting ones. Returns whether there was one.
    pub fn cancel_ai(&self) -> bool {
        let mut queue = self.inner.ai.lock().unwrap();
        let dropped: Vec<i64> = queue.jobs.drain(..).filter(|job| job.automatic).flat_map(|job| job.recordings).collect();
        let running = queue.running.as_ref().inspect(|running| running.0.cancel()).is_some();
        drop(queue);
        for id in &dropped {
            let _ = self.inner.with_store(|store| store.summary_settled(*id));
        }
        running || !dropped.is_empty()
    }

    /// Ends all work. Recordings in progress are taken up again at the next start.
    pub fn shut_down(&self) {
        self.inner.stop.cancel();
        let _ = self.watcher.send(Signal::Stop);
        for cancel in self.inner.running.lock().unwrap().values() {
            cancel.cancel();
        }
        if let Some((cancel, _)) = &self.inner.ai.lock().unwrap().running {
            cancel.cancel();
        }
        self.inner.wake_workers();
        self.inner.ai_wake.notify_all();
        let until = Instant::now() + Duration::from_secs(2);
        while !self.inner.running.lock().unwrap().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Inner {
    fn send(&self, event: Event) {
        (self.events)(event);
    }

    fn with_store<T>(&self, work: impl FnOnce(&mut Store) -> store::Result<T>) -> Result<T, String> {
        work(&mut self.store.lock().unwrap()).map_err(|error| format!("The history could not be used: {error}"))
    }

    fn wake_workers(&self) {
        // Taking the lock keeps a worker from missing this between its check and its wait.
        drop(self.running.lock().unwrap());
        self.wake.notify_all();
    }

    // Transcriptions

    fn is_held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    fn is_blocked(&self) -> bool {
        self.blocked.lock().unwrap().as_ref().is_some_and(|blocked| Instant::now() < blocked.1)
    }

    fn transcribe_loop(&self, index: usize) {
        let mut running = self.running.lock().unwrap();
        while !self.stop.is_cancelled() {
            let allowed = index < self.config.read().unwrap().parallel.clamp(1, MAX_PARALLEL);
            let next = if allowed && !self.is_held() && !self.is_blocked() {
                self.with_store(|store| store.claim(now())).unwrap_or_else(|error| {
                    self.send(Event::Problem(error));
                    None
                })
            } else {
                None
            };
            let Some(recording) = next else {
                running = self.wait(running);
                continue;
            };
            let cancel = Cancel::default();
            running.insert(recording.id, cancel.clone());
            drop(running);
            self.send(Event::Changed { id: recording.id });
            self.transcribe(recording.id, &recording.path, recording.attempts, &cancel);
            running = self.running.lock().unwrap();
            running.remove(&recording.id);
        }
    }

    fn wait<'a>(&self, running: MutexGuard<'a, HashMap<i64, Cancel>>) -> MutexGuard<'a, HashMap<i64, Cancel>> {
        // Later tries become due without anyone calling.
        self.wake.wait_timeout(running, Duration::from_secs(5)).unwrap().0
    }

    fn transcribe(&self, id: i64, path: &Path, attempts: u32, cancel: &Cancel) {
        let config = self.config.read().unwrap().clone();
        let job = Job {
            path: path.to_owned(),
            language: config.language.clone(),
            translate: config.translate,
            peer: config.peer.clone(),
            peer_fallback: config.peer_fallback,
        };
        let mut segments = BTreeMap::new();
        let mut on_progress = |progress| {
            let text = match progress {
                Progress::Uploading { percent } => format!("Sending, {percent} percent"),
                Progress::Waiting => "Waiting for a free computer".into(),
                Progress::Assigned { peer } => format!("Transcribing on {peer}"),
                Progress::Segment { part, segment } => {
                    segments.insert((part, segment.start_ms), segment.text);
                    let text = segments.values().map(|text| text.trim()).collect::<Vec<_>>().join(" ");
                    return self.send(Event::Partial { id, text: paragraphs(&text).join("\n") });
                }
            };
            self.send(Event::Progress { id, text });
        };
        let result = (self.transcriber)(&config, &*self.secrets)
            .map_err(|message| Failure::new(FailureKind::Setup, message))
            .and_then(|transcriber| transcriber.transcribe(&job, cancel, &mut on_progress));
        let outcome = match result {
            Ok(transcript) => {
                let summarize = config.ai.auto_summary && config.ai.is_ready() && !transcript.text.trim().is_empty();
                self.with_store(|store| store.finish(id, &transcript, summarize)).map(|()| {
                    self.send(Event::Finished { id });
                    if summarize {
                        self.queue_summary(id);
                    }
                })
            }
            Err(failure) => self.failed(id, attempts, failure),
        };
        if let Err(error) = outcome {
            self.send(Event::Problem(error));
        }
    }

    fn failed(&self, id: i64, attempts: u32, failure: Failure) -> Result<(), String> {
        let Failure { kind, message } = failure;
        // Seconds until the next try; `None` gives up.
        let wait = match kind {
            FailureKind::Cancelled if self.stop.is_cancelled() => {
                return self.with_store(|store| store.set_state(id, State::Queued, "", 0));
            }
            FailureKind::Cancelled => {
                self.with_store(|store| store.set_state(id, State::Cancelled, "", 0))?;
                self.send(Event::Changed { id });
                return Ok(());
            }
            FailureKind::Permanent => None,
            FailureKind::Temporary => {
                (attempts < MAX_ATTEMPTS).then(|| [60, 300, 900, 3600][(attempts.max(1) as usize - 1).min(3)])
            }
            FailureKind::Offline => Some(i64::from(attempts.min(10)) * 30),
            FailureKind::Setup => {
                let mut blocked = self.blocked.lock().unwrap();
                let known = blocked.as_ref().is_some_and(|old| old.0 == message);
                *blocked = Some((message.clone(), Instant::now() + Duration::from_secs(600)));
                drop(blocked);
                self.with_store(|store| store.set_state(id, State::Queued, &message, 0))?;
                self.send(Event::Changed { id });
                if !known {
                    self.send(Event::Problem(message));
                }
                return Ok(());
            }
        };
        self.with_store(|store| match wait {
            Some(seconds) => store.set_state(id, State::Queued, &message, now() + seconds),
            None => store.set_state(id, State::Failed, &message, 0),
        })?;
        self.send(Event::Failed { id, message, retry: wait.is_some() });
        Ok(())
    }

    // AI

    fn queue_summary(&self, id: i64) {
        let task = ai::task("summary").expect("part of the list");
        let job = AiJob { task, recordings: vec![id], input: String::new(), automatic: true };
        self.ai.lock().unwrap().jobs.push_back(job);
        self.ai_wake.notify_all();
    }

    fn ai_loop(&self) {
        let mut busy = false;
        let mut queue = self.ai.lock().unwrap();
        while !self.stop.is_cancelled() {
            let next = if self.is_held() { None } else { queue.jobs.pop_front() };
            let Some(job) = next else {
                if busy {
                    busy = false;
                    drop(queue);
                    self.send(Event::AiProgress(None));
                    queue = self.ai.lock().unwrap();
                    continue;
                }
                queue = self.ai_wake.wait(queue).unwrap();
                continue;
            };
            busy = true;
            let cancel = Cancel::default();
            queue.running = Some((cancel.clone(), job.automatic));
            drop(queue);
            let AiJob { task, recordings, automatic, .. } = &job;
            match self.run_ai(&job, &cancel) {
                Ok(()) => {}
                Err(AiError::Cancelled) if self.stop.is_cancelled() => return,
                Err(AiError::Cancelled) if *automatic => {
                    let _ = self.with_store(|store| store.summary_settled(recordings[0]));
                }
                Err(AiError::Cancelled) => {}
                // An automatic summary that failed is tried again at the next start.
                Err(AiError::Failed(message)) => {
                    let name = task.menu.replace('&', "").replace("...", "");
                    self.send(Event::AiFailed { message: format!("{name} did not work. {message}"), automatic: *automatic });
                }
            }
            queue = self.ai.lock().unwrap();
            queue.running = None;
        }
    }

    fn run_ai(&self, job: &AiJob, cancel: &Cancel) -> Result<(), AiError> {
        let config = self.config.read().unwrap().clone();
        let mut sources = Vec::new();
        for id in &job.recordings {
            let found =
                self.with_store(|store| Ok(store.recording(*id)?.zip(store.transcript(*id)?))).map_err(AiError::Failed)?;
            if let Some((recording, transcript)) = found {
                sources.push((*id, Source { name: recording.name, language: transcript.language, text: transcript.text }));
            }
        }
        if sources.is_empty() {
            // Deleted while it waited.
            return if job.automatic { Ok(()) } else { Err(AiError::Failed("There is no transcript to work on.".into())) };
        }
        let model = (self.model)(&config, &*self.secrets).map_err(AiError::Failed)?;
        let groups: Vec<&[(i64, Source)]> = match job.task.shape {
            Shape::Digest => vec![&sources],
            Shape::Rewrite => sources.chunks(1).collect(),
        };
        let mut failure = None;
        for group in groups {
            let texts: Vec<Source> = group.iter().map(|entry| entry.1.clone()).collect();
            let name = if let [only] = group { only.1.name.clone() } else { format!("{} recordings", group.len()) };
            let mut progress = |step: String| self.send(Event::AiProgress(Some(format!("AI, {name}: {step}"))));
            let run = ai::run(&*model, job.task, &texts, &job.input, &config.ai.output_language, cancel, &mut progress);
            let outcome = match run {
                Ok(outcome) => outcome,
                Err(AiError::Cancelled) => return Err(AiError::Cancelled),
                // One bad transcript should not keep the others from their turn.
                Err(AiError::Failed(message)) => {
                    failure = Some(if sources.len() > 1 && group.len() == 1 { format!("{name}: {message}") } else { message });
                    continue;
                }
            };
            let saved = self
                .with_store(|store| {
                    // Recordings may have been deleted in the meantime.
                    let mut ids = Vec::new();
                    for (id, _) in group {
                        if store.recording(*id)?.is_some() {
                            ids.push(*id);
                        }
                    }
                    if ids.is_empty() {
                        return Ok(None);
                    }
                    let result = store.add_result(&NewResult {
                        task: job.task.id,
                        title: &outcome.title,
                        text: &outcome.text,
                        origin: &outcome.origin,
                        sources: &ids,
                    })?;
                    if job.task.id == "summary" && ids.len() == 1 {
                        store.summary_settled(ids[0])?;
                    }
                    Ok(Some((result, ids)))
                })
                .map_err(AiError::Failed)?;
            if let Some((result, sources)) = saved {
                self.send(Event::AiFinished { result, sources, automatic: job.automatic });
            }
        }
        failure.map_or(Ok(()), |message| Err(AiError::Failed(message)))
    }
}

impl watch::Host for Inner {
    fn store<T>(&self, work: impl FnOnce(&mut Store) -> store::Result<T>) -> Result<T, String> {
        self.with_store(work)
    }
    fn queued(&self, id: i64, _: &Path) {
        self.send(Event::Added { id, watched: true });
        self.wake_workers();
    }
    fn problem(&self, text: String) {
        self.send(Event::Problem(text));
    }
}
