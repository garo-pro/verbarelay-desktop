//! The history: recordings with their transcripts, AI results and the files already handled.
//!
//! Queued work is part of it, so nothing is lost when the app ends in the middle of a job.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::server::{Segment, Transcript};

pub use rusqlite::Error;
pub type Result<T> = rusqlite::Result<T>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    Working,
    Done,
    Failed,
    Cancelled,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    fn from_name(name: &str) -> Self {
        match name {
            "queued" => Self::Queued,
            "working" => Self::Working,
            "done" => Self::Done,
            "cancelled" => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

/// A recording without its long text.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub id: i64,
    pub path: PathBuf,
    pub name: String,
    pub state: State,
    pub error: String,
    pub attempts: u32,
    /// When it may be tried next, in seconds since 1970.
    pub next_try: i64,
    pub added: i64,
    pub duration_ms: u64,
    pub language: String,
    pub preview: String,
}

/// An AI result. The transcript it came from is never changed.
#[derive(Debug, Clone, PartialEq)]
pub struct AiResult {
    pub id: i64,
    /// Id of the task in `ai::TASKS`.
    pub task: String,
    /// What to call it: "Summary", "Translation into French", "Answer: …".
    pub title: String,
    pub text: String,
    /// Which model wrote it and where it ran.
    pub origin: String,
    pub created: i64,
    pub sources: Vec<i64>,
}

pub struct NewResult<'a> {
    pub task: &'a str,
    pub title: &'a str,
    pub text: &'a str,
    pub origin: &'a str,
    pub sources: &'a [i64],
}

/// What identifies a version of a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    /// Nanoseconds since 1970.
    pub modified: i64,
}

