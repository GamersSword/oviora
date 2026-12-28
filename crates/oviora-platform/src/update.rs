//! Signed update manifest parsing, version rules, file diffing, release-note merging,
//! optional component filtering, and GitHub zip central-directory reading (no HTTP/disk I/O).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::deflate::inflate_raw;
use crate::util::{from_base64, sha256_hex, val_i64, val_str};

pub const GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/GamersSword/oviora/releases/latest";
pub const GITHUB_PUBLISHER_PUB: &str = "gIPS8/xYzh2GyK9ylmrHXf2oA+sHSCJeLGM1So4LhAM=";
pub const ZIP_LIST_PATH: &str = "Oviora/surum-dosyalari.json";
pub const ZIP_LIST_SIG_PATH: &str = "Oviora/surum-dosyalari.sig";
pub const ZIP_ROOT: &str = "Oviora/";
pub const APP_EXE: &str = "Oviora.exe";
pub const OLD_APP_EXE: &str = "Yakamoz.exe";
pub const OLD_SUFFIX: &str = ".eski";

/// Version ordering between an offered release and the installed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionRelation {
    Older,
    Same,
    Newer,
}

/// Checks the exact `surum.txt` version shape (`YYYY.MM.DD-HHMM`, 15 ASCII chars).
pub fn is_valid_version_shape(version: &str) -> bool {
    let b = version.as_bytes();
    if b.len() != 15 {
        return false;
    }
    b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'.'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'.'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'-'
        && b[11..15].iter().all(u8::is_ascii_digit)
}

/// Matches `OvioraServer::installedVersion()`: `surum.txt` is the floor when it has a valid shape
/// and sorts newer than the saved settings value.
pub fn resolve_installed_version(saved: &str, surum_txt: Option<&str>) -> String {
    let file = surum_txt.unwrap_or("").trim();
    if is_valid_version_shape(file) && file > saved {
        file.to_string()
    } else {
        saved.to_string()
    }
}

/// Lexicographical comparison matching `QString::compare(offered, installed)` on `YYYY.MM.DD-HHMM`.
pub fn compare_versions(offered: &str, installed: &str) -> VersionRelation {
    match offered.cmp(installed) {
        Ordering::Less => VersionRelation::Older,
        Ordering::Equal => VersionRelation::Same,
        Ordering::Greater => VersionRelation::Newer,
    }
}

/// "Never back": returns `true` when `installed` is non-empty and `offered` is older than it.
pub fn should_reject_older_release(offered: &str, installed: &str) -> bool {
    !installed.is_empty() && compare_versions(offered, installed) == VersionRelation::Older
}

/// Verifies a raw 64-byte Ed25519 signature over `manifest` using a Base64-encoded 32-byte public key.
/// Matches `OvioraServer::verifySignatureWith` and delegates cryptography to `oviora_crypto::ed25519_verify`.
pub fn verify_signature_with(public_key_b64: &str, manifest: &[u8], signature_raw: &[u8]) -> bool {
    let pub_bytes = from_base64(public_key_b64);
    if pub_bytes.len() != oviora_crypto::ED25519_PUBLIC_KEY_SIZE
        || signature_raw.len() != oviora_crypto::ED25519_SIGNATURE_SIZE
    {
        return false;
    }
    oviora_crypto::ed25519_verify(&pub_bytes, manifest, signature_raw)
}

/// Convenience wrapper when the signature is Base64-encoded (as in `surum-dosyalari.sig` or server reply `"sig"`).
pub fn verify_signature_b64(public_key_b64: &str, manifest: &[u8], signature_b64: &str) -> bool {
    let sig_bytes = from_base64(signature_b64.trim());
    verify_signature_with(public_key_b64, manifest, &sig_bytes)
}

/// An entry in `surum-dosyalari.json` `"files"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub sha256: String,
    pub size: i64,
}

/// An entry in `surum-dosyalari.json` `"history"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub version: String,
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android_sha256: Option<String>,
}

/// Optional `"android"` section of `surum-dosyalari.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndroidRelease {
    pub asset: String,
    pub sha256: String,
    pub size: i64,
}

/// Parsed representation of `surum-dosyalari.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub notes: String,
    pub files: Vec<ManifestFile>,
    pub history: Vec<HistoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android: Option<AndroidRelease>,
}

