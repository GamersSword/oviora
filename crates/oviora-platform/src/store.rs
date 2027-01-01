//! The platform client's on-disk data, in exactly the C++ app's layout but inside a data folder chosen
//! by the caller (`DataStore::new`); the default is a Rust-app folder, never the installed app's:
//!
//! - `platform.ini` (`QSettings` INI): `[yakamoz_server]` `srv`, `token` (`dpapi1:`), `user`,
//!   `installed_version`, `events_last`, `notify_<type>`; `[mesaj]` `device`, `key` (`dpapi1:`).
//! - `mesajlar.dat`: the message history JSON, DPAPI-sealed as a whole (`dpapi1:<base64>`).
//! - `sunucu.txt`: the connection code (`YAKAMOZ-SUNUCU-...`); the C++ reads it next to the exe,
//!   here the data folder is asked first, then the app folder.
//!
//! A read-only store never writes anything (the probe uses one on a copied session).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use crate::ini::IniDoc;
use crate::secret;
use crate::server::{ConnectionCode, SETTINGS_GROUP, parse_connection_code};
use crate::update::resolve_installed_version;
use crate::util::{from_base64, to_base64};

const MESSAGE_GROUP: &str = "mesaj";
pub const SETTINGS_FILE: &str = "platform.ini";
pub const MESSAGES_FILE: &str = "mesajlar.dat";
pub const CONNECTION_FILE: &str = "sunucu.txt";
pub const VERSION_FILE: &str = "surum.txt";

/// The production server (no connection code given): the site's own domain with its public certificate, so the
/// server can move to another machine without a new app. Same as the Android build (`android/app/build.gradle`).
pub const DEFAULT_SERVER_URL: &str = "https://oviora.tr/api.php";
pub const DEFAULT_CERT_SHA256: &str = "";
/// The address up to 2026.12.30, by IP with a pinned certificate: the same server, the same accounts. A stored
/// login or a `sunucu.txt` from then goes on at the domain.
pub const OLD_SERVER_URL: &str = "https://148.135.181.246/yakamoz/api.php";

/// A connection code of the production server's old address, turned into the domain's; others unchanged.
pub fn current_address(code: ConnectionCode) -> ConnectionCode {
    if code.server_url != OLD_SERVER_URL {
        return code;
    }
    ConnectionCode {
        server_url: DEFAULT_SERVER_URL.to_string(),
        cert_fp: DEFAULT_CERT_SHA256.to_string(),
        publisher_pub: code.publisher_pub,
    }
}

/// The stored login (`OvioraServer::load`).
#[derive(Clone, Default)]
pub struct StoredSession {
    pub server_url: String,
    pub token: Zeroizing<String>,
    pub user: String,
    /// The stored token was plain and Windows would re-encrypt it (`SecretStore::needsUpgrade`).
    pub token_needs_upgrade: bool,
}

impl std::fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSession")
            .field("server_url", &self.server_url)
            .field("token", &if self.token.is_empty() { "<none>" } else { "<redacted>" })
            .field("user", &self.user)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct DataStore {
    dir: PathBuf,
    app_dir: Option<PathBuf>,
    read_only: bool,
}

impl DataStore {
    pub fn new(dir: impl Into<PathBuf>, app_dir: Option<PathBuf>, read_only: bool) -> Self {
        Self {
            dir: dir.into(),
            app_dir,
            read_only,
        }
    }

