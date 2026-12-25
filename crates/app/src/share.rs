//! Receives files from the Windows share sheet.
//!
//! Windows only starts programs with a package identity as share targets. The package in
//! `packaging\share` provides one; without it, [`receive`] finds out quickly and does nothing.

use std::path::{Path, PathBuf};

use windows::ApplicationModel::Activation::{ActivationKind, IShareTargetActivatedEventArgs};
use windows::ApplicationModel::AppInstance;
use windows::ApplicationModel::DataTransfer::StandardDataFormats;
use windows::Storage::{IStorageFile, NameCollisionOption, StorageFolder};
use windows::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{HSTRING, Interface};

/// Whether this process runs with the share package's identity.
pub fn has_identity() -> bool {
    let mut length = 0;
    // SAFETY: asks for the length only.
    unsafe { GetCurrentPackageFullName(&raw mut length, None) != APPMODEL_ERROR_NO_PACKAGE }
}

/// The shared files, if the share sheet started this process. They are copied into the data
/// folder, because the sharing app may delete its own right after.
pub fn receive(dir: &Path) -> Vec<PathBuf> {
    if !has_identity() {
        return Vec::new();
    }
    let dir = dir.to_owned();
    // The window needs a single-threaded apartment on the main thread; waiting for WinRT
    // calls is only allowed outside of one.
    let received = std::thread::spawn(move || {
        // SAFETY: a new thread that nothing else has initialized.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        take(&dir)
    })
    .join();
    match received {
        Ok(Ok(paths)) => paths,
        Ok(Err(error)) => {
            crate::shell::fatal(&format!("The shared files could not be received: {}", error.message()));
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

fn take(dir: &Path) -> windows::core::Result<Vec<PathBuf>> {
    let Ok(activation) = AppInstance::GetActivatedEventArgs() else { return Ok(Vec::new()) };
    if activation.Kind()? != ActivationKind::ShareTarget {
        return Ok(Vec::new());
    }
    let operation = activation.cast::<IShareTargetActivatedEventArgs>()?.ShareOperation()?;
    operation.ReportStarted()?;
    let copy = || -> windows::core::Result<Vec<PathBuf>> {
        let data = operation.Data()?;
        if !data.Contains(&StandardDataFormats::StorageItems()?)? {
            return Ok(Vec::new());
        }
        let items = data.GetStorageItemsAsync()?.join()?;
        let target = verbarelay_desktop_core::engine::new_shared_folder(dir)?;
        let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(target.as_path()))?.join()?;
        let mut paths = Vec::new();
        for item in items {
            // Folders cannot be shared as recordings.
            let Ok(file) = item.cast::<IStorageFile>() else { continue };
            let name = item.Name()?;
            let copied = file.CopyOverload(&folder, &name, NameCollisionOption::GenerateUniqueName)?.join()?;
            paths.push(PathBuf::from(copied.Path()?.to_os_string()));
        }
        operation.ReportDataRetrieved()?;
        Ok(paths)
    };
    match copy() {
        Ok(paths) => {
            operation.ReportCompleted()?;
            Ok(paths)
        }
        Err(error) => {
            let _ = operation.ReportError(&HSTRING::from(error.message()));
            Err(error)
        }
    }
}