/// Parses `surum-dosyalari.json` with the same lenient missing/type-mismatch handling as Qt's
/// `QJsonDocument::fromJson(manifest).object()`.
pub fn parse_manifest(manifest_bytes: &[u8]) -> Manifest {
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(manifest_bytes) else {
        return Manifest::default();
    };
    let version = val_str(obj.get("version"));
    let notes = val_str(obj.get("notes"));
    let mut files = Vec::new();
    if let Some(Value::Array(arr)) = obj.get("files") {
        for v in arr {
            let f = v.as_object();
            files.push(ManifestFile {
                path: val_str(f.and_then(|o| o.get("path"))),
                sha256: val_str(f.and_then(|o| o.get("sha256"))),
                size: val_i64(f.and_then(|o| o.get("size"))),
            });
        }
    }
    let mut history = Vec::new();
    if let Some(Value::Array(arr)) = obj.get("history") {
        for v in arr {
            let h = v.as_object();
            history.push(HistoryEntry {
                version: val_str(h.and_then(|o| o.get("version"))),
                notes: val_str(h.and_then(|o| o.get("notes"))),
                android_sha256: h
                    .and_then(|o| o.get("android_sha256"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    let android = obj.get("android").and_then(Value::as_object).map(|a| {
        AndroidRelease {
            asset: val_str(a.get("asset")),
            sha256: val_str(a.get("sha256")),
            size: val_i64(a.get("size")),
        }
    });
    Manifest {
        version,
        notes,
        files,
        history,
        android,
    }
}

/// Path guard matching `takeManifest` / `installComponent` (`OvioraServer.cpp:2372, 3227`):
/// never empty, never containing `..`, `\`, `:`, and never starting with `/`.
pub fn is_safe_manifest_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains("..")
        && !path.contains('\\')
        && !path.contains(':')
        && !path.starts_with('/')
}

/// Result of merging the offered release's notes with intermediate releases in `"history"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedNotes {
    pub notes: String,
    pub count: usize,
}

/// Merges `offered_notes` with every history entry strictly between `installed_version` and
/// `offered_version` (`installed < ver < offered`), matching `OvioraServer::takeManifest` lines 2315-2331.
pub fn merge_release_notes(
    offered_version: &str,
    offered_notes: &str,
    history: &[HistoryEntry],
    installed_version: &str,
) -> MergedNotes {
    let mut out = offered_notes.trim().to_string();
    let mut count = 1usize;
    if !installed_version.is_empty() {
        for entry in history {
            let n = entry.notes.trim();
            if n.is_empty()
                || entry.version.as_str() <= installed_version
                || entry.version.as_str() >= offered_version
            {
                continue;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&format!("{} sürümünde:\n{}", entry.version, n));
            count += 1;
        }
    }
    MergedNotes { notes: out, count }
}

/// Optional component definition matching `componentList()` in `OvioraServer.cpp:3148-3155`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionalComponent {
    pub id: &'static str,
    pub title: &'static str,
    pub prefixes: &'static [&'static str],
}

pub const OPTIONAL_COMPONENTS: &[OptionalComponent] = &[
    OptionalComponent {
        id: "vfg",
        title: "NVIDIA VFG",
        prefixes: &["runtime/nvidia-vfg/"],
    },
    OptionalComponent {
        id: "dlssnr",
        title: "NVIDIA DLSS NR",
        prefixes: &[
            "runtime/experimental/nr-ampere/",
            "runtime/experimental/nr-original/",
        ],
    },
];

/// Returns the optional component id (`"vfg"`, `"dlssnr"`) for `path`, or `None` for ordinary files.
/// Matches `OvioraServer::componentOf`.
pub fn component_of(path: &str) -> Option<&'static str> {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    for comp in OPTIONAL_COMPONENTS {
        for prefix in comp.prefixes {
            if lower.starts_with(prefix) {
                return Some(comp.id);
            }
        }
    }
    None
}

/// A zip central-directory entry (`OvioraServer::ZipEntry`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipEntry {
    pub offset: i64,
    pub csize: i64,
    pub size: i64,
    pub method: i32,
}

/// A validated release file entry, optionally linked to its GitHub zip central-directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFile {
    pub path: String,
    pub sha256: String,
    pub size: i64,
    pub offset: i64,
    pub csize: i64,
    pub method: i32,
}

impl UpdateFile {
    pub fn from_manifest(f: &ManifestFile) -> Self {
        Self {
            path: f.path.clone(),
            sha256: f.sha256.clone(),
            size: f.size,
            offset: -1,
            csize: 0,
            method: 0,
        }
    }
}

