//! Looking for a newer version, and installing it with `ship-shape`.
//!
//! The app asks on a thread of its own and says little. Only when the user is there and agrees
//! does ship-shape take over: its dialogs show what is new and the download, it checks the
//! signature, and after [`Updates::wants_quit`] a helper replaces the program and starts it.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ship_shape::ui::{self, CheckTrigger};
use ship_shape::{InstallKind, UpdateChannel, UpdateCheckOutcome, UpdateError, UpdaterConfig};
use verbarelay_desktop_core::update::{self, ASSET, Build, Channel, DEVELOPMENT_TAG, PUBLIC_KEY, REPOSITORY, Version};
use wxdragon::prelude::*;

const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// After a check that failed, often because there is no network yet.
const AGAIN: Duration = Duration::from_secs(60 * 60);

/// Where an offered version comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Release,
    /// A normal release with this build's own version number, made from a later commit.
    SameNumber,
    Development,
}

/// A newer version. It reads as its name, without the tag's "v".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    name: String,
    source: Source,
}

impl fmt::Display for Offer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Available(Offer),
    /// Nothing newer, and how to say so.
    Current(String),
    Failed(String),
}

/// What this build is.
pub fn build() -> &'static Build {
    static BUILD: LazyLock<Build> =
        LazyLock::new(|| Build::new(env!("CARGO_PKG_VERSION"), env!("BUILD_CHANNEL"), env!("BUILD_COMMIT")));
    &BUILD
}

/// The lines about the build in the About window.
pub fn about(build: &Build) -> String {
    let channel = match build.channel {
        Channel::Release => "normal releases",
        Channel::Development => "development builds",
        Channel::Local => "none, built locally",
    };
    let commit = if build.commit.is_empty() { "unknown" } else { update::short(&build.commit) };
    format!("Channel: {channel}\nCommit: {commit}")
}

/// What ship-shape needs to find and install a version from `source`.
fn config(build: &Build, source: Source) -> (UpdaterConfig, UpdateChannel) {
    let version = build.version.to_string();
    let (repository, current, channel) = match source {
        Source::Release => (REPOSITORY.to_owned(), version.clone(), UpdateChannel::Stable),
        // ship-shape only installs a higher number. A pre-release stays one, because then
        // pre-releases are looked at too.
        Source::SameNumber if build.version.pre.is_empty() => (REPOSITORY.to_owned(), "0.0.0".into(), UpdateChannel::Stable),
        Source::SameNumber => (REPOSITORY.to_owned(), "0.0.0-0".into(), UpdateChannel::Stable),
        // ship-shape looks for the tag "latest" and appends "/releases/tags/latest" to this.
        // Behind the question mark GitHub ignores that, so our own tag is read.
        Source::Development => (format!("{REPOSITORY}/releases/tags/{DEVELOPMENT_TAG}?"), version.clone(), UpdateChannel::Dev),
    };
    let config = UpdaterConfig::new(repository, ASSET, "VerbaRelay Desktop", PUBLIC_KEY, current)
        .with_commit(&build.commit)
        .with_user_agent(format!("{ASSET}/{version}"))
        // There is no installer: the zip is unpacked over the program's folder.
        .with_install_kind(InstallKind::Portable);
    (config, channel)
}

