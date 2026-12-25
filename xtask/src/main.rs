//! `cargo xtask package` turns `dist\VerbaRelay Desktop`, made by `scripts\package.ps1`, into
//! the release files in `target\release-files`:
//!
//! - `verbarelay-desktop.zip`, which people download and the updater installs
//! - `verbarelay-desktop.zip.minisig`, its signature, when `MINISIGN_KEY` (and
//!   `MINISIGN_PASSWORD`) hold the release key
//! - `SHA256SUMS`
//!
//! A signature the app would refuse is an error, so no such release can be published.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sha2::{Digest, Sha256};
use shipfitter::package::Zip;
use shipfitter::sign::Minisign;
use verbarelay_desktop_core::update::{ASSET, PUBLIC_KEY};

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Everything below `folder`, with names relative to it, for the root of the zip: the updater
/// unpacks it over the program's folder.
fn files(folder: &Path, prefix: &str, found: &mut Vec<(PathBuf, String)>) -> Outcome<()> {
    let mut entries: Vec<_> = std::fs::read_dir(folder)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            files(&entry.path(), &format!("{name}/"), found)?;
        } else {
            found.push((entry.path(), name));
        }
    }
    Ok(())
}

fn verify(public_key: &str, file: &Path, signature: &Path) -> Outcome<()> {
    let key = minisign_verify::PublicKey::from_base64(public_key)?;
    let signature = minisign_verify::Signature::decode(&std::fs::read_to_string(signature)?)?;
    key.verify(&std::fs::read(file)?, &signature, false)?;
    Ok(())
}

fn checksums(files: &[&Path]) -> Outcome<String> {
    let mut lines = String::new();
    for file in files {
        let hash: String = Sha256::digest(std::fs::read(file)?).iter().map(|byte| format!("{byte:02x}")).collect();
        lines += &format!("{hash}  {}\n", file.file_name().ok_or("no file name")?.to_string_lossy());
    }
    Ok(lines)
}

fn package() -> Outcome<()> {
    // Cargo names this crate's folder. Started without it, as where the key is, the tool may
    // have been built on another machine, so the current folder counts.
    let root = match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(folder) => Path::new(&folder).parent().ok_or("no workspace folder")?.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let source = root.join("dist").join("VerbaRelay Desktop");
    for needed in ["verbarelay-desktop.exe", "LICENSE", "THIRD-PARTY-NOTICES.txt", "share/VerbaRelay.Share.msix"] {
        if !source.join(needed).is_file() {
            return Err(format!("{needed} is missing in {}; run scripts\\package.ps1 first", source.display()).into());
        }
    }
    let output = root.join("target").join("release-files");
    if output.exists() {
        std::fs::remove_dir_all(&output)?;
    }
    std::fs::create_dir_all(&output)?;

    let archive = output.join(format!("{ASSET}.zip"));
    let mut found = Vec::new();
    files(&source, "", &mut found)?;
    let mut zip = Zip::create(&archive)?;
    for (path, name) in &found {
        zip.file(path, name)?;
    }
    zip.finish()?;

    let mut listed = vec![archive.clone()];
    match Minisign::from_env()? {
        Some(key) => {
            let signature = key.sign(&archive)?;
            verify(PUBLIC_KEY, &archive, &signature)
                .map_err(|error| format!("the app would refuse this signature, is it the right key? {error}"))?;
            listed.push(signature);
        }
        None => println!("Not signed: MINISIGN_KEY is not set. The updater refuses unsigned files."),
    }
    let listed: Vec<&Path> = listed.iter().map(PathBuf::as_path).collect();
    std::fs::write(output.join("SHA256SUMS"), checksums(&listed)?)?;
    println!("The release files are in {}.", output.display());
    Ok(())
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("package") => match package() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Packaging failed: {error}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("Usage: cargo xtask package");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_key_is_a_minisign_key() {
        minisign_verify::PublicKey::from_base64(PUBLIC_KEY).unwrap();
    }

    #[test]
    fn a_signature_is_accepted_only_for_its_file_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.zip");
        std::fs::write(&file, b"release").unwrap();
        let pair = minisign::KeyPair::generate_encrypted_keypair(minisign::KeyAlgorithm::Ed25519, Some("pw".into())).unwrap();
        let secret = pair.sk.to_box(None).unwrap().into_string();
        let public = pair.pk.to_box().unwrap().into_string();
        let public = public.lines().nth(1).unwrap();
        let signature = Minisign::new(&secret, Some("pw")).unwrap().sign(&file).unwrap();
        verify(public, &file, &signature).unwrap();
        assert!(verify(PUBLIC_KEY, &file, &signature).is_err(), "another key");
        std::fs::write(&file, b"tampered").unwrap();
        assert!(verify(public, &file, &signature).is_err(), "another file");
    }

    #[test]
    fn the_zip_has_the_files_at_its_root_and_checksums_name_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("share")).unwrap();
        std::fs::write(dir.path().join("share").join("b"), b"").unwrap();
        std::fs::write(dir.path().join("a"), b"abc").unwrap();
        let mut found = Vec::new();
        files(dir.path(), "", &mut found).unwrap();
        assert_eq!(found.iter().map(|entry| entry.1.as_str()).collect::<Vec<_>>(), ["a", "share/b"]);
        assert_eq!(
            checksums(&[&dir.path().join("a")]).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  a\n"
        );
    }
}