/// Extracts safe `UpdateFile` records from `manifest`. When `gh_entries` is `Some`, each file must
/// exist under `"Oviora/<path>"` with matching uncompressed size (`OvioraServer.cpp:2367-2386`).
pub fn extract_update_files(
    manifest: &Manifest,
    gh_entries: Option<&HashMap<String, ZipEntry>>,
) -> Vec<UpdateFile> {
    let mut files = Vec::new();
    for f in &manifest.files {
        if !is_safe_manifest_path(&f.path) {
            continue;
        }
        let mut u = UpdateFile::from_manifest(f);
        if let Some(entries) = gh_entries {
            let key = format!("{ZIP_ROOT}{}", f.path);
            let Some(entry) = entries.get(&key) else {
                continue;
            };
            if entry.size != u.size {
                continue;
            }
            u.offset = entry.offset;
            u.csize = entry.csize;
            u.method = entry.method;
        }
        files.push(u);
    }
    files
}

/// Filters `manifest` files belonging to `component_id` (`OvioraServer::installComponent` lines 3223-3231).
pub fn filter_component_files(manifest: &Manifest, component_id: &str) -> Vec<UpdateFile> {
    manifest
        .files
        .iter()
        .filter(|f| is_safe_manifest_path(&f.path) && component_of(&f.path) == Some(component_id))
        .map(UpdateFile::from_manifest)
        .collect()
}

/// Result of comparing the offered manifest against the installed/staged state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDiff {
    pub to_download: Vec<UpdateFile>,
    pub total_download_bytes: i64,
    pub already_staged: Vec<String>,
    /// Leftover `.eski` files (and obsolete `Yakamoz.exe` when `Oviora.exe` exists).
    pub to_delete_old: Vec<String>,
    /// Files present in `previous_manifest_paths` that are no longer in `files`.
    pub removed_from_manifest: Vec<String>,
}

/// Computes which files must be downloaded and which old/obsolete files can be cleaned up.
///
/// The `to_download` list matches `OvioraServer::takeManifest` lines 2436-2452 verbatim:
/// skips `Yakamoz.exe` when `has_app_exe`, skips uninstalled optional components, skips files whose
/// installed or staged SHA-256 already matches.
pub fn compute_update_diff(
    files: &[UpdateFile],
    app_hashes: &HashMap<String, String>,
    stage_hashes: &HashMap<String, String>,
    has_app_exe: bool,
    installed_components: &HashSet<String>,
    previous_manifest_paths: Option<&[String]>,
) -> UpdateDiff {
    let mut diff = UpdateDiff::default();

    for f in files {
        if f.path.eq_ignore_ascii_case(OLD_APP_EXE) && has_app_exe {
            continue;
        }
        if let Some(comp) = component_of(&f.path)
            && !installed_components.contains(comp)
        {
            continue;
        }
        if app_hashes.get(&f.path).is_some_and(|h| h == &f.sha256) {
            continue;
        }
        if stage_hashes.get(&f.path).is_some_and(|h| h == &f.sha256) {
            diff.already_staged.push(f.path.clone());
            continue;
        }
        diff.total_download_bytes += f.size;
        diff.to_download.push(f.clone());
    }

    let mut old_files: Vec<String> = app_hashes
        .keys()
        .filter(|p| {
            p.ends_with(OLD_SUFFIX) || (has_app_exe && p.eq_ignore_ascii_case(OLD_APP_EXE))
        })
        .cloned()
        .collect();
    old_files.sort();
    diff.to_delete_old = old_files;

    if let Some(prev) = previous_manifest_paths {
        let current_lower: HashSet<String> =
            files.iter().map(|f| f.path.to_ascii_lowercase()).collect();
        let mut removed: Vec<String> = prev
            .iter()
            .filter(|p| !current_lower.contains(&p.to_ascii_lowercase()))
            .cloned()
            .collect();
        removed.sort();
        diff.removed_from_manifest = removed;
    }

    diff
}

/// Checks downloaded file bytes against the manifest's expected size and lowercase hex SHA-256.
pub fn verify_downloaded_file(data: &[u8], expected_size: i64, expected_sha256: &str) -> bool {
    expected_size >= 0
        && data.len() as i64 == expected_size
        && sha256_hex(data) == expected_sha256
}

/// Retry delay in seconds after `failures` consecutive update failures (`OvioraServer::updateFailed`).
pub fn update_retry_delay_secs(failures: u32) -> u32 {
    if failures <= 6 { 10 } else { 60 }
}

/// Turkish retry status text matching `OvioraServer::updateFailed`.
pub fn format_update_retry_text(what: &str, failures: u32) -> String {
    let seconds = update_retry_delay_secs(failures);
    format!("{what} {seconds} saniye sonra yeniden denenecek.")
}

/// Zip asset selected from GitHub's `/releases/latest` JSON or the Oviora server's `"github"` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubZipAsset {
    pub url: String,
    pub size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Parses GitHub `/releases/latest` JSON and selects the `Oviora-*.zip` asset (`OvioraServer.cpp:2195-2208`).