impl Stamp {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let modified = modified.duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        Self { size: metadata.len(), modified }
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

pub struct Store {
    db: Connection,
}

const COLUMNS: &str = "id, path, name, state, error, attempts, next_try, added, duration_ms, language, substr(text, 1, 200)";

fn recording(row: &Row) -> Result<Recording> {
    Ok(Recording {
        id: row.get(0)?,
        path: row.get::<_, String>(1)?.into(),
        name: row.get(2)?,
        state: State::from_name(&row.get::<_, String>(3)?),
        error: row.get(4)?,
        attempts: row.get(5)?,
        next_try: row.get(6)?,
        added: row.get(7)?,
        duration_ms: row.get::<_, i64>(8)?.max(0) as u64,
        language: row.get(9)?,
        preview: row.get::<_, String>(10)?.trim().to_owned(),
    })
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Escapes what LIKE treats as a wildcard.
fn like(word: &str) -> String {
    format!("%{}%", word.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::prepare(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(db: Connection) -> Result<Self> {
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.pragma_update(None, "foreign_keys", true)?;
        // `search` holds name and text in lower case, because LIKE only knows ASCII.
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS recordings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                state TEXT NOT NULL,
                error TEXT NOT NULL DEFAULT '',
                attempts INTEGER NOT NULL DEFAULT 0,
                next_try INTEGER NOT NULL DEFAULT 0,
                added INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                language TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                text TEXT NOT NULL DEFAULT '',
                segments TEXT NOT NULL DEFAULT '[]',
                notices TEXT NOT NULL DEFAULT '[]',
                wants_summary INTEGER NOT NULL DEFAULT 0,
                search TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS recordings_state ON recordings(state, next_try);
            CREATE TABLE IF NOT EXISTS results (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task TEXT NOT NULL,
                title TEXT NOT NULL,
                text TEXT NOT NULL,
                origin TEXT NOT NULL,
                created INTEGER NOT NULL,
                search TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sources (
                result INTEGER NOT NULL REFERENCES results(id) ON DELETE CASCADE,
                recording INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                PRIMARY KEY (result, recording)
            );
            CREATE INDEX IF NOT EXISTS sources_recording ON sources(recording);
            CREATE TABLE IF NOT EXISTS handled (
                path TEXT PRIMARY KEY,
                size INTEGER NOT NULL,
                modified INTEGER NOT NULL,
                hash TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS handled_hash ON handled(hash);
            CREATE TABLE IF NOT EXISTS folders (path TEXT PRIMARY KEY);
            PRAGMA user_version = 1;",
        )?;
        Ok(Self { db })
    }

    // Recordings

    pub fn add(&self, path: &Path) -> Result<i64> {
        let name = file_name(path);
        self.db.execute(
            "INSERT INTO recordings (path, name, state, added, search) VALUES (?1, ?2, 'queued', ?3, ?4)",
            params![path.to_string_lossy(), name, now(), name.to_lowercase()],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Whether this file is waiting or being worked on.
    pub fn is_pending(&self, path: &Path) -> Result<bool> {
        self.db.query_row(
            "SELECT EXISTS (SELECT 1 FROM recordings WHERE path = ?1 COLLATE NOCASE AND state IN ('queued', 'working'))",
            [path.to_string_lossy()],
            |row| row.get(0),
        )
    }

    /// Takes the next recording that is due and marks it as being worked on.
    pub fn claim(&self, now: i64) -> Result<Option<Recording>> {
        self.db
            .query_row(
                &format!(
                    "UPDATE recordings SET state = 'working', attempts = attempts + 1 WHERE id =
                     (SELECT id FROM recordings WHERE state = 'queued' AND next_try <= ?1 ORDER BY next_try > 0, id LIMIT 1)
                     RETURNING {COLUMNS}"
                ),
                [now],
                recording,
            )
            .optional()
    }

    /// Puts work back that was cut off when the app ended.
    pub fn recover(&self) -> Result<usize> {
        self.db.execute("UPDATE recordings SET state = 'queued', next_try = 0 WHERE state = 'working'", [])
    }

    pub fn finish(&self, id: i64, transcript: &Transcript, wants_summary: bool) -> Result<()> {
        let text = transcript.text.trim();
        let changed = self.db.execute(
            "UPDATE recordings SET state = 'done', error = '', duration_ms = ?2, language = ?3, model = ?4, text = ?5,
             segments = ?6, notices = ?7, wants_summary = ?8 WHERE id = ?1",
            params![
                id,
                transcript.duration_ms as i64,
                transcript.language,
                transcript.model,
                text,
                serde_json::to_string(&transcript.segments).unwrap_or_default(),
                serde_json::to_string(&transcript.notices).unwrap_or_default(),
                wants_summary,
            ],
        )?;
        // It may have been deleted while it was transcribed.
        if changed == 0 { Ok(()) } else { self.index_name(id) }
    }

    /// Updates what the search looks through; SQLite's own lower() leaves umlauts alone.
    fn index_name(&self, id: i64) -> Result<()> {
        let (name, text): (String, String) =
            self.db.query_row("SELECT name, text FROM recordings WHERE id = ?1", [id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let search = format!("{name}\n{text}").to_lowercase();
        self.db.execute("UPDATE recordings SET search = ?2 WHERE id = ?1", params![id, search])?;
        Ok(())
    }

    /// Ends an attempt without a transcript. `next_try` only matters for `Queued`.
    pub fn set_state(&self, id: i64, state: State, error: &str, next_try: i64) -> Result<()> {
        self.db.execute(
            "UPDATE recordings SET state = ?2, error = ?3, next_try = ?4 WHERE id = ?1",
            params![id, state.name(), error, next_try],
        )?;
        Ok(())
    }

    /// Queues a recording that failed or was cancelled once more, from the start.
    pub fn retry(&self, id: i64) -> Result<bool> {
        let changed = self.db.execute(
            "UPDATE recordings SET state = 'queued', error = '', attempts = 0, next_try = 0
             WHERE id = ?1 AND (state IN ('failed', 'cancelled') OR (state = 'queued' AND next_try > 0))",
            [id],
        )?;
        Ok(changed > 0)
    }

    /// Makes everything that waits for a later try due now.
    pub fn hurry(&self) -> Result<()> {
        self.db.execute("UPDATE recordings SET next_try = 0 WHERE state = 'queued'", [])?;
        Ok(())
    }

    pub fn recording(&self, id: i64) -> Result<Option<Recording>> {
        self.db.query_row(&format!("SELECT {COLUMNS} FROM recordings WHERE id = ?1"), [id], recording).optional()
    }

    pub fn transcript(&self, id: i64) -> Result<Option<Transcript>> {
        self.db
            .query_row(
                "SELECT text, language, model, duration_ms, segments, notices FROM recordings WHERE id = ?1 AND state = 'done'",
                [id],
                |row| {
                    Ok(Transcript {
                        text: row.get(0)?,
                        language: row.get(1)?,
                        model: row.get(2)?,
                        duration_ms: row.get::<_, i64>(3)?.max(0) as u64,
                        segments: serde_json::from_str::<Vec<Segment>>(&row.get::<_, String>(4)?).unwrap_or_default(),
                        notices: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
                    })
                },
            )
            .optional()
    }

    pub fn rename(&self, id: i64, name: &str) -> Result<()> {
        self.db.execute("UPDATE recordings SET name = ?2 WHERE id = ?1", params![id, name])?;
        self.index_name(id)
    }

    /// Recordings, newest first, whose name, text or AI results contain every word.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Recording>> {
        let words: Vec<String> = query.split_whitespace().map(like).collect();
        let mut sql = format!("SELECT {COLUMNS} FROM recordings r WHERE 1");
        for index in 1..=words.len() {
            sql += &format!(
                " AND (search LIKE ?{index} ESCAPE '\\' OR EXISTS (SELECT 1 FROM sources s JOIN results a ON a.id = s.result
                 WHERE s.recording = r.id AND a.search LIKE ?{index} ESCAPE '\\'))"
            );
        }
        sql += &format!(" ORDER BY id DESC LIMIT {limit}");
        let mut statement = self.db.prepare_cached(&sql)?;
        statement.query_map(params_from_iter(&words), recording)?.collect()
    }

    pub fn delete_recording(&self, id: i64) -> Result<()> {
        // Results about this recording alone go with it; ones about several stay.
        self.db.execute(
            "DELETE FROM results WHERE id IN (SELECT result FROM sources WHERE recording = ?1)
             AND (SELECT COUNT(*) FROM sources WHERE result = results.id) = 1",
            [id],
        )?;
        self.db.execute("DELETE FROM recordings WHERE id = ?1", [id])?;
        Ok(())
    }

    /// (waiting, being worked on)
    pub fn pending(&self) -> Result<(u32, u32)> {
        self.db.query_row(
            "SELECT COUNT(*) FILTER (WHERE state = 'queued'), COUNT(*) FILTER (WHERE state = 'working') FROM recordings",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }

    // AI results

    pub fn wanting_summary(&self) -> Result<Vec<i64>> {
        let mut statement = self.db.prepare("SELECT id FROM recordings WHERE wants_summary AND state = 'done' ORDER BY id")?;
        statement.query_map([], |row| row.get(0))?.collect()
    }

    pub fn summary_settled(&self, id: i64) -> Result<()> {
        self.db.execute("UPDATE recordings SET wants_summary = 0 WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn add_result(&mut self, result: &NewResult) -> Result<i64> {
        let transaction = self.db.transaction()?;
        let search = format!("{}\n{}", result.title, result.text).to_lowercase();
        transaction.execute(
            "INSERT INTO results (task, title, text, origin, created, search) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![result.task, result.title, result.text, result.origin, now(), search],
        )?;
        let id = transaction.last_insert_rowid();
        for (position, source) in result.sources.iter().enumerate() {
            transaction.execute(
                "INSERT INTO sources (result, recording, position) VALUES (?1, ?2, ?3)",
                params![id, source, position as i64],
            )?;
        }
        transaction.commit()?;
        Ok(id)
    }

    fn results(&self, condition: &str, id: i64) -> Result<Vec<AiResult>> {
        let mut statement = self.db.prepare_cached(&format!(
            "SELECT id, task, title, text, origin, created FROM results WHERE {condition} ORDER BY id DESC"
        ))?;
        let rows: Vec<AiResult> = statement
            .query_map([id], |row| {
                Ok(AiResult {
                    id: row.get(0)?,
                    task: row.get(1)?,
                    title: row.get(2)?,
                    text: row.get(3)?,
                    origin: row.get(4)?,
                    created: row.get(5)?,
                    sources: Vec::new(),
                })
            })?
            .collect::<Result<_>>()?;
        let mut sources = self.db.prepare_cached("SELECT recording FROM sources WHERE result = ?1 ORDER BY position")?;
        rows.into_iter()
            .map(|mut row| {
                row.sources = sources.query_map([row.id], |source| source.get(0))?.collect::<Result<_>>()?;
                Ok(row)
            })
            .collect()
    }

    /// Everything written about a recording, newest first.
    pub fn results_for(&self, recording: i64) -> Result<Vec<AiResult>> {
        self.results("id IN (SELECT result FROM sources WHERE recording = ?1)", recording)
    }

    pub fn result(&self, id: i64) -> Result<Option<AiResult>> {
        Ok(self.results("id = ?1", id)?.pop())
    }

    pub fn delete_result(&self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM results WHERE id = ?1", [id])?;
        Ok(())
    }

    // Watched folders

    /// Every file already dealt with.
    pub fn handled(&self) -> Result<Vec<(PathBuf, Stamp)>> {
        let mut statement = self.db.prepare("SELECT path, size, modified FROM handled")?;
        statement
            .query_map([], |row| {
                let stamp = Stamp { size: row.get::<_, i64>(1)? as u64, modified: row.get(2)? };
                Ok((PathBuf::from(row.get::<_, String>(0)?), stamp))
            })?
            .collect()
    }

    pub fn is_hash_handled(&self, hash: &str) -> Result<bool> {
        self.db.query_row("SELECT EXISTS (SELECT 1 FROM handled WHERE hash = ?1)", [hash], |row| row.get(0))
    }

    /// Remembers a file, and queues it as well if `queue` is set: both or neither, so a crash
    /// can neither lose a recording nor transcribe it twice.
    pub fn handle(&mut self, path: &Path, stamp: Stamp, hash: &str, queue: bool) -> Result<Option<i64>> {
        let transaction = self.db.transaction()?;
        transaction.execute(
            "INSERT OR REPLACE INTO handled (path, size, modified, hash) VALUES (?1, ?2, ?3, ?4)",
            params![path.to_string_lossy(), stamp.size as i64, stamp.modified, hash],
        )?;
        let mut id = None;
        if queue {
            let name = file_name(path);
            transaction.execute(
                "INSERT INTO recordings (path, name, state, added, search) VALUES (?1, ?2, 'queued', ?3, ?4)",
                params![path.to_string_lossy(), name, now(), name.to_lowercase()],
            )?;
            id = Some(transaction.last_insert_rowid());
        }
        transaction.commit()?;
        Ok(id)
    }

    /// Folders whose files at the time of adding have been noted.
    pub fn folders(&self) -> Result<Vec<PathBuf>> {
        let mut statement = self.db.prepare("SELECT path FROM folders")?;
        statement.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?.collect()
    }

    /// Starts watching a folder, with `existing` as the files to leave alone.
    pub fn add_folder(&mut self, folder: &Path, existing: &[(PathBuf, Stamp)]) -> Result<()> {
        let transaction = self.db.transaction()?;
        for (path, stamp) in existing {
            transaction.execute(
                "INSERT OR IGNORE INTO handled (path, size, modified) VALUES (?1, ?2, ?3)",
                params![path.to_string_lossy(), stamp.size as i64, stamp.modified],
            )?;
        }
        transaction.execute("INSERT OR IGNORE INTO folders (path) VALUES (?1)", [folder.to_string_lossy()])?;
        transaction.commit()
    }

    pub fn remove_folder(&self, folder: &Path) -> Result<()> {
        self.db.execute("DELETE FROM folders WHERE path = ?1", [folder.to_string_lossy()])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript(text: &str) -> Transcript {
        Transcript { text: text.into(), language: "de".into(), duration_ms: 1000, ..Transcript::default() }
    }

    #[test]
    fn work_is_claimed_once_and_recovered() {
        let store = Store::in_memory().unwrap();
        let id = store.add(Path::new("C:\\a\\Memo.mp3")).unwrap();
        assert!(store.is_pending(Path::new("c:\\A\\memo.mp3")).unwrap());
        assert_eq!(store.claim(now()).unwrap().unwrap().id, id);
        assert!(store.claim(now()).unwrap().is_none());
        assert_eq!(store.recover().unwrap(), 1);
        assert_eq!(store.claim(now()).unwrap().unwrap().attempts, 2);
        store.set_state(id, State::Queued, "offline", now() + 60).unwrap();
        assert!(store.claim(now()).unwrap().is_none());
        store.hurry().unwrap();
        assert!(store.claim(now()).unwrap().is_some());
    }

    #[test]
    fn search_covers_name_text_and_results_in_any_case() {
        let mut store = Store::in_memory().unwrap();
        let a = store.add(Path::new("ÜBUNG_1.mp3")).unwrap();
        let b = store.add(Path::new("other.mp3")).unwrap();
        store.finish(a, &transcript("Die Straße ist 100% frei."), false).unwrap();
        store.finish(b, &transcript("Something else"), false).unwrap();
        let ids = |query: &str| store.search(query, 10).unwrap().iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(""), [b, a]);
        assert_eq!(ids("übung"), [a]);
        assert_eq!(ids("STRASSE"), [] as [i64; 0]);
        assert_eq!(ids("straße FREI"), [a]);
        assert_eq!(ids("100%"), [a]);
        assert_eq!(ids("g_1"), [a]);
        assert_eq!(ids("%"), [a]);
        store
            .add_result(&NewResult { task: "summary", title: "Summary", text: "Ein ÄPFEL-Test", origin: "", sources: &[b] })
            .unwrap();
        assert_eq!(store.search("äpfel", 10).unwrap()[0].id, b);
    }

    #[test]
    fn deleting_keeps_results_about_other_recordings() {
        let mut store = Store::in_memory().unwrap();
        let a = store.add(Path::new("a.mp3")).unwrap();
        let b = store.add(Path::new("b.mp3")).unwrap();
        let mut add = |sources: &[i64]| {
            store.add_result(&NewResult { task: "summary", title: "S", text: "t", origin: "", sources }).unwrap()
        };
        let alone = add(&[a]);
        let both = add(&[b, a]);
        assert_eq!(store.result(both).unwrap().unwrap().sources, [b, a]);
        store.delete_recording(a).unwrap();
        assert!(store.result(alone).unwrap().is_none());
        assert_eq!(store.result(both).unwrap().unwrap().sources, [b]);
    }

    #[test]
    fn everything_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        let mut store = Store::open(&path).unwrap();
        let stamp = Stamp { size: 3, modified: 4 };
        let id = store.handle(Path::new("x.wav"), stamp, "abc", true).unwrap().unwrap();
        store.finish(id, &transcript("Hallo"), true).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.transcript(id).unwrap().unwrap().text, "Hallo");
        assert_eq!(store.wanting_summary().unwrap(), [id]);
        assert!(store.is_hash_handled("abc").unwrap());
        assert_eq!(store.handled().unwrap(), [(PathBuf::from("x.wav"), stamp)]);
    }
}
