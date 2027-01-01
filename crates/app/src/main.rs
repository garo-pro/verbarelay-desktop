//! VerbaRelay Desktop: transcribes recordings with a VerbaRelay server, from watched
//! folders, a file dialog, Explorer or the Windows share sheet, and works with the
//! transcripts using a local or hosted language model.

// No console window: a screen reader would list it as a second window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod computers;
mod dialogs;
mod settings;
mod share;
mod shell;
mod update;
mod window;

use std::path::{Path, PathBuf};

/// Starts in the notification area without showing the window; used at sign-in.
pub const BACKGROUND: &str = "--background";
/// Opens the settings, in this copy or the one already running.
pub const SETTINGS: &str = "--settings";

/// What a start asks for; a second start passes this on to the first one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub files: Vec<PathBuf>,
    pub background: bool,
    pub settings: bool,
}

impl Request {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut request = Self::default();
        for arg in args {
            match arg.as_str() {
                BACKGROUND => request.background = true,
                SETTINGS => request.settings = true,
                "" => {}
                _ => request.files.push(arg.into()),
            }
        }
        request
    }
}

/// A name for "the copy that uses this data folder", so a test copy with its own folder is
/// another app.
fn door_name(dir: &Path) -> String {
    // FNV-1a, because the name only allows a few characters.
    let hash = dir
        .to_string_lossy()
        .to_lowercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    format!("verbarelay-desktop-{hash:016x}")
}

fn main() {
    let dir = verbarelay_desktop_core::config::data_dir();
    // Relative paths mean something else in the copy that is already running.
    let mut args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            let path = Path::new(&arg);
            let path = if path.exists() { std::path::absolute(path).unwrap_or_else(|_| path.into()) } else { path.into() };
            path.to_string_lossy().into_owned()
        })
        .collect();
    // The share sheet starts the program without arguments and hands the files over apart.
    args.extend(share::receive(&dir).into_iter().map(|path| path.to_string_lossy().into_owned()));
    let door = match doorbell::ring(&door_name(&dir), &args) {
        Ok(doorbell::Ring::Delivered) => return,
        Ok(doorbell::Ring::First(door)) => Some(door),
        Err(_) => None,
    };
    let request = Request::parse(args);
    let result = wxdragon::main(move |app| window::open(app, dir, request, door));
    if let Err(error) = result {
        shell::fatal(&format!("VerbaRelay Desktop could not start: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_files_unless_known() {
        let request = Request::parse(["--settings", "C:\\a b.mp3", ""].map(String::from));
        assert_eq!(request, Request { files: vec!["C:\\a b.mp3".into()], background: false, settings: true });
    }

    #[test]
    fn each_data_folder_has_its_own_door() {
        assert_eq!(door_name(Path::new("C:\\A")), door_name(Path::new("c:\\a")));
        assert_ne!(door_name(Path::new("C:\\A")), door_name(Path::new("C:\\B")));
    }
}