    /// `<exe folder>\runtime_local_rs`: the C++ app's portable `runtime_local` layout under a name of its own.
    pub fn default_dir() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("runtime_local_rs")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join(SETTINGS_FILE)
    }

    fn read_settings(&self) -> IniDoc {
        fs::read(self.settings_path())
            .map(|b| IniDoc::parse(&String::from_utf8_lossy(&b)))
            .unwrap_or_default()
    }

    fn edit_settings(&self, edit: impl FnOnce(&mut IniDoc)) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        let mut doc = self.read_settings();
        edit(&mut doc);
        write_atomic(&self.settings_path(), doc.to_text().as_bytes())
    }

    fn get(&self, group: &str, key: &str) -> Option<String> {
        self.read_settings().get(group, key)
    }

    pub fn load_session(&self) -> StoredSession {
        let doc = self.read_settings();
        let stored_token = doc.get(SETTINGS_GROUP, "token").unwrap_or_default();
        StoredSession {
            server_url: doc.get(SETTINGS_GROUP, "srv").unwrap_or_default(),
            token: secret::unprotect(&stored_token),
            user: doc.get(SETTINGS_GROUP, "user").unwrap_or_default(),
            token_needs_upgrade: secret::needs_upgrade(&stored_token),
        }
    }

    /// `OvioraServer::save`: the token DPAPI-encrypted.
    pub fn save_session(&self, server_url: &str, token: &str, user: &str) -> io::Result<()> {
        let sealed = secret::protect(token);
        self.edit_settings(|doc| {
            doc.set(SETTINGS_GROUP, "srv", server_url);
            doc.set(SETTINGS_GROUP, "token", &sealed);
            doc.set(SETTINGS_GROUP, "user", user);
        })
    }

    /// `OvioraServer::installedVersion`: the stored release, with the package's `surum.txt` as the floor.
    pub fn installed_version(&self) -> String {
        let saved = self.get(SETTINGS_GROUP, "installed_version").unwrap_or_default();
        let file = self
            .app_dir
            .as_ref()
            .and_then(|d| fs::read(d.join(VERSION_FILE)).ok())
            .map(|b| String::from_utf8_lossy(&b).trim().to_string());
        resolve_installed_version(&saved, file.as_deref())
    }

    pub fn events_last(&self) -> i64 {
        self.get(SETTINGS_GROUP, "events_last")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|v| v as i64)
            .unwrap_or(-1)
    }

    /// paket: the release an installed update brought (`installed_version`, as `applyUpdate` writes it).
    pub fn set_installed_version(&self, version: &str) -> io::Result<()> {
        self.edit_settings(|doc| doc.set(SETTINGS_GROUP, "installed_version", version))
    }

    /// paket: "Bu sürümde" for the next start (`whats_new_version` / `_notes` / `_count`).
    pub fn set_whats_new(&self, version: &str, notes: &str, count: usize) -> io::Result<()> {
        self.edit_settings(|doc| {
            doc.set(SETTINGS_GROUP, "whats_new_version", version);
            doc.set(SETTINGS_GROUP, "whats_new_notes", notes);
            doc.set(SETTINGS_GROUP, "whats_new_count", &count.to_string());
        })
    }

    /// paket: the constructor's part of `OvioraServer`: the notes are shown at the start right after the update
    /// (`installed` matches) and forgotten at once either way. Returns `(notes, count)`.
    pub fn take_whats_new(&self, installed: &str) -> Option<(String, usize)> {
        let doc = self.read_settings();
        let version = doc.get(SETTINGS_GROUP, "whats_new_version").unwrap_or_default();
        if version.is_empty() {
            return None;
        }
        let notes = doc.get(SETTINGS_GROUP, "whats_new_notes").unwrap_or_default();
        let count = doc
            .get(SETTINGS_GROUP, "whats_new_count")
            .and_then(|c| c.trim().parse::<usize>().ok())
            .unwrap_or(1);
        let _ = self.edit_settings(|doc| {
            doc.remove(SETTINGS_GROUP, "whats_new_version");
            doc.remove(SETTINGS_GROUP, "whats_new_notes");
            doc.remove(SETTINGS_GROUP, "whats_new_count");
        });
        (version == installed && !notes.trim().is_empty()).then_some((notes, count))
    }

    pub fn set_events_last(&self, last: i64) -> io::Result<()> {
        self.edit_settings(|doc| doc.set(SETTINGS_GROUP, "events_last", &last.to_string()))
    }

    /// `OvioraServer::notifyEnabled` (default on).
    pub fn notify_enabled(&self, event_type: &str) -> bool {
        self.get(SETTINGS_GROUP, &format!("notify_{event_type}"))
            .map(|v| !matches!(v.trim(), "false" | "0" | ""))
            .unwrap_or(true)
    }

    pub fn set_notify_enabled(&self, event_type: &str, on: bool) -> io::Result<()> {
        self.edit_settings(|doc| doc.set(SETTINGS_GROUP, &format!("notify_{event_type}"), if on { "true" } else { "false" }))
    }

    /// The connection code: `sunucu.txt` in the data folder, then in the app folder.
    pub fn connection_code(&self) -> Option<ConnectionCode> {
        let mut dirs = vec![self.dir.clone()];
        dirs.extend(self.app_dir.clone());
        dirs.iter()
            .filter_map(|d| fs::read(d.join(CONNECTION_FILE)).ok())
            .find_map(|b| parse_connection_code(String::from_utf8_lossy(&b).trim()))
    }

    /// The messaging device key (`MessageCenter::ensureKey`): device id and the X25519 private key.
    pub fn load_device_key(&self) -> Option<(String, Zeroizing<oviora_crypto::PrivateKey>)> {
        let doc = self.read_settings();
        let device = doc.get(MESSAGE_GROUP, "device").unwrap_or_default();
        let key_b64 = secret::unprotect(&doc.get(MESSAGE_GROUP, "key").unwrap_or_default());
        let raw = Zeroizing::new(from_base64(&key_b64));
        if device.is_empty() || raw.len() != oviora_crypto::KEY_SIZE {
            return None;
        }
        let mut key = Zeroizing::new([0u8; oviora_crypto::KEY_SIZE]);
        key.copy_from_slice(&raw);
        Some((device, key))
    }

    pub fn save_device_key(&self, device: &str, key: &oviora_crypto::PrivateKey) -> io::Result<()> {
        let b64 = Zeroizing::new(to_base64(key));
        let sealed = secret::protect(&b64);
        self.edit_settings(|doc| {
            doc.set(MESSAGE_GROUP, "device", device);
            doc.set(MESSAGE_GROUP, "key", &sealed);
        })
    }

    /// The plain JSON of `mesajlar.dat` (DPAPI-opened).
    pub fn load_messages(&self) -> Option<Zeroizing<String>> {
        let bytes = fs::read(self.dir.join(MESSAGES_FILE)).ok()?;
        let plain = secret::unprotect(&String::from_utf8_lossy(&bytes));
        (!plain.is_empty()).then_some(plain)
    }

    pub fn save_messages(&self, plain_json: &str) -> io::Result<()> {
        if self.read_only || plain_json.is_empty() {
            return Ok(());
        }
        write_atomic(&self.dir.join(MESSAGES_FILE), secret::protect(plain_json).as_bytes())
    }
}

