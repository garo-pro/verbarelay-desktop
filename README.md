# VerbaRelay Desktop

A Windows app for [VerbaRelay](https://github.com/garo-pro/VerbaRelay): it sends recordings to your VerbaRelay server
and keeps the transcripts, with summaries and other AI help if you want them. It is made of
standard Windows controls and works with the keyboard and a screen reader.

## What it does

- **Watches folders.** New recordings are transcribed once they are completely written, and
  only once, also after a restart.
- **Takes files** from File, Transcribe files; from the command line; and, when switched on
  in the settings, from Explorer's context menu, Send to and the Windows share window.
- **Keeps a history** you can search, copy and export as text, Markdown, SRT, WebVTT or JSON.
  The app asks before it deletes anything from it; a check box in the settings turns that off.
- **Shows the server and its computers.** File, Server and computers (Ctrl+I) lists every
  computer that is online, fastest first, with its score, graphics card or processor, the models
  it has loaded and whether it is busy, and the server's version and model rules. It refreshes
  itself while it is open, can announce computers that come, go or get their first score, and
  sends your recordings to the computer you pick. That is all the server tells with an API token:
  removing computers, tokens and the statistics are commands on the server.
- **AI, if you set it up**, with Ollama on your own computer or with OpenRouter: summaries of
  one recording or several together, questions, cleaned up versions and translations. The
  original transcript always stays. New transcripts are summarized by themselves; a check
  box in the settings turns that off.

Press F1 in the app for all keys.

## Download and install

Download `verbarelay-desktop.zip` from the [latest release](https://github.com/garo-pro/verbarelay-desktop/releases/latest)
and unpack it into a folder of its own that you can write to, for example under
`%LOCALAPPDATA%\Programs`. There is no installer. The program is not signed with a Windows code
signing certificate, so Windows may ask before running it the first time.

## Updates

The app looks for a newer release at the start and then once a day; the check box "Check for
updates automatically" on the settings page General turns that off. Help, Check for updates does it
at once. A found update is shown with what is new, and nothing is downloaded or installed until you
agree. If a transcription or an AI task is running, the app asks before it goes on; an update it
offers by itself waits until nothing is running. The download is only installed if its signature
matches the key built into the program. The app then quits, unpacks the files over its folder and
starts again.

A check asks GitHub's API for this repository's releases and sends nothing about you beyond what
any web request does.

### Development builds

Every change to the source that passes the checks is also published as a build, under [Development build](https://github.com/garo-pro/verbarelay-desktop/releases/tag/dev). These builds are for trying out changes early, and may have faults that a release does not.

To get them, open the settings, page General, and check "Install development builds"; it is off at first. The app then offers the newest development build as well as normal releases, in the same way and with the same signature check. It never offers the build you already have, an older one or a lower version.

Clearing the check box does not go back to the last release. You keep the build you have until a newer normal release is published. If you want the last release at once, download it and unpack it over the program's folder while the app is closed.

Help, About names the version, the channel (normal releases, development builds, or built locally) and the commit the program was built from.

## First start

Run `verbarelay-desktop.exe`. The settings open by themselves: enter your server's address and
an API token, and choose Test connection. Add folders and an AI on the other pages if you like.
Closing the window keeps the app running in the notification area; File, Exit ends it.

## Privacy

Recordings go to your VerbaRelay server only. Transcripts go to an AI only when one is set up:
with Ollama to the address you enter, with OpenRouter to OpenRouter and the provider that runs
the model. With zero data retention switched on, every request demands it; if no provider can
serve the model that way, you get an error and nothing is sent without it.

The API token and the OpenRouter key are in the Windows Credential Manager. Everything else is
in `%LOCALAPPDATA%\VerbaRelay Desktop`; the environment variable `VERBARELAY_DESKTOP_DATA` names
another folder, whose copy of the app runs separately.

## The share window

Windows only lists programs with a signed package there. `scripts\package.ps1` makes a small one,
signed with a certificate it creates for that purpose and whose private key it throws away.
"Offer VerbaRelay in the Windows share window" in the settings, page General, makes this computer
trust that certificate, which needs an administrator's yes, and registers the package for your
account; clearing the check box undoes both. Do that before moving or deleting the program's folder.

## Command line

    verbarelay-desktop.exe [files...] [--settings] [--background]

A second start hands its files to the copy that is already running.

## Building

Needs Rust 1.91 or later, the Visual Studio C++ build tools with CMake, and for the share window the
Windows SDK. wxWidgets' bindings need libclang, which `scripts\setup.ps1` downloads from PyPI into
`tools\libclang` (checked against PyPI's hash); it is not part of the repository.

    powershell -ExecutionPolicy Bypass -File scripts\setup.ps1
    powershell -ExecutionPolicy Bypass -File scripts\package.ps1

The result is in `dist\VerbaRelay Desktop`. The first build takes several minutes, because it
includes wxWidgets. The licence notices in it need cargo-about (`cargo install cargo-about --locked`).
`cargo test --release --workspace` runs the tests; they use servers on this computer only, and one of
them writes and removes a test entry in the Credential Manager.

`crates\core` has everything that works without a window, `crates\app` the window, and `xtask` makes
the release files. A new AI task is one more entry in `TASKS` in `crates\core\src\ai\mod.rs`.

## Releasing

1. Set `version` in `Cargo.toml`, run a build so that `Cargo.lock` follows, commit and push.
2. Optionally try it first: Actions, Release, Run workflow (or `gh workflow run release.yml`). This
   builds and signs the files and keeps them as an artifact, without publishing.
3. Tag and push: `git tag v1.2.3` and `git push origin v1.2.3`.

The workflow publishes a GitHub release with `verbarelay-desktop.zip`, its signature
`verbarelay-desktop.zip.minisig` and `SHA256SUMS`. Release notes are generated from the commits; they
are what the update dialog shows, and can be edited on GitHub.

Every push to `main` runs the workflow Development build, which makes the checks, signs what they built and replaces the pre-release with the tag `dev`. The workflow moves that tag itself, so leave it alone, and leave the first line of its release notes as it is, because the app reads the version and commit there. An older run never replaces a newer build. Between two normal releases the version in `Cargo.toml` can stay as it is: development builds are told apart by their commits.

The files are signed with a minisign key made for this app; the Actions secrets `MINISIGN_KEY` and
`MINISIGN_PASSWORD` hold it, and its public half is in `crates\core\src\update.rs`. Keep a backup of
the secret key and its password: installed copies only accept updates signed with that key.

`cargo xtask package` makes the same files locally from `dist\VerbaRelay Desktop`, signed if those two
variables are set.

## Licence

MIT, see [LICENSE](LICENSE). The licences of what is built into the program are in
`THIRD-PARTY-NOTICES.txt` in every release.
