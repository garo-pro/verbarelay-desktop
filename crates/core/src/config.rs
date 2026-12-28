//! Settings, kept as JSON next to the history.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The VerbaRelay server's root address; empty until it is set up.
    pub server_url: String,
    /// Accept an unencrypted server address that is not on this computer.
    pub allow_http: bool,
    /// Language code; empty lets the server detect it.
    pub language: String,
    /// Let Whisper translate into English instead of transcribing.
    pub translate: bool,
    /// Id of the computer that should transcribe; empty lets the server choose.
    pub peer: String,
    pub peer_name: String,
    /// Use another computer when that one is not available.
    pub peer_fallback: bool,
    /// Recordings sent at the same time.
    pub parallel: usize,
    pub folders: Vec<WatchFolder>,
    /// How long a file must stay unchanged before it counts as complete.
    pub settle_seconds: u64,
    pub close_to_tray: bool,
    pub notify: bool,
    /// Ask before a recording or an AI text is deleted from the history.
    pub confirm_delete: bool,
    /// Look for a newer version at the start and then once a day.
    pub check_updates: bool,
    /// Also offer the builds made from every change, not only normal releases.
    pub development_builds: bool,
    pub ai: AiConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            allow_http: false,
            language: String::new(),
            translate: false,
            peer: String::new(),
            peer_name: String::new(),
            peer_fallback: true,
            parallel: 2,
            folders: Vec::new(),
            settle_seconds: 4,
            close_to_tray: true,
            notify: false,
            confirm_delete: true,
            check_updates: true,
            development_builds: false,
            ai: AiConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchFolder {
    pub path: PathBuf,
    pub subfolders: bool,
    /// Also transcribe what was in the folder when it was added.
    pub include_existing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    None,
    Ollama,
    OpenRouter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub provider: ProviderKind,
    /// Summarise every new transcript once a provider is set up.
    pub auto_summary: bool,
    /// The language for summaries and answers, as a name; empty keeps the transcript's.
    pub output_language: String,
    pub ollama_url: String,
    pub ollama_model: String,
    /// Context window asked of Ollama, in tokens. Its own default is small, and it silently
    /// drops the start of what does not fit.
    pub ollama_context: u32,
    pub openrouter_url: String,
    pub openrouter_model: String,
    /// The chosen model's context window, in tokens.
    pub openrouter_context: u32,
    /// Slug of the only provider allowed to serve the model; empty lets OpenRouter choose.
    pub openrouter_upstream: String,
    /// Only use endpoints with a zero data retention policy.
    pub openrouter_zdr: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::None,
            auto_summary: true,
            output_language: String::new(),
            ollama_url: "http://localhost:11434".into(),
            ollama_model: String::new(),
            ollama_context: 16_384,
            openrouter_url: "https://openrouter.ai/api/v1".into(),
            openrouter_model: String::new(),
            openrouter_context: 32_768,
            openrouter_upstream: String::new(),
            openrouter_zdr: false,
        }
    }
}

impl AiConfig {
    /// Whether a provider and a model are chosen.
    pub fn is_ready(&self) -> bool {
        match self.provider {
            ProviderKind::None => false,
            ProviderKind::Ollama => !self.ollama_model.is_empty(),
            ProviderKind::OpenRouter => !self.openrouter_model.is_empty(),
        }
    }
}

/// Where settings and history are kept. `VERBARELAY_DESKTOP_DATA` overrides it for tests.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VERBARELAY_DESKTOP_DATA").filter(|dir| !dir.is_empty()) {
        return dir.into();
    }
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("VerbaRelay Desktop")
}

impl Config {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("settings.json")
    }

    /// Reads the settings. A file that cannot be read is kept under another name, and the
    /// second value says so.
    pub fn load(dir: &Path) -> (Self, Option<String>) {
        let path = Self::path(dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(error) => return (Self::default(), Some(format!("The settings could not be read: {error}"))),
        };
        match serde_json::from_str::<Self>(text.trim_start_matches('\u{feff}')) {
            Ok(config) => (config, None),
            Err(error) => {
                let kept = dir.join("settings.damaged.json");
                let _ = std::fs::copy(&path, &kept);
                let message = format!(
                    "The settings file is damaged ({error}), so the default settings are used. The old file was kept as {}.",
                    kept.display()
                );
                (Self::default(), Some(message))
            }
        }
    }

    /// Writes the settings to a new file first, so a crash never leaves half a file.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            let path = Self::path(dir);
            let temporary = path.with_extension("json.new");
            std::fs::write(&temporary, serde_json::to_vec_pretty(self)?)?;
            std::fs::rename(&temporary, &path)
        };
        write().map_err(|error| format!("The settings could not be saved: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_saving_and_old_files_get_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(dir.path()), (Config::default(), None));
        let config =
            Config { server_url: "https://a".into(), confirm_delete: false, development_builds: true, ..Config::default() };
        config.save(dir.path()).unwrap();
        assert_eq!(Config::load(dir.path()).0, config);
        std::fs::write(Config::path(dir.path()), r#"{"ai":{"provider":"ollama"}}"#).unwrap();
        let old = Config::load(dir.path()).0;
        assert!(old.ai.auto_summary && old.close_to_tray && old.check_updates && !old.development_builds);
        assert!(old.confirm_delete);
        assert_eq!(old.ai.provider, ProviderKind::Ollama);
    }

    #[test]
    fn a_damaged_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(Config::path(dir.path()), "{oops").unwrap();
        let (config, warning) = Config::load(dir.path());
        assert_eq!(config, Config::default());
        assert!(warning.is_some());
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.damaged.json")).unwrap(), "{oops");
    }
}