pub fn parse_github_latest_release(json_bytes: &[u8]) -> Option<GithubZipAsset> {
    let Value::Object(obj) = serde_json::from_slice::<Value>(json_bytes).ok()? else {
        return None;
    };
    let mut url = String::new();
    let mut size = 0i64;
    if let Some(Value::Array(assets)) = obj.get("assets") {
        for v in assets {
            let Some(a) = v.as_object() else { continue };
            let name = val_str(a.get("name"));
            if name.starts_with("Oviora-") && name.ends_with(".zip") {
                url = val_str(a.get("browser_download_url"));
                size = val_i64(a.get("size"));
            }
        }
    }
    if url.is_empty() || size < 22 {
        return None;
    }
    Some(GithubZipAsset {
        url,
        size,
        version: None,
    })
}

/// GitHub API rate-limit status codes that trigger the 10-minute cooldown (`OvioraServer.cpp:2211`).
pub fn should_block_github_api(http_status: i32) -> bool {
    http_status == 403 || http_status == 429
}

/// Central-directory offset and byte size read from a zip's End of Central Directory (EOCD) record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipDirectoryLocation {
    pub offset: i64,
    pub size: i64,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Locates the central directory from the tail bytes of a zip file (`zipDirectory` in `OvioraServer.cpp:2059-2065`).
pub fn zip_directory(tail: &[u8]) -> Option<ZipDirectoryLocation> {
    if tail.len() < 22 {
        return None;
    }
    for i in (0..=tail.len() - 22).rev() {
        if le32(tail, i) == 0x0605_4b50 {
            return Some(ZipDirectoryLocation {
                offset: i64::from(le32(tail, i + 16)),
                size: i64::from(le32(tail, i + 12)),
            });
        }
    }
    None
}

/// Parses central-directory entries from raw central-directory bytes (`OvioraServer::zipEntries`, lines 2085-2102).
pub fn zip_entries(dir: &[u8]) -> HashMap<String, ZipEntry> {
    let mut out = HashMap::new();
    let mut i = 0usize;
    while i + 46 <= dir.len() && le32(dir, i) == 0x0201_4b50 {
        let nlen = usize::from(le16(dir, i + 28));
        let elen = usize::from(le16(dir, i + 30));
        let clen = usize::from(le16(dir, i + 32));
        if i + 46 + nlen > dir.len() {
            break;
        }
        let e = ZipEntry {
            method: i32::from(le16(dir, i + 10)),
            csize: i64::from(le32(dir, i + 20)),
            size: i64::from(le32(dir, i + 24)),
            offset: i64::from(le32(dir, i + 42)),
        };
        let name = String::from_utf8_lossy(&dir[i + 46..i + 46 + nlen]).into_owned();
        out.insert(name, e);
        i = i.saturating_add(46 + nlen + elen + clen);
    }
    out
}

/// Extracts and (when deflated) decompresses one zip entry from a chunk starting at its local file
/// header (`OvioraServer::zipEntryData`, lines 2104-2116).
pub fn zip_entry_data(chunk: &[u8], entry: &ZipEntry) -> Option<Vec<u8>> {
    if chunk.len() < 30 || le32(chunk, 0) != 0x0403_4b50 {
        return None;
    }
    if entry.csize < 0 || entry.size < 0 {
        return None;
    }
    let at = 30usize
        .checked_add(usize::from(le16(chunk, 26)))?
        .checked_add(usize::from(le16(chunk, 28)))?;
    let csize = usize::try_from(entry.csize).ok()?;
    let size = usize::try_from(entry.size).ok()?;
    let end = at.checked_add(csize)?;
    if end > chunk.len() {
        return None;
    }
    let data = &chunk[at..end];
    match entry.method {
        0 => {
            if data.len() == size {
                Some(data.to_vec())
            } else {
                None
            }
        }
        8 => inflate_raw(data, size),
        _ => None,
    }
}

/// Computes the byte range (inclusive) to request for the zip's EOCD tail (`OvioraServer.cpp:2232`).
pub fn zip_tail_range(zip_size: i64) -> Option<(i64, i64)> {
    if zip_size < 22 {
        return None;
    }
    Some(((zip_size - 66_000).max(0), zip_size - 1))
}

/// Computes the byte range (inclusive) to request for a single entry's local header + compressed body
/// (`OvioraServer.cpp:2122, 2245, 2491`).
pub fn zip_entry_range(entry: &ZipEntry, zip_size: i64) -> Option<(i64, i64)> {
    if entry.offset < 0 || entry.csize < 0 || zip_size <= 0 {
        return None;
    }
    let to = (entry.offset + 30 + 1024 + entry.csize).min(zip_size - 1);
    if entry.offset > to {
        return None;
    }
    Some((entry.offset, to))
}
