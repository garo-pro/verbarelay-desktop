//! Watches folders for new recordings.
//!
//! Windows' change notifications only wake the watcher up; what counts is always a look at
//! the folder itself, so files that arrived while the app was closed, or on a network drive
//! that reports nothing, are found as well.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
use sha2::{Digest, Sha256};

use crate::config::WatchFolder;
use crate::server::is_recording;
use crate::store::{self, Stamp, Store};

/// How often folders are looked at without any notification.
const RESCAN: Duration = Duration::from_secs(30);
/// How often files that are still arriving are checked.
const POLL: Duration = Duration::from_secs(1);

pub enum Signal {
    /// Something happened in a watched folder.
    Changed,
    /// New folders or settings.
    Configure {
        folders: Vec<WatchFolder>,
        settle: Duration,
    },
    Stop,
}

/// What the watcher needs from the rest of the app.
pub trait Host {
    fn store<T>(&self, work: impl FnOnce(&mut Store) -> store::Result<T>) -> Result<T, String>;
    fn queued(&self, id: i64, path: &Path);
    fn problem(&self, text: String);
}

struct Candidate {
    stamp: Stamp,
    since: Instant,
}

#[derive(Default)]
struct State {
    folders: Vec<WatchFolder>,
    settle: Duration,
    handled: HashMap<PathBuf, Stamp>,
    candidates: HashMap<PathBuf, Candidate>,
    /// Folders whose existing files are noted.
    known: HashSet<PathBuf>,
    /// Folders that could not be read, so each is reported once.
    unreachable: HashSet<PathBuf>,
    notifier: Option<RecommendedWatcher>,
    notified: HashSet<PathBuf>,
}

/// Runs until `Signal::Stop` or until all senders are gone.
pub fn run(host: &impl Host, signals: &Receiver<Signal>) {
    let (sender, changes) = channel::<()>();
    let mut state = State::default();
    match host.store(|store| Ok((store.handled()?, store.folders()?))) {
        Ok((handled, folders)) => {
            state.handled = handled.into_iter().collect();
            state.known = folders.into_iter().collect();
        }
        Err(error) => return host.problem(format!("Watching folders does not work: {error}")),
    }
    state.notifier = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if !matches!(event, Ok(event) if event.kind.is_access()) {
            let _ = sender.send(());
        }
    })
    .ok();
    let mut next_scan = Instant::now() + RESCAN;
    loop {
        let wait = if state.candidates.is_empty() { next_scan.saturating_duration_since(Instant::now()) } else { POLL };
        // Settings arrive on `signals`, notifications on `changes`: a short wait covers both.
        match signals.recv_timeout(wait.min(POLL)) {
            Ok(Signal::Configure { folders, settle }) => {
                state.configure(host, folders, settle);
                next_scan = Instant::now();
            }
            Ok(Signal::Changed) => next_scan = Instant::now(),
            Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if changes.try_iter().count() > 0 {
            next_scan = Instant::now();
        }
        if Instant::now() >= next_scan {
            state.scan(host);
            next_scan = Instant::now() + RESCAN;
        }
        state.settle(host);
    }
}

/// Recordings in a folder with their stamps.
fn list(folder: &Path, subfolders: bool) -> std::io::Result<Vec<(PathBuf, Stamp)>> {
    let mut files = Vec::new();
    let mut open = vec![folder.to_owned()];
    while let Some(directory) = open.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if directory == folder => return Err(error),
            // A subfolder without access should not hide the others.
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            // Links are not followed, so a folder cannot lead back into itself.
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if subfolders {
                    open.push(entry.path());
                }
            } else if kind.is_file()
                && is_recording(&entry.path())
                && !entry.file_name().to_string_lossy().starts_with(['.', '~'])
                && let Ok(metadata) = std::fs::metadata(entry.path())
            {
                files.push((entry.path(), Stamp::of(&metadata)));
            }
        }
    }
    files.sort_by_key(|file| file.1.modified);
    Ok(files)
}

