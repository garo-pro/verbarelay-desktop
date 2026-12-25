//! What the updater and the release build have to agree on.
//!
//! The work is done by the `ship-shape` crate: it asks GitHub Releases for a newer version,
//! downloads it, checks its minisign signature against [`PUBLIC_KEY`], replaces the program
//! and starts it again. `cargo xtask package` makes the files it looks for.

/// The repository whose releases are offered.
pub const REPOSITORY: &str = "garo-pro/verbarelay-desktop";
/// The release files are `<ASSET>.zip` and `<ASSET>.zip.minisig`.
pub const ASSET: &str = "verbarelay-desktop";
/// Release files must be signed with the secret key that belongs to this one.
pub const PUBLIC_KEY: &str = "RWSG5Lf+K82IaYIp3sYDjI0B9TsfVGsW8Iwz188vbWR1qAgwShz6eaGm";
