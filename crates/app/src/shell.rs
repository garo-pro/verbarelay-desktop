//! Ways into the app from Windows: Explorer's context menu, Send to, start at sign-in, the
//! share sheet, and notifications. Everything is per user, and only changed on request.

use std::path::{Path, PathBuf};
use std::process::Command;

use verbarelay_desktop_core::server::EXTENSIONS;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
use windows::Win32::UI::Shell::{IShellLinkW, ShellExecuteW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW, SW_SHOWNORMAL};
use windows::core::{HSTRING, Interface, w};
use windows_registry::{CURRENT_USER, Key};

const VERB: &str = "VerbaRelayDesktop";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Windows' own Startup apps switch notes what it turned off.
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const ASSOCIATIONS: &str = r"Software\Classes\SystemFileAssociations";
const APP_ID: &str = "VerbaRelay.Desktop";
const PACKAGE: &str = "VerbaRelay.Desktop.Share";

type Outcome = Result<(), String>;

fn words(error: &windows::core::Error) -> String {
    error.message().trim().to_owned()
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|error| error.to_string())
}

/// Tells about a failure when there is no window yet.
pub fn fatal(text: &str) {
    // SAFETY: both strings outlive the call.
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("VerbaRelay Desktop"), MB_OK | MB_ICONERROR) };
}

fn missing(error: &windows::core::Error) -> bool {
    error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
}

/// Turns "it was not there" into success, for removals.
fn gone(result: windows::core::Result<()>) -> Outcome {
    match result {
        Err(error) if !missing(&error) => Err(words(&error)),
        _ => Ok(()),
    }
}

// Start at sign-in

fn startup_command() -> Result<String, String> {
    Ok(format!("\"{}\" {}", exe()?.display(), crate::BACKGROUND))
}

pub fn starts_at_sign_in() -> bool {
    let Ok(command) = startup_command() else { return false };
    let registered =
        CURRENT_USER.open(RUN).and_then(|key| key.get_string(VERB)).is_ok_and(|value| value.eq_ignore_ascii_case(&command));
    let switched_off = CURRENT_USER
        .open(APPROVED)
        .and_then(|key| key.get_value(VERB))
        .is_ok_and(|value| value.first().is_some_and(|byte| byte % 2 == 1));
    registered && !switched_off
}

pub fn set_start_at_sign_in(on: bool) -> Outcome {
    let run = CURRENT_USER.create(RUN).map_err(|error| words(&error))?;
    if on {
        run.set_string(VERB, startup_command()?).map_err(|error| words(&error))?;
        if let Ok(approved) = CURRENT_USER.options().read().write().open(APPROVED) {
            gone(approved.remove_value(VERB))?;
        }
        Ok(())
    } else {
        gone(run.remove_value(VERB))
    }
}

// Explorer

/// Whether Explorer offers this copy of the program.
pub fn in_explorer() -> bool {
    let Ok(exe) = exe() else { return false };
    is_registered(CURRENT_USER, ASSOCIATIONS, &exe) && send_to_path().is_some_and(|path| path.exists())
}

pub fn set_in_explorer(on: bool) -> Outcome {
    let link = send_to_path().ok_or("The Send to folder was not found.")?;
    if on {
        register(CURRENT_USER, ASSOCIATIONS, &exe()?)?;
        create_shortcut(&link, &exe()?).map_err(|error| words(&error))
    } else {
        unregister(CURRENT_USER, ASSOCIATIONS)?;
        match std::fs::remove_file(link) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    }
}

fn verb_key(base: &str, extension: &str) -> String {
    format!(r"{base}\.{extension}\shell\{VERB}")
}

fn verb_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

fn is_registered(root: &Key, base: &str, exe: &Path) -> bool {
    root.open(format!(r"{}\command", verb_key(base, EXTENSIONS[0])))
        .and_then(|key| key.get_string(""))
        .is_ok_and(|value| value.eq_ignore_ascii_case(&verb_command(exe)))
}

fn register(root: &Key, base: &str, exe: &Path) -> Outcome {
    let write = || -> windows::core::Result<()> {
        for extension in EXTENSIONS {
            let key = root.create(verb_key(base, extension))?;
            key.set_string("", "Transcribe with &VerbaRelay")?;
            key.set_string("Icon", exe.to_string_lossy())?;
            // Without this, Explorer hides the entry for more than 15 files.
            key.set_string("MultiSelectModel", "Player")?;
            key.create("command")?.set_string("", verb_command(exe))?;
        }
        Ok(())
    };
    write().map_err(|error| words(&error))
}