/// Opens a file unless another program is still writing it.
fn open_finished(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Sharing only reading makes this fail while anyone has the file open for writing.
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
    }
    #[cfg(not(windows))]
    File::open(path)
}

fn hash(mut file: File) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

impl State {
    fn configure(&mut self, host: &impl Host, folders: Vec<WatchFolder>, settle: Duration) {
        self.settle = settle;
        // A folder that is taken out and added again later starts afresh.
        let gone: Vec<PathBuf> =
            self.known.iter().filter(|path| !folders.iter().any(|folder| folder.path == **path)).cloned().collect();
        for path in gone {
            if let Err(error) = host.store(|store| store.remove_folder(&path)) {
                host.problem(error);
            }
            self.known.remove(&path);
        }
        if let Some(notifier) = &mut self.notifier {
            for path in self.notified.drain() {
                let _ = notifier.unwatch(&path);
            }
        }
        self.unreachable.clear();
        self.candidates.clear();
        self.folders = folders;
    }

    fn scan(&mut self, host: &impl Host) {
        let mut present = HashSet::new();
        for folder in self.folders.clone() {
            let files = match list(&folder.path, folder.subfolders) {
                Ok(files) => files,
                Err(error) => {
                    self.notified.remove(&folder.path);
                    if self.unreachable.insert(folder.path.clone()) {
                        host.problem(format!("The watched folder {} cannot be read: {error}", folder.path.display()));
                    }
                    continue;
                }
            };
            self.unreachable.remove(&folder.path);
            if !self.notified.contains(&folder.path)
                && let Some(notifier) = &mut self.notifier
            {
                let mode = if folder.subfolders { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
                if notifier.watch(&folder.path, mode).is_ok() {
                    self.notified.insert(folder.path.clone());
                }
            }
            if !self.known.contains(&folder.path) {
                // What is still being written when the folder is added counts as new.
                let existing: Vec<_> = if folder.include_existing {
                    Vec::new()
                } else {
                    files.iter().filter(|file| open_finished(&file.0).is_ok()).cloned().collect()
                };
                if let Err(error) = host.store(|store| store.add_folder(&folder.path, &existing)) {
                    host.problem(error);
                    continue;
                }
                for (path, stamp) in existing {
                    self.handled.entry(path).or_insert(stamp);
                }
                self.known.insert(folder.path.clone());
            }
            for (path, stamp) in files {
                if self.handled.get(&path) != Some(&stamp) {
                    self.candidates.entry(path.clone()).or_insert_with(|| Candidate { stamp, since: Instant::now() });
                }
                present.insert(path);
            }
        }
        self.candidates.retain(|path, _| present.contains(path));
    }

    /// Queues the files that have stopped growing.
    fn settle(&mut self, host: &impl Host) {
        let mut paths: Vec<PathBuf> = self.candidates.keys().cloned().collect();
        paths.sort();
        for path in paths {
            let Some(stamp) = std::fs::metadata(&path).ok().map(|metadata| Stamp::of(&metadata)) else {
                self.candidates.remove(&path);
                continue;
            };
            let candidate = self.candidates.get_mut(&path).expect("listed above");
            if candidate.stamp != stamp {
                *candidate = Candidate { stamp, since: Instant::now() };
                continue;
            }
            if stamp.size == 0 || candidate.since.elapsed() < self.settle {
                continue;
            }
            // Still open somewhere, or on a drive that is busy: look again next time.
            let Ok(hash) = open_finished(&path).and_then(hash) else { continue };
            if std::fs::metadata(&path).ok().map(|metadata| Stamp::of(&metadata)) != Some(stamp) {
                continue;
            }
            // Moved, renamed or copied files are the same recording.
            let result = host.store(|store| {
                let new = !store.is_hash_handled(&hash)?;
                store.handle(&path, stamp, &hash, new)
            });
            match result {
                Ok(id) => {
                    self.handled.insert(path.clone(), stamp);
                    self.candidates.remove(&path);
                    if let Some(id) = id {
                        host.queued(id, &path);
                    }
                }
                Err(error) => {
                    // Try again after the usual wait instead of once a second.
                    candidate.since = Instant::now() + RESCAN;
                    host.problem(error);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Write;

    struct TestHost {
        store: RefCell<Store>,
        queued: RefCell<Vec<String>>,
        problems: RefCell<Vec<String>>,
    }

    impl Host for TestHost {
        fn store<T>(&self, work: impl FnOnce(&mut Store) -> store::Result<T>) -> Result<T, String> {
            work(&mut self.store.borrow_mut()).map_err(|error| error.to_string())
        }
        fn queued(&self, _: i64, path: &Path) {
            self.queued.borrow_mut().push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
        fn problem(&self, text: String) {
            self.problems.borrow_mut().push(text);
        }
    }

    fn host() -> TestHost {
        TestHost { store: Store::in_memory().unwrap().into(), queued: RefCell::default(), problems: RefCell::default() }
    }

    fn state(host: &TestHost, folder: &Path, include_existing: bool) -> State {
        let mut state = State {
            handled: host.store(|store| store.handled()).unwrap().into_iter().collect(),
            known: host.store(|store| store.folders()).unwrap().into_iter().collect(),
            ..State::default()
        };
        let folder = WatchFolder { path: folder.into(), subfolders: true, include_existing };
        state.configure(host, vec![folder], Duration::from_millis(30));
        state
    }

    fn round(state: &mut State, host: &TestHost) -> Vec<String> {
        state.scan(host);
        state.settle(host);
        std::thread::sleep(Duration::from_millis(50));
        state.settle(host);
        host.queued.take()
    }

    #[test]
    fn only_new_files_are_queued_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("old.mp3", "old");
        let host = host();
        let mut watcher = state(&host, dir.path(), false);
        assert!(round(&mut watcher, &host).is_empty());
        write("new.mp3", "new");
        write("notes.txt", "text");
        write("empty.wav", "");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        write("sub/deep.ogg", "deep");
        assert_eq!(round(&mut watcher, &host), ["new.mp3", "deep.ogg"]);
        assert!(round(&mut watcher, &host).is_empty());
        // Renamed: the same recording.
        std::fs::rename(dir.path().join("new.mp3"), dir.path().join("renamed.mp3")).unwrap();
        assert!(round(&mut watcher, &host).is_empty());
        // After a restart, only what arrived in between.
        write("later.wav", "later");
        let mut watcher = state(&host, dir.path(), false);
        assert_eq!(round(&mut watcher, &host), ["later.wav"]);
    }

    #[test]
    fn existing_files_are_queued_on_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.mp3"), "old").unwrap();
        let host = host();
        assert_eq!(round(&mut state(&host, dir.path(), true), &host), ["old.mp3"]);
    }

    #[test]
    fn a_file_that_is_being_written_waits() {
        let dir = tempfile::tempdir().unwrap();
        let host = host();
        let mut watcher = state(&host, dir.path(), false);
        round(&mut watcher, &host);
        let mut file = File::create(dir.path().join("grow.wav")).unwrap();
        file.write_all(b"one").unwrap();
        file.sync_all().unwrap();
        // Nothing changes, but it is still open for writing.
        assert!(round(&mut watcher, &host).is_empty());
        file.write_all(b"two").unwrap();
        drop(file);
        assert_eq!(round(&mut watcher, &host), ["grow.wav"]);
    }

    #[test]
    fn a_missing_folder_is_reported_once_and_picked_up_later() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("later");
        let host = host();
        let mut watcher = state(&host, &folder, false);
        round(&mut watcher, &host);
        round(&mut watcher, &host);
        assert_eq!(host.problems.borrow().len(), 1);
        std::fs::create_dir(&folder).unwrap();
        round(&mut watcher, &host);
        std::fs::write(folder.join("a.mp3"), "a").unwrap();
        assert_eq!(round(&mut watcher, &host), ["a.mp3"]);
    }
}
