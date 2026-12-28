//! What is kept between runs, as the C++ app keeps it: `platform.ini`, group `[altyazi-ekrani]`, keys `on`,
//! `key` (DPAPI-sealed), `code` and `id`. The platform service writes the same file for its own groups, so an
//! edit starts over when the file changed under it, and a file that cannot be read is never written over.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::Duration;

use oviora_platform::ini::IniDoc;
use oviora_platform::secret;

use crate::keys::Keys;

const FILE: &str = "platform.ini";
const GROUP: &str = "altyazi-ekrani";

pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn read(&self) -> io::Result<Option<String>> {
        match fs::read(self.dir.join(FILE)) {
            Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| io::Error::from(ErrorKind::InvalidData)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn doc(&self) -> IniDoc {
        IniDoc::parse(&self.read().ok().flatten().unwrap_or_default())
    }

    fn set(&self, values: &[(&str, &str)]) {
        let mut result = Ok(());
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            result = self.try_set(values);
            if result.is_ok() {
                return;
            }
        }
        if let Err(e) = result {
            eprintln!("subtitle-screen: settings not saved: {}", e.kind());
        }
    }

    fn try_set(&self, values: &[(&str, &str)]) -> io::Result<()> {
        let before = self.read()?;
        let mut doc = IniDoc::parse(before.as_deref().unwrap_or_default());
        if values.iter().all(|(k, v)| doc.get(GROUP, k).as_deref() == Some(*v)) {
            return Ok(());
        }
        for (k, v) in values {
            doc.set(GROUP, k, v);
        }
        fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(FILE);
        let tmp = path.with_extension("tmp-phone");
        fs::write(&tmp, doc.to_text())?;
        let done = match self.read() {
            Ok(now) if now == before => fs::rename(&tmp, &path),
            Ok(_) => Err(io::Error::from(ErrorKind::ResourceBusy)),
            Err(e) => Err(e),
        };
        if done.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        done
    }

    /// Sharing was left on (QVariant's toBool)
    pub fn on(&self) -> bool {
        self.doc().get(GROUP, "on").is_some_and(|v| !matches!(v.to_ascii_lowercase().as_str(), "" | "0" | "false"))
    }

    pub fn set_on(&self, on: bool) {
        self.set(&[("on", if on { "true" } else { "false" })]);
    }

    /// The kept key, code and id; what is missing (or, with `renew`, the key and code) is made and kept.
    pub fn keys(&self, renew: bool) -> Keys {
        let doc = self.doc();
        let get = |k| doc.get(GROUP, k).unwrap_or_default();
        let mut keys = Keys { key: String::new(), code: String::new(), id: get("id") };
        if !renew {
            keys.key = secret::unprotect(&get("key")).to_string();
            keys.code = get("code");
        }
        let fresh = Keys::new();
        let mut changed: Vec<(&str, String)> = Vec::new();
        if keys.key.len() < 16 || keys.code.len() != 6 {
            keys.key = fresh.key;
            keys.code = fresh.code;
            changed.push(("key", secret::protect(&keys.key)));
            changed.push(("code", keys.code.clone()));
        }
        if keys.id.is_empty() {
            keys.id = fresh.id;
            changed.push(("id", keys.id.clone()));
        }
        if !changed.is_empty() {
            let changed: Vec<(&str, &str)> = changed.iter().map(|(k, v)| (*k, v.as_str())).collect();
            self.set(&changed);
        }
        keys
    }
}