/// The normal release to offer, if any; the error is already in words.
fn newer_release(
    build: &Build,
    found: Result<UpdateCheckOutcome, UpdateError>,
    relation: impl FnOnce(&str) -> Result<update::Relation, String>,
) -> Result<Option<Offer>, String> {
    let offer = |tag: &str, source| Offer { name: tag.trim_start_matches(['v', 'V']).to_owned(), source };
    match found {
        Ok(UpdateCheckOutcome::UpdateAvailable(found)) => Ok(Some(offer(&found.latest_version, Source::Release))),
        Ok(UpdateCheckOutcome::UpToDate(tag)) => {
            let Ok(version) = Version::parse(tag.trim_start_matches(['v', 'V'])) else { return Ok(None) };
            let newer = update::is_release_newer(build, &version, || relation(&tag))?;
            Ok(newer.then(|| offer(&tag, Source::SameNumber)))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Looks for something newer than `build`; with `development`, development builds count too.
/// A normal release goes first, so that nobody misses one.
fn look(build: &Build, development: bool) -> Outcome {
    let failed = |error: String| Outcome::Failed(format!("Could not check for updates. {error}"));
    let (config, channel) = config(build, Source::Release);
    match ship_shape::check_for_updates(&config, channel) {
        Err(UpdateError::Http(404)) if development => {}
        Err(UpdateError::Http(404)) => return Outcome::Failed("No release has been published yet.".into()),
        found => match newer_release(build, found, |tag| update::relation(&build.commit, tag)) {
            Ok(Some(offer)) => return Outcome::Available(offer),
            Ok(None) => {}
            Err(error) => return failed(error),
        },
    }
    if !development {
        return Outcome::Current(current(build, false));
    }
    let published = match update::development() {
        Ok(Some(published)) => published,
        Ok(None) => {
            return Outcome::Failed("There is no development build at the moment. Try again in a few minutes.".into());
        }
        Err(error) => return failed(error),
    };
    match update::is_development_newer(build, &published, || update::relation(&build.commit, &published.commit)) {
        Ok(true) => Outcome::Available(Offer { name: published.name(), source: Source::Development }),
        Ok(false) => Outcome::Current(current(build, true)),
        Err(error) => failed(error),
    }
}

/// That there is nothing newer, in words.
fn current(build: &Build, development: bool) -> String {
    let name = build.name();
    if build.channel == Channel::Development && !development {
        format!("You have VerbaRelay Desktop {name}. No newer normal release has been published yet.")
    } else {
        format!("VerbaRelay Desktop {name} is the newest version.")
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
    /// Whether development builds count too.
    development: Cell<bool>,
    /// Results, each with that setting as it was when the check began.
    sender: Sender<(bool, Outcome)>,
    answers: Receiver<(bool, Outcome)>,
    checking: Cell<bool>,
    /// The user waits for the running check.
    asked: Cell<bool>,
    next: Cell<Instant>,
    /// A newer version, and whether it has been offered.
    newer: RefCell<Option<(Offer, bool)>>,
    installing: Cell<bool>,
    ended: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
}

impl Updates {
    pub fn new(development: bool) -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            development: Cell::new(development),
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
        let development = self.development.get();
        std::thread::spawn(move || {
            let outcome = look(build(), development);
            // The program may be closing by now.
            drop(sender.send((development, outcome)));
        });
    }

    /// Takes over the setting for development builds. What was found before no longer counts.
    pub fn follow(&self, development: bool) {
        if self.development.replace(development) != development {
            self.forget();
            self.next.set(Instant::now());
        }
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
        let (development, outcome) = self.answers.try_recv().ok()?;
        self.checking.set(false);
        if development != self.development.get() {
            // The setting has changed meanwhile.
            self.check(false);
            return None;
        }
        if matches!(outcome, Outcome::Failed(_)) {
            self.next.set(Instant::now() + AGAIN);
        }
        Some((self.asked.take(), outcome))
    }

    /// Notes a newer version; true the first time this one is seen.
    pub fn found(&self, offer: &Offer) -> bool {
        let mut newer = self.newer.borrow_mut();
        if newer.as_ref().is_some_and(|(known, _)| known == offer) {
            return false;
        }
        *newer = Some((offer.clone(), false));
        true
    }

    /// The version to offer without being asked, once.
    pub fn to_offer(&self) -> Option<Offer> {
        if self.installing.get() {
            return None;
        }
        self.newer.borrow().as_ref().filter(|(_, offered)| !offered).map(|(offer, _)| offer.clone())
    }

    pub fn offered(&self, offer: &Offer) {
        *self.newer.borrow_mut() = Some((offer.clone(), true));
    }

    pub fn forget(&self) {
        self.newer.take();
    }

    /// The entry in the menu of the notification area.
    pub fn menu_label(&self) -> String {
        match &*self.newer.borrow() {
            Some((offer, _)) => format!("Install &update {offer}..."),
            None => "Check for &updates...".into(),
        }
    }

    pub fn is_installing(&self) -> bool {
        self.installing.get()
    }

    /// Shows what is new and, if the user agrees, downloads and installs it.
    pub fn install(&self, frame: &Frame, offer: &Offer) {
        if let Some((_, offered)) = self.newer.borrow_mut().as_mut() {
            *offered = true;
        }
        self.installing.set(true);
        self.ended.store(false, Ordering::SeqCst);
        let ended = Ended(self.ended.clone());
        let quit = self.quit.clone();
        let (config, channel) = config(build(), offer.source);
        ui::run_update_check_with_exit_handler(Arc::new(config), frame, channel, CheckTrigger::Manual, move || {
            // Installing, so nothing may start again before the program is gone.
            std::mem::forget(ended);
            quit.store(true, Ordering::SeqCst);
        });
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
    use verbarelay_desktop_core::update::Relation;

    use super::*;

    fn offer(name: &str) -> Offer {
        Offer { name: name.into(), source: Source::Release }
    }

    #[test]
    fn a_newer_version_is_offered_once_and_named_in_the_menu() {
        let updates = Updates::new(false);
        assert_eq!(updates.menu_label(), "Check for &updates...");
        assert!(updates.found(&offer("1.2.0")));
        assert_eq!(updates.to_offer(), Some(offer("1.2.0")));
        updates.offered(&offer("1.2.0"));
        assert!(!updates.found(&offer("1.2.0")));
        assert_eq!((updates.to_offer(), updates.menu_label()), (None, "Install &update 1.2.0...".into()));
        assert!(updates.found(&offer("1.3.0")));
        assert_eq!(updates.to_offer(), Some(offer("1.3.0")));
    }

    #[test]
    fn another_channel_drops_what_was_found_and_looks_again() {
        let updates = Updates::new(true);
        updates.next.set(Instant::now() + EVERY);
        updates.found(&offer("1.2.0 development build aaaaaaa"));
        updates.follow(true);
        assert!(updates.to_offer().is_some() && !updates.is_due());
        updates.follow(false);
        assert!(updates.to_offer().is_none() && updates.is_due());
    }

    #[test]
    fn an_update_that_is_given_up_is_noticed() {
        let updates = Updates::new(false);
        updates.installing.set(true);
        assert!(!updates.has_ended());
        drop(Ended(updates.ended.clone()));
        assert!(updates.has_ended() && !updates.is_installing() && !updates.has_ended());
    }

    #[test]
    fn a_release_with_the_builds_own_number_is_offered_when_it_is_later() {
        let build = Build::new("0.1.0", "dev", "aaaaaaa");
        let found = |relation| {
            newer_release(&build, Ok(UpdateCheckOutcome::UpToDate("v0.1.0".into())), |tag| {
                assert_eq!(tag, "v0.1.0");
                Ok(relation)
            })
        };
        assert_eq!(found(Relation::Newer), Ok(Some(Offer { name: "0.1.0".into(), source: Source::SameNumber })));
        assert_eq!(found(Relation::Older), Ok(None));
        // A release says the same without asking.
        let release = Build::new("0.1.0", "release", "aaaaaaa");
        assert_eq!(newer_release(&release, Ok(UpdateCheckOutcome::UpToDate("v0.1.0".into())), |_| panic!()), Ok(None));
    }

    #[test]
    fn every_source_is_checked_with_the_same_key() {
        let build = Build::new("0.1.0", "dev", "aaaaaaa");
        for source in [Source::Release, Source::SameNumber, Source::Development] {
            let (config, channel) = config(&build, source);
            assert_eq!(config.minisign_public_key, PUBLIC_KEY);
            assert_eq!((config.app_name.as_str(), config.install_kind), (ASSET, InstallKind::Portable));
            assert_eq!(channel == UpdateChannel::Dev, source == Source::Development);
        }
        assert_eq!(config(&build, Source::Release).0.current_version, "0.1.0");
        assert_eq!(config(&Build::new("0.1.0-beta.1", "dev", ""), Source::SameNumber).0.current_version, "0.0.0-0");
    }

    #[test]
    fn a_development_build_is_told_from_a_release() {
        let build = Build::new("0.1.0", "dev", "aaaaaaaaaaaa");
        assert_eq!(about(&build), "Channel: development builds\nCommit: aaaaaaa");
        assert!(current(&build, false).contains("No newer normal release"));
        assert!(current(&build, true).contains("0.1.0 development build aaaaaaa is the newest"));
        assert_eq!(about(&Build::new("0.1.0", "", "")), "Channel: none, built locally\nCommit: unknown");
    }
}
