//! paket: downloading and installing a signed release, the file half of `OvioraServer`'s updater
//! (`takeManifest`'s diff, `downloadNext`, `applyUpdate`, `cleanupOldFiles`, `componentInstalled`, `hashFile`).
//!
//! The files a release changes are fetched into `<app>\_guncelleme` (each checked against the signed list's
//! size and SHA-256 before it is kept). Installing moves them into place while the program runs: Windows cannot
//! overwrite a running file but can rename it, so each old file becomes `<name>.eski` and is deleted at the next
//! start; then the program starts itself again (`Oviora.exe` when the release brought it).

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::http::{ApiClient, GITHUB_RANGE_TIMEOUT};
use crate::update::{
    APP_EXE, GithubZipAsset, OLD_APP_EXE, OLD_SUFFIX, OPTIONAL_COMPONENTS, UpdateFile, ZipEntry, component_of,
    verify_downloaded_file, zip_entry_data,
};

/// `stageDir()`: `<app>\_guncelleme`.
pub const STAGE_DIR: &str = "_guncelleme";
const PART_SUFFIX: &str = ".part";

pub fn stage_dir(app_dir: &Path) -> PathBuf {
    app_dir.join(STAGE_DIR)
}

/// `hashFile`: SHA-256 (lowercase hex) of a file, kept while its size and time stay the same (hashing ~400 MB
/// at every check would be slow). The C++ keeps the cache in its settings; here it lives as long as the process.
#[derive(Default)]
pub struct HashCache {
    map: Mutex<HashMap<PathBuf, (u64, SystemTime, String)>>,
}

impl HashCache {
    pub fn hash(&self, path: &Path) -> Option<String> {
        let meta = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
        let stamp = (meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        let key = PathBuf::from(path.to_string_lossy().to_lowercase());
        if let Some((len, time, hash)) = self.map.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
            && (*len, *time) == stamp
        {
            return Some(hash.clone());
        }
        let hash = hash_file(path).ok()?;
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (stamp.0, stamp.1, hash.clone()));
        Some(hash)
    }
}

pub(crate) fn hash_file(path: &Path) -> io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(crate::util::hex_lower(&h.finalize()))
}

/// `componentInstalled`: one of the component's folders holds files.
pub fn component_installed(app_dir: &Path, id: &str) -> bool {
    OPTIONAL_COMPONENTS.iter().filter(|c| c.id == id).any(|c| {
        c.prefixes.iter().any(|prefix| {
            fs::read_dir(app_dir.join(prefix))
                .map(|it| it.flatten().any(|e| e.file_type().is_ok_and(|t| t.is_file())))
                .unwrap_or(false)
        })
    })
}

/// The files of `files` that must be fetched (`takeManifest`'s worker): not the old starter when `Oviora.exe`
/// is there, optional components only when installed, nothing whose installed or already staged copy matches.
pub fn plan_downloads(files: &[UpdateFile], app_dir: &Path, cache: &HashCache) -> Vec<UpdateFile> {
    let stage = stage_dir(app_dir);
    let has_app_exe = app_dir.join(APP_EXE).is_file();
    files
        .iter()
        .filter(|f| !(f.path.eq_ignore_ascii_case(OLD_APP_EXE) && has_app_exe))
        .filter(|f| component_of(&f.path).is_none_or(|c| component_installed(app_dir, c)))
        .filter(|f| cache.hash(&app_dir.join(&f.path)).as_deref() != Some(f.sha256.as_str()))
        .filter(|f| cache.hash(&stage.join(&f.path)).as_deref() != Some(f.sha256.as_str()))
        .cloned()
        .collect()
}

/// `QDir(stageDir()).exists() && !isEmpty()`.
pub fn stage_has_files(app_dir: &Path) -> bool {
    fs::read_dir(stage_dir(app_dir)).map(|mut it| it.next().is_some()).unwrap_or(false)
}

/// Where one file of the release comes from.
pub enum Source<'a> {
    /// The GitHub release zip (Range request for the entry, then inflated).
    Github { http: &'a reqwest::Client, pack: &'a GithubZipAsset },
    /// The Oviora server (`?a=file&h=<sha256>`, pinned TLS, the login token).
    Server { api: &'a ApiClient, token: &'a str },
}

/// `downloadNext` for one file: fetched, size and SHA-256 checked, written to `<stage>\<path>.part` and renamed
/// to `<stage>\<path>`. Returns an error line the caller shows (`Güncelleme indirilemedi (<path>).`).
pub async fn download_file(source: &Source<'_>, f: &UpdateFile, app_dir: &Path) -> Result<(), String> {
    let failed = || format!("Güncelleme indirilemedi ({}).", f.path);
    let data = match source {
        Source::Github { http, pack } => {
            if f.offset < 0 || f.csize <= 0 {
                return Err(failed());
            }
            let entry = ZipEntry {
                offset: f.offset,
                csize: f.csize,
                size: f.size,
                method: f.method,
            };
            let to = (f.offset + 30 + 1024 + f.csize).min(pack.size - 1);
            let r = http
                .get(&pack.url)
                .header("Range", format!("bytes={}-{to}", f.offset))
                .timeout(GITHUB_RANGE_TIMEOUT)
                .send()
                .await
                .map_err(|_| failed())?;
            // A server ignoring Range sends the whole zip: only a partial answer is read
            if r.status().as_u16() != 206 {
                return Err(failed());
            }
            let chunk = r.bytes().await.map_err(|_| failed())?;
            zip_entry_data(&chunk, &entry).ok_or_else(failed)?
        }
        Source::Server { api, token } => api.get_file(&f.sha256, token).await.map_err(|_| failed())?,
    };
    if !verify_downloaded_file(&data, f.size, &f.sha256) {
        return Err(failed());
    }
    let target = stage_dir(app_dir).join(&f.path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|_| format!("Güncelleme dosyası yazılamadı: {}.", f.path))?;
    }
    let part = PathBuf::from(format!("{}{PART_SUFFIX}", target.display()));
    fs::write(&part, &data).map_err(|_| format!("Güncelleme dosyası yazılamadı: {}.", f.path))?;
    let _ = fs::remove_file(&target);
    fs::rename(&part, &target).map_err(|_| format!("Güncelleme dosyası yazılamadı: {}.", f.path))
}

