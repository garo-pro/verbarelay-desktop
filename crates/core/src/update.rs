//! What the updater and the release build have to agree on, and which build counts as newer.
//!
//! The work is done by the `ship-shape` crate: it asks GitHub Releases for a newer version,
//! downloads it, checks its minisign signature against [`PUBLIC_KEY`], replaces the program
//! and starts it again. `cargo xtask package` makes the files it looks for.
//!
//! Normal releases are compared by version. Development builds share the version of the
//! source they are made from, so there the order of the commits on GitHub decides.

use std::cmp::Ordering;

pub use semver::Version;
use serde_json::Value;

use crate::http;

/// The repository whose releases are offered.
pub const REPOSITORY: &str = "garo-pro/verbarelay-desktop";
/// The release files are `<ASSET>.zip` and `<ASSET>.zip.minisig`.
pub const ASSET: &str = "verbarelay-desktop";
/// Release files must be signed with the secret key that belongs to this one.
pub const PUBLIC_KEY: &str = "RWSG5Lf+K82IaYIp3sYDjI0B9TsfVGsW8Iwz188vbWR1qAgwShz6eaGm";
/// The tag of the pre-release that every push to `main` replaces.
pub const DEVELOPMENT_TAG: &str = "dev";

/// How a build came about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Release,
    Development,
    /// Built by hand, not by the workflows on GitHub.
    Local,
}

/// What a build knows about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub version: Version,
    pub channel: Channel,
    /// The full hash; empty when it is not known.
    pub commit: String,
}

/// The start of a commit's hash, as people read it.
pub fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

impl Build {
    /// `channel` and `commit` are what the build script passes on.
    pub fn new(version: &str, channel: &str, commit: &str) -> Self {
        Self {
            version: Version::parse(version).unwrap_or(Version::new(0, 0, 0)),
            channel: match channel {
                "release" => Channel::Release,
                "dev" => Channel::Development,
                _ => Channel::Local,
            },
            commit: commit.into(),
        }
    }

    /// The version, with the commit where the number alone does not tell builds apart.
    pub fn name(&self) -> String {
        match self.channel {
            Channel::Development => development_name(&self.version, &self.commit),
            Channel::Release | Channel::Local => self.version.to_string(),
        }
    }
}

fn development_name(version: &Version, commit: &str) -> String {
    format!("{version} development build {}", short(commit))
}

/// Where one commit stands as seen from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Same,
    Newer,
    Older,
    /// Each has commits that the other lacks.
    Apart,
    /// GitHub does not know one of them.
    Unknown,
}

/// The published development build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Development {
    pub version: Version,
    pub commit: String,
}

impl Development {
    pub fn name(&self) -> String {
        development_name(&self.version, &self.commit)
    }

    /// Reads the first line of the release notes, which the workflow writes as
    /// "Version 1.2.3, commit <full hash>".
    fn from_notes(notes: &str) -> Option<Self> {
        let (version, commit) = notes.lines().next()?.trim().strip_prefix("Version ")?.split_once(", commit ")?;
        (commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(Self { version: Version::parse(version).ok()?, commit: commit.into() })
    }
}

/// Whether to offer a normal release to `build`. `relation` tells where the release's commit
/// stands; it is only asked when the versions are equal, which says nothing about a build
/// made between two releases.
pub fn is_release_newer(
    build: &Build,
    release: &Version,
    relation: impl FnOnce() -> Result<Relation, String>,
) -> Result<bool, String> {
    Ok(match release.cmp_precedence(&build.version) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => build.channel != Channel::Release && relation()? == Relation::Newer,
    })
}

/// Whether to offer the development build to `build`: never the same commit, an older one or
/// a lower version.
pub fn is_development_newer(
    build: &Build,
    development: &Development,
    relation: impl FnOnce() -> Result<Relation, String>,
) -> Result<bool, String> {
    if development.commit == build.commit || development.version.cmp_precedence(&build.version).is_lt() {
        return Ok(false);
    }
    Ok(!matches!(relation()?, Relation::Same | Relation::Older))
}

/// Asks GitHub's API; `None` when there is no such thing.
fn ask(path: &str) -> Result<Option<Value>, String> {
    let (status, text) = http::get(&format!("https://api.github.com/repos/{REPOSITORY}/{path}"), None)?;
    match status {
        200 => serde_json::from_str(&text).map(Some).map_err(|error| format!("GitHub's answer was not understood: {error}")),
        404 => Ok(None),
        _ => Err(format!("GitHub answered with HTTP status {status}.")),
    }
}

/// The published development build; `None` when there is none, as for a moment while a new
/// one takes its place.
pub fn development() -> Result<Option<Development>, String> {
    let Some(release) = ask(&format!("releases/tags/{DEVELOPMENT_TAG}"))? else { return Ok(None) };
    let notes = release["body"].as_str().unwrap_or_default();
    Development::from_notes(notes).map(Some).ok_or_else(|| "The development build does not say what it is.".into())
}