fn unregister(root: &Key, base: &str) -> Outcome {
    for extension in EXTENSIONS {
        gone(root.remove_tree(verb_key(base, extension)))?;
        // Registering made these where they were missing.
        for parent in [format!(r"{base}\.{extension}\shell"), format!(r"{base}\.{extension}")] {
            if is_empty(root, &parent) {
                gone(root.remove_tree(parent))?;
            }
        }
    }
    Ok(())
}

fn is_empty(root: &Key, path: &str) -> bool {
    root.open(path).is_ok_and(|key| {
        key.keys().is_ok_and(|mut keys| keys.next().is_none()) && key.values().is_ok_and(|mut values| values.next().is_none())
    })
}

fn send_to_path() -> Option<PathBuf> {
    let folder = PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\SendTo");
    folder.is_dir().then(|| folder.join("VerbaRelay.lnk"))
}

fn create_shortcut(link: &Path, exe: &Path) -> windows::core::Result<()> {
    // SAFETY: called on the window's thread, where wxWidgets has initialized COM; every
    // string outlives its call.
    unsafe {
        let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shortcut.SetPath(&HSTRING::from(exe))?;
        shortcut.SetDescription(w!("Transcribe with VerbaRelay"))?;
        shortcut.cast::<IPersistFile>()?.Save(&HSTRING::from(link), true)
    }
}

// Share sheet

/// The script that registers the share package, if this copy came with one.
fn share_script() -> Option<PathBuf> {
    let script = exe().ok()?.parent()?.join(r"share\share-target.ps1");
    script.is_file().then_some(script)
}

pub fn can_be_share_target() -> bool {
    share_script().is_some()
}

pub fn is_share_target() -> bool {
    let packages = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
    CURRENT_USER
        .open(packages)
        .and_then(|key| Ok(key.keys()?.any(|name| name.starts_with(&format!("{PACKAGE}_")))))
        .unwrap_or(false)
}

/// Registers or removes the share package. Takes a few seconds, so not for the window's thread.
pub fn set_share_target(on: bool) -> Outcome {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = share_script().ok_or("The share package is not next to the program.")?;
    let output = Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .arg(if on { "-Install" } else { "-Remove" })
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let text = if text.trim().is_empty() { String::from_utf8_lossy(&output.stdout) } else { text };
    Err(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

// Notifications

const APP_ID_KEY: &str = r"Software\Classes\AppUserModelId";

/// Windows only shows notifications of programs whose name it knows.
pub fn set_notifications(on: bool) -> Outcome {
    let key = format!(r"{APP_ID_KEY}\{APP_ID}");
    if on {
        CURRENT_USER
            .create(key)
            .and_then(|key| key.set_string("DisplayName", "VerbaRelay Desktop"))
            .map_err(|error| words(&error))
    } else {
        gone(CURRENT_USER.remove_tree(key))
    }
}

pub fn notify(title: &str, text: &str) -> windows::core::Result<()> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(toast_xml(title, text)))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
}

fn toast_xml(title: &str, text: &str) -> String {
    let escape = |text: &str| {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    };
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        escape(title),
        escape(text)
    )
}

/// Opens a file with the program Windows has for it.
pub fn open(path: &Path) -> Outcome {
    if !path.exists() {
        return Err("The file is no longer there.".into());
    }
    // SAFETY: both strings outlive the call.
    let result = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(path), None, None, SW_SHOWNORMAL) };
    // Anything up to 32 is an error code.
    if result.0 as usize > 32 { Ok(()) } else { Err("Windows has no program that opens this file.".into()) }
}

/// Opens Explorer with the file selected.
pub fn show_in_folder(path: &Path) -> Outcome {
    use std::os::windows::process::CommandExt;
    if !path.exists() {
        return Err("The file is no longer there.".into());
    }
    // Explorer has its own idea of quoting, so the argument is passed as it is.
    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(drop)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_entries_come_and_go() {
        // A key of its own, so the test never touches Explorer's real settings.
        let base = format!(r"Software\VerbaRelay Desktop test {}", std::process::id());
        let exe = Path::new(r"C:\Program Files\x\v.exe");
        register(CURRENT_USER, &base, exe).unwrap();
        assert!(is_registered(CURRENT_USER, &base, exe));
        assert!(!is_registered(CURRENT_USER, &base, Path::new(r"C:\other.exe")));
        unregister(CURRENT_USER, &base).unwrap();
        assert!(!is_registered(CURRENT_USER, &base, exe));
        unregister(CURRENT_USER, &base).unwrap();
        assert!(is_empty(CURRENT_USER, &base));
        CURRENT_USER.remove_tree(&base).unwrap();
    }

    #[test]
    fn notifications_escape_names() {
        let xml = XmlDocument::new().unwrap();
        xml.LoadXml(&HSTRING::from(toast_xml("a < b & c", "\u{1}x"))).unwrap();
    }
}