/// `QSaveFile`-like: written beside, then moved over the old file.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp-rs");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oviora-platform-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn session_roundtrip_and_read_only() {
        let dir = temp_dir("session");
        let store = DataStore::new(&dir, None, false);
        assert!(store.load_session().token.is_empty());
        store.save_session("https://127.0.0.1/api.php", "tok-123", "ali").unwrap();
        store.set_events_last(42).unwrap();
        store.set_notify_enabled("message", false).unwrap();
        let s = store.load_session();
        assert_eq!(s.server_url, "https://127.0.0.1/api.php");
        assert_eq!(s.token.as_str(), "tok-123");
        assert_eq!(s.user, "ali");
        assert_eq!(store.events_last(), 42);
        assert!(!store.notify_enabled("message"));
        assert!(store.notify_enabled("friend_request"));
        let text = fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap();
        assert!(!text.contains("tok-123") || !cfg!(windows));

        let ro = DataStore::new(&dir, None, true);
        ro.save_session("x", "y", "z").unwrap();
        assert_eq!(ro.load_session().user, "ali");

        let key = [7u8; 32];
        store.save_device_key("00000000deadbeef", &key).unwrap();
        let (dev, k) = store.load_device_key().unwrap();
        assert_eq!(dev, "00000000deadbeef");
        assert_eq!(*k, key);
        store.save_messages("{\"user\":\"ali\"}").unwrap();
        assert_eq!(store.load_messages().unwrap().as_str(), "{\"user\":\"ali\"}");
        let _ = fs::remove_dir_all(&dir);
    }
}
