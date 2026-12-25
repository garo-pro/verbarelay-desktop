//! Looking for a newer version, and installing it with `ship-shape`.
//!
//! The app asks on a thread of its own and says little. Only when the user is there and agrees
//! does ship-shape take over: its dialogs show what is new and the download, it checks the
//! signature, and after [`Updates::wants_quit`] a helper replaces the program and starts it.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use ship_shape::ui::{self, CheckTrigger};
use ship_shape::{InstallKind, UpdateChannel, UpdateCheckOutcome, UpdateError, UpdaterConfig};
use verbarelay_desktop_core::update::{ASSET, PUBLIC_KEY, REPOSITORY};
use wxdragon::prelude::*;

const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// After a check that failed, often because there is no network yet.
const AGAIN: Duration = Duration::from_secs(60 * 60);

pub enum Outcome {
    /// The version's number, without the tag's "v".
    Available(String),
    Current,
    Failed(String),
}

fn config() -> UpdaterConfig {
    UpdaterConfig::new(REPOSITORY, ASSET, "VerbaRelay Desktop", PUBLIC_KEY, env!("CARGO_PKG_VERSION"))
        // There is no installer: the zip is unpacked over the program's folder.
        .with_install_kind(InstallKind::Portable)
}

fn outcome(result: Result<UpdateCheckOutcome, UpdateError>) -> Outcome {
    match result {
        Ok(UpdateCheckOutcome::UpdateAvailable(found)) => {
            Outcome::Available(found.latest_version.trim_start_matches(['v', 'V']).to_owned())
        }
        Ok(UpdateCheckOutcome::UpToDate(_)) => Outcome::Current,
        Err(UpdateError::Http(404)) => Outcome::Failed("No release has been published yet.".into()),
        Err(error) => Outcome::Failed(format!("Could not check for updates. {error}")),
    }
}

/// Tells when ship-shape is done without installing: it drops what it was to call then.
struct Ended(Arc<AtomicBool>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub struct Updates {
    sender: Sender<Outcome>,
    answers: Receiver<Outcome>,
    checking: Cell<bool>,
    /// The user waits for the running check.
    asked: Cell<bool>,
    next: Cell<Instant>,
    /// A newer version, and whether it has been offered.
    newer: RefCell<Option<(String, bool)>>,
    installing: Cell<bool>,
    ended: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
}

impl Updates {
    pub fn new() -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            sender,
            answers,
            checking: Cell::new(false),
            asked: Cell::new(false),
            next: Cell::new(Instant::now()),
            newer: RefCell::default(),
            installing: Cell::new(false),
            ended: Arc::default(),
            quit: Arc::default(),
        }
    }

    pub fn check(&self, asked: bool) {
        self.asked.set(self.asked.get() || asked);
        self.next.set(Instant::now() + EVERY);
        if self.checking.replace(true) {
            return;
        }
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = ship_shape::check_for_updates(&config(), UpdateChannel::Stable);
            // The program may be closing by now.
            drop(sender.send(outcome(result)));
        });
    }

    /// Whether it is time for the app to check by itself.
    pub fn is_due(&self) -> bool {
        !self.installing.get() && !self.checking.get() && self.next.get() <= Instant::now()
    }

    /// Checking by itself is switched off; look at the switch again later.
    pub fn skip(&self) {
        self.next.set(Instant::now() + Duration::from_secs(60));
        self.forget();
    }

    /// The result of a check, and whether the user asked for it.
    pub fn answer(&self) -> Option<(bool, Outcome)> {
        let outcome = self.answers.try_recv().ok()?;
        self.checking.set(false);
        if matches!(outcome, Outcome::Failed(_)) {
            self.next.set(Instant::now() + AGAIN);
        }
        Some((self.asked.take(), outcome))
    }

    /// Notes a newer version; true the first time this one is seen.
    pub fn found(&self, version: &str) -> bool {
        let mut newer = self.newer.borrow_mut();
        if newer.as_ref().is_some_and(|(known, _)| known == version) {
            return false;
        }
        *newer = Some((version.into(), false));
        true
    }

    /// The version to offer without being asked, once.
    pub fn to_offer(&self) -> Option<String> {
        if self.installing.get() {
            return None;
        }
        self.newer.borrow().as_ref().filter(|(_, offered)| !offered).map(|(version, _)| version.clone())
    }

    pub fn offered(&self, version: &str) {
        *self.newer.borrow_mut() = Some((version.into(), true));
    }

    pub fn forget(&self) {
        self.newer.take();
    }

    /// The entry in the menu of the notification area.
    pub fn menu_label(&self) -> String {
        match &*self.newer.borrow() {
            Some((version, _)) => format!("Install &update {version}..."),
            None => "Check for &updates...".into(),
        }
    }

    pub fn is_installing(&self) -> bool {
        self.installing.get()
    }

    /// Shows what is new and, if the user agrees, downloads and installs it.
    pub fn install(&self, frame: &Frame) {
        if let Some((_, offered)) = self.newer.borrow_mut().as_mut() {
            *offered = true;
        }
        self.installing.set(true);
        self.ended.store(false, Ordering::SeqCst);
        let ended = Ended(self.ended.clone());
        let quit = self.quit.clone();
        ui::run_update_check_with_exit_handler(
            Arc::new(config()),
            frame,
            UpdateChannel::Stable,
            CheckTrigger::Manual,
            move || {
                // Installing, so nothing may start again before the program is gone.
                std::mem::forget(ended);
                quit.store(true, Ordering::SeqCst);
            },
        );
    }

    /// True once, when [`Self::install`] ended without installing.
    pub fn has_ended(&self) -> bool {
        let ended = self.ended.swap(false, Ordering::SeqCst);
        if ended {
            self.installing.set(false);
        }
        ended
    }

    /// The update is downloaded and checked; the helper waits for the program to end.
    pub fn wants_quit(&self) -> bool {
        self.quit.swap(false, Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_version_is_offered_once_and_named_in_the_menu() {
        let updates = Updates::new();
        assert_eq!(updates.menu_label(), "Check for &updates...");
        assert!(updates.found("1.2.0"));
        assert_eq!(updates.to_offer().as_deref(), Some("1.2.0"));
        updates.offered("1.2.0");
        assert!(!updates.found("1.2.0"));
        assert_eq!((updates.to_offer(), updates.menu_label()), (None, "Install &update 1.2.0...".into()));
        assert!(updates.found("1.3.0"));
        assert_eq!(updates.to_offer().as_deref(), Some("1.3.0"));
    }

    #[test]
    fn an_update_that_is_given_up_is_noticed() {
        let updates = Updates::new();
        updates.installing.set(true);
        assert!(!updates.has_ended());
        drop(Ended(updates.ended.clone()));
        assert!(updates.has_ended() && !updates.is_installing() && !updates.has_ended());
    }

    #[test]
    fn a_missing_release_is_said_in_words() {
        let Outcome::Failed(text) = outcome(Err(UpdateError::Http(404))) else { panic!() };
        assert_eq!(text, "No release has been published yet.");
    }
}