/// What `apply_staged` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub moved: usize,
    /// The program to start again: `Oviora.exe` when it is there, else `current_exe`.
    pub restart: PathBuf,
}

fn staged_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(it) = fs::read_dir(dir) else { return };
    for e in it.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => staged_files(&p, out),
            Ok(t) if t.is_file() => out.push(p),
            _ => {}
        }
    }
}

/// `applyUpdate`'s file part: every staged file (not the `.part` ones) moves into the program folder, the file
/// it replaces renamed to `<name>.eski` first; the stage folder is removed.
pub fn apply_staged(app_dir: &Path, current_exe: &Path) -> Applied {
    let stage = stage_dir(app_dir);
    let mut files = Vec::new();
    staged_files(&stage, &mut files);
    let mut moved = 0;
    for staged in files {
        if staged.to_string_lossy().ends_with(PART_SUFFIX) {
            continue;
        }
        let Ok(rel) = staged.strip_prefix(&stage) else { continue };
        let target = app_dir.join(rel);
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if target.exists() {
            let aside = PathBuf::from(format!("{}{OLD_SUFFIX}", target.display()));
            let _ = fs::remove_file(&aside);
            if fs::rename(&target, &aside).is_err() {
                eprintln!("update: could not move aside {}", target.display());
                continue;
            }
        }
        if fs::rename(&staged, &target).is_ok() {
            moved += 1;
        }
    }
    let _ = fs::remove_dir_all(&stage);
    let app_exe = app_dir.join(APP_EXE);
    let restart = if app_exe.is_file() { app_exe } else { current_exe.to_path_buf() };
    Applied { moved, restart }
}

/// `cleanupOldFiles`: the `*.eski` files an earlier install moved aside (in use then, free now).
pub fn cleanup_old_files(app_dir: &Path) -> usize {
    let mut files = Vec::new();
    staged_files(app_dir, &mut files);
    files
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(OLD_SUFFIX))
        .filter(|p| fs::remove_file(p).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::sha256_hex;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oviora-update-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn file(path: &str, data: &[u8]) -> UpdateFile {
        UpdateFile {
            path: path.into(),
            sha256: sha256_hex(data),
            size: data.len() as i64,
            offset: -1,
            csize: 0,
            method: 0,
        }
    }

    #[test]
    fn plan_skips_current_staged_components_and_old_starter() {
        let app = temp("plan");
        fs::write(app.join("Oviora.exe"), b"old exe").unwrap();
        fs::write(app.join("same.dll"), b"same").unwrap();
        fs::create_dir_all(stage_dir(&app)).unwrap();
        fs::write(stage_dir(&app).join("staged.dll"), b"staged").unwrap();
        let files = vec![
            file("Oviora.exe", b"new exe"),
            file("same.dll", b"same"),
            file("staged.dll", b"staged"),
            file("Yakamoz.exe", b"starter"),
            file("runtime/nvidia-vfg/x.dll", b"vfg"),
            file("shaders/new.dxil", b"shader"),
        ];
        let todo: Vec<String> = plan_downloads(&files, &app, &HashCache::default()).into_iter().map(|f| f.path).collect();
        assert_eq!(todo, vec!["Oviora.exe".to_string(), "shaders/new.dxil".to_string()]);
        // An installed component gets its files
        fs::create_dir_all(app.join("runtime/nvidia-vfg")).unwrap();
        fs::write(app.join("runtime/nvidia-vfg/old.dll"), b"o").unwrap();
        let todo = plan_downloads(&files, &app, &HashCache::default());
        assert!(todo.iter().any(|f| f.path == "runtime/nvidia-vfg/x.dll"));
        let _ = fs::remove_dir_all(&app);
    }

    #[test]
    fn apply_moves_aside_and_cleanup_removes() {
        let app = temp("apply");
        fs::write(app.join("Oviora.exe"), b"old").unwrap();
        let stage = stage_dir(&app);
        fs::create_dir_all(stage.join("shaders")).unwrap();
        fs::write(stage.join("Oviora.exe"), b"new").unwrap();
        fs::write(stage.join("shaders/a.dxil"), b"a").unwrap();
        fs::write(stage.join("half.dll.part"), b"x").unwrap();
        let r = apply_staged(&app, &app.join("other.exe"));
        assert_eq!(r.moved, 2);
        assert_eq!(r.restart, app.join("Oviora.exe"));
        assert_eq!(fs::read(app.join("Oviora.exe")).unwrap(), b"new");
        assert_eq!(fs::read(app.join("Oviora.exe.eski")).unwrap(), b"old");
        assert_eq!(fs::read(app.join("shaders/a.dxil")).unwrap(), b"a");
        assert!(!stage.exists());
        assert!(!app.join("half.dll").exists());
        assert_eq!(cleanup_old_files(&app), 1);
        assert!(!app.join("Oviora.exe.eski").exists());
        let _ = fs::remove_dir_all(&app);
    }
}
