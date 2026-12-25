//! Tokens and keys live in the Windows Credential Manager, never in the settings file.

/// The VerbaRelay server's API token.
pub const SERVER_TOKEN: &str = "server-token";
/// The OpenRouter API key.
pub const OPENROUTER_KEY: &str = "openrouter-key";

pub trait Secrets: Send + Sync {
    fn get(&self, name: &str) -> Option<String>;
    /// Stores a secret; an empty one removes the entry.
    fn set(&self, name: &str, value: &str) -> Result<(), String>;
}

/// Entries named `<prefix>/<name>` in the Credential Manager of the signed-in user.
#[cfg(windows)]
pub struct CredentialManager {
    pub prefix: String,
}

#[cfg(windows)]
impl Secrets for CredentialManager {
    fn get(&self, name: &str) -> Option<String> {
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW};
        use windows::core::HSTRING;
        let target = HSTRING::from(format!("{}/{name}", self.prefix));
        let mut entry: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: CredReadW fills `entry` on success, and it stays valid until CredFree.
        unsafe {
            CredReadW(&target, CRED_TYPE_GENERIC, None, &raw mut entry).ok()?;
            let size = (*entry).CredentialBlobSize as usize;
            let bytes = if size == 0 { Vec::new() } else { std::slice::from_raw_parts((*entry).CredentialBlob, size).to_vec() };
            CredFree(entry.cast());
            String::from_utf8(bytes).ok().filter(|text| !text.is_empty())
        }
    }

    fn set(&self, name: &str, value: &str) -> Result<(), String> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredWriteW,
        };
        use windows::core::{HSTRING, PWSTR};
        let target = HSTRING::from(format!("{}/{name}", self.prefix));
        if value.is_empty() {
            // SAFETY: `target` outlives the call.
            return match unsafe { CredDeleteW(&target, CRED_TYPE_GENERIC, None) } {
                Err(error) if error.code() != ERROR_NOT_FOUND.to_hresult() => Err(error.message()),
                _ => Ok(()),
            };
        }
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let mut target = wide(&format!("{}/{name}", self.prefix));
        let mut user = wide("VerbaRelay Desktop");
        let mut blob = value.as_bytes().to_vec();
        let entry = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            UserName: PWSTR(user.as_mut_ptr()),
            CredentialBlob: blob.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: every buffer outlives the call, which copies them.
        unsafe { CredWriteW(&raw const entry, 0) }.map_err(|error| error.message())
    }
}

/// Secrets in memory, for tests.
#[derive(Default)]
pub struct MemorySecrets(std::sync::Mutex<std::collections::HashMap<String, String>>);

impl Secrets for MemorySecrets {
    fn get(&self, name: &str) -> Option<String> {
        self.0.lock().unwrap().get(name).cloned().filter(|text| !text.is_empty())
    }
    fn set(&self, name: &str, value: &str) -> Result<(), String> {
        self.0.lock().unwrap().insert(name.into(), value.into());
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn credential_manager_round_trip() {
        let store = CredentialManager { prefix: format!("VerbaRelay Desktop test {}", uuid::Uuid::new_v4()) };
        assert_eq!(store.get("x"), None);
        store.set("x", "gehëim").unwrap();
        assert_eq!(store.get("x").as_deref(), Some("gehëim"));
        store.set("x", "").unwrap();
        assert_eq!(store.get("x"), None);
        store.set("x", "").unwrap();
    }
}