/// Where `other`, a commit or tag, stands as seen from `commit`.
pub fn relation(commit: &str, other: &str) -> Result<Relation, String> {
    if commit.is_empty() {
        return Ok(Relation::Unknown);
    }
    let answer = ask(&format!("compare/{commit}...{other}"))?;
    Ok(answer.map_or(Relation::Unknown, |answer| relation_from(answer["status"].as_str().unwrap_or_default())))
}

fn relation_from(status: &str) -> Relation {
    match status {
        "identical" => Relation::Same,
        "ahead" => Relation::Newer,
        "behind" => Relation::Older,
        "diverged" => Relation::Apart,
        _ => Relation::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn release(build: &Build, version: &str, relation: Relation) -> bool {
        is_release_newer(build, &Version::parse(version).unwrap(), || Ok(relation)).unwrap()
    }

    fn development(build: &Build, version: &str, commit: &str, relation: Relation) -> bool {
        let published = Development { version: Version::parse(version).unwrap(), commit: commit.into() };
        is_development_newer(build, &published, || Ok(relation)).unwrap()
    }

    #[test]
    fn a_release_is_offered_a_higher_version_only() {
        let build = Build::new("1.2.0", "release", A);
        assert!(release(&build, "1.3.0", Relation::Unknown));
        assert!(!release(&build, "1.1.0", Relation::Newer));
        // Equal versions are the same release, and nothing is asked.
        assert_eq!(is_release_newer(&build, &Version::new(1, 2, 0), || panic!()), Ok(false));
    }

    #[test]
    fn a_development_build_waits_for_a_newer_release() {
        let build = Build::new("1.2.0", "dev", A);
        assert!(release(&build, "1.3.0", Relation::Unknown));
        assert!(release(&build, "1.2.0", Relation::Newer), "made before that version was released");
        for relation in [Relation::Same, Relation::Older, Relation::Apart, Relation::Unknown] {
            assert!(!release(&build, "1.2.0", relation), "{relation:?}");
        }
        assert!(!release(&build, "1.1.0", Relation::Newer), "never a lower version");
    }

    #[test]
    fn the_same_commit_is_never_offered_again() {
        for channel in ["release", "dev", ""] {
            let build = Build::new("1.2.0", channel, A);
            let published = Development { version: Version::new(1, 2, 0), commit: A.into() };
            assert_eq!(is_development_newer(&build, &published, || panic!()), Ok(false));
        }
    }

    #[test]
    fn a_development_build_is_offered_only_forwards() {
        let build = Build::new("1.2.0", "dev", A);
        assert!(development(&build, "1.2.0", B, Relation::Newer));
        assert!(development(&build, "1.3.0", B, Relation::Newer));
        assert!(!development(&build, "1.2.0", B, Relation::Older));
        assert!(!development(&build, "1.1.0", B, Relation::Newer), "never a lower version");
        // After the history was rewritten, or for a build of a commit that was not pushed.
        assert!(development(&build, "1.2.0", B, Relation::Apart));
        assert!(development(&Build::new("1.2.0", "", ""), "1.2.0", B, Relation::Unknown));
        // A release gets the next development build, not the one it was made after.
        let released = Build::new("1.2.0", "release", A);
        assert!(development(&released, "1.2.0", B, Relation::Newer));
        assert!(!development(&released, "1.2.0", B, Relation::Older));
    }

    #[test]
    fn a_failed_question_offers_nothing() {
        let build = Build::new("1.2.0", "dev", A);
        let published = Development { version: Version::new(1, 2, 0), commit: B.into() };
        assert!(is_release_newer(&build, &Version::new(1, 2, 0), || Err("offline".into())).is_err());
        assert!(is_development_newer(&build, &published, || Err("offline".into())).is_err());
    }

    #[test]
    fn the_notes_say_which_build_was_published() {
        let notes = format!("Version 1.2.0, commit {A}\r\n\r\n- aaaaaaa Change");
        let published = Development::from_notes(&notes).unwrap();
        assert_eq!(published, Development { version: Version::new(1, 2, 0), commit: A.into() });
        assert_eq!(published.name(), "1.2.0 development build aaaaaaa");
        for damaged in ["", "- aaaaaaa Change", "Version 1.2.0, commit aaaaaaa", "Version x, commit "] {
            assert_eq!(Development::from_notes(damaged), None, "{damaged}");
        }
    }

    #[test]
    fn builds_are_named_by_what_tells_them_apart() {
        assert_eq!(Build::new("1.2.0", "release", A).name(), "1.2.0");
        assert_eq!(Build::new("1.2.0", "dev", A).name(), "1.2.0 development build aaaaaaa");
        assert_eq!(Build::new("1.2.0", "", "").channel, Channel::Local);
    }

    #[test]
    fn githubs_words_are_read_from_the_builds_side() {
        assert_eq!(relation_from("ahead"), Relation::Newer);
        assert_eq!(relation_from("behind"), Relation::Older);
        assert_eq!(relation_from("identical"), Relation::Same);
        assert_eq!(relation_from("diverged"), Relation::Apart);
        assert_eq!(relation_from(""), Relation::Unknown);
    }
}
