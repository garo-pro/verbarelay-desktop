//! Embeds the Windows manifest and what the build is: its channel, which the workflows set, and
//! its commit.

fn git(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git").args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.manifest");
    assert_eq!(std::env::var("CARGO_CFG_TARGET_ENV").as_deref(), Ok("msvc"), "VerbaRelay Desktop is built with MSVC");
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("app.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");

    for (name, fallback) in [("CHANNEL", None), ("COMMIT", git(&["rev-parse", "HEAD"]))] {
        println!("cargo:rerun-if-env-changed=VERBARELAY_DESKTOP_{name}");
        let given = std::env::var(format!("VERBARELAY_DESKTOP_{name}")).ok().filter(|value| !value.is_empty());
        println!("cargo:rustc-env=BUILD_{name}={}", given.or(fallback).unwrap_or_default());
    }
    // Git writes a line there with every commit and checkout.
    if let Some(log) = git(&["rev-parse", "--path-format=absolute", "--git-path", "logs/HEAD"])
        && std::path::Path::new(&log).exists()
    {
        println!("cargo:rerun-if-changed={log}");
    }
}
