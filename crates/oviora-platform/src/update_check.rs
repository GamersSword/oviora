//! The update check of `OvioraServer` (`githubCheckUpdate`, `githubReadZip`, `serverCheckUpdate`,
//! the version part of `takeManifest`): GitHub's latest release, its signed list read from the zip
//! with Range requests and checked with the publisher's Ed25519 key, the server's `update` action as
//! the fallback. paket: the check also hands back the signed release it read ([`SignedRelease`]), which
//! `update_install` downloads and installs.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, json};

use crate::http::{ApiClient, GITHUB_API_TIMEOUT, GITHUB_RANGE_TIMEOUT};
use crate::server::parse_server_update_reply;
use crate::update::{
    GITHUB_PUBLISHER_PUB, GithubZipAsset, VersionRelation, ZipEntry, ZIP_LIST_PATH, ZIP_LIST_SIG_PATH, compare_versions,
    merge_release_notes, parse_github_latest_release, parse_manifest, should_block_github_api, verify_signature_b64,
    zip_directory, zip_entries, zip_entry_data, zip_entry_range, zip_tail_range,
};

pub const SIGNATURE_REJECTED_TEXT: &str = "Güncellemenin imzası doğrulanamadı, kurulmadı.";

/// What the update check found (`update_state` / `update_text` of the C++).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    /// Nothing to install (`"none"`), with the line the C++ shows.
    None { text: String },
    /// A newer signed release.
    Available {
        version: String,
        notes: String,
        notes_count: usize,
        /// The GitHub zip it is in (empty for a server-hosted release).
        pack_url: String,
        pack_size: i64,
    },
    Error { text: String },
    /// paket: the files of `version` are being fetched into `_guncelleme` (`"downloading"`).
    Downloading { version: String, text: String, done: i64, total: i64 },
    /// paket: everything is staged; installed when no game runs (`"ready"`).
    Ready { version: String, text: String },
}

/// paket: the signed release a check found: its list (signature already checked) and, for a GitHub release,
/// the zip and where each entry is in it. A server-hosted release has an empty `pack.url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRelease {
    pub manifest: Vec<u8>,
    pub pack: GithubZipAsset,
    pub entries: HashMap<String, ZipEntry>,
}

/// Where a GitHub check left off (`gh_api_blocked_until`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GithubLimit {
    pub blocked_until_ms: i64,
}

enum GithubOutcome {
    Done(UpdateStatus, Option<SignedRelease>),
    /// Ask the server instead (`- asking the server`).
    Fallback,
}

/// The whole check; `server` is the signed-in API client (`None` skips the server fallback).
pub async fn check_for_update(
    http: &reqwest::Client,
    github_api_url: &str,
    server: Option<(&ApiClient, &str)>,
    publisher_pub: &str,
    installed: &str,
    limit: &mut GithubLimit,
    now_ms: i64,
) -> UpdateStatus {
    check_for_update_release(http, github_api_url, server, publisher_pub, GITHUB_PUBLISHER_PUB, installed, limit, now_ms)
        .await
        .0
}

/// paket: [`check_for_update`] that also returns the signed release behind an `Available` status.
/// `github_pub` is the key the GitHub zip's list must be signed with (`GITHUB_PUBLISHER_PUB`; tests their own).
#[allow(clippy::too_many_arguments)]
pub async fn check_for_update_release(
    http: &reqwest::Client,
    github_api_url: &str,
    server: Option<(&ApiClient, &str)>,
    publisher_pub: &str,
    github_pub: &str,
    installed: &str,
    limit: &mut GithubLimit,
    now_ms: i64,
) -> (UpdateStatus, Option<SignedRelease>) {
    if now_ms >= limit.blocked_until_ms {
        match github_latest(http, github_api_url, github_pub, installed, limit, now_ms).await {
            GithubOutcome::Done(s, r) => return (s, r),
            GithubOutcome::Fallback => {}
        }
    }
    let Some((api, token)) = server else {
        return (
            UpdateStatus::Error {
                text: "Güncelleme denetlenemedi.".to_string(),
            },
            None,
        );
    };
    server_check(http, api, token, publisher_pub, github_pub, installed).await
}

async fn server_check(
    http: &reqwest::Client,
    api: &ApiClient,
    token: &str,
    publisher_pub: &str,
    github_pub: &str,
    installed: &str,
) -> (UpdateStatus, Option<SignedRelease>) {
    let mut body = Map::new();
    body.insert("version".into(), json!(installed));
    let reply = api.post("update", body, installed, token).await;
    let parsed = parse_server_update_reply(&reply.value());
    if reply.error.is_none()
        && let Some(gh) = parsed.github
    {
        // A newer GitHub release the server already read: its zip without the API (a failure is final)
        return match read_signed_zip(http, &gh, github_pub).await {
            Ok((manifest, entries)) => {
                let status = offer_from_manifest(&manifest, &gh, installed);
                (status, Some(SignedRelease { manifest, pack: gh, entries }))
            }
            Err(ZipError::Signature) => (
                UpdateStatus::Error {
                    text: SIGNATURE_REJECTED_TEXT.to_string(),
                },
                None,
            ),
            Err(ZipError::Read) => (
                UpdateStatus::Error {
                    text: "Güncelleme indirilemedi.".to_string(),
                },
                None,
            ),
        };
    }
    if let Some(error) = reply.error {
        return (UpdateStatus::Error { text: error }, None);
    }
    if parsed.none {
        return (
            UpdateStatus::None {
                text: "Henüz yayınlanmış bir güncelleme yok.".to_string(),
            },
            None,
        );
    }
    if !verify_signature_b64(publisher_pub, parsed.manifest.as_bytes(), &parsed.sig) {
        return (
            UpdateStatus::Error {
                text: SIGNATURE_REJECTED_TEXT.to_string(),
            },
            None,
        );
    }
    let gh = GithubZipAsset {
        url: String::new(),
        size: 0,
        version: None,
    };
    let manifest = parsed.manifest.into_bytes();
    let mut status = offer_from_manifest(&manifest, &gh, installed);
    // The server's reply names the version and notes itself (`takeManifest(manifest, r.version, r.notes)`)
    if let UpdateStatus::Available { version, notes, notes_count, .. } = &mut status {
        let m = parse_manifest(&manifest);
        *version = parsed.version.clone();
        let merged = merge_release_notes(&parsed.version, &parsed.notes, &m.history, installed);
        *notes = merged.notes;
        *notes_count = merged.count;
    }
    let release = SignedRelease {
        manifest,
        pack: gh,
        entries: HashMap::new(),
    };
    (status, Some(release))
}

async fn github_latest(
    http: &reqwest::Client,
    url: &str,
    github_pub: &str,
    installed: &str,
    limit: &mut GithubLimit,
    now_ms: i64,
) -> GithubOutcome {
    let response = http
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .timeout(GITHUB_API_TIMEOUT)
        .send()
        .await;
    let Ok(response) = response else {
        return GithubOutcome::Fallback;
    };
    let status = i32::from(response.status().as_u16());
    let ok = response.status().is_success();
    let body = response.bytes().await.unwrap_or_default();
    let asset = if ok { parse_github_latest_release(&body) } else { None };
    let Some(asset) = asset else {
        if should_block_github_api(status) {
            limit.blocked_until_ms = now_ms + 10 * 60 * 1000;
        }
        return GithubOutcome::Fallback;
    };
    match read_signed_zip(http, &asset, github_pub).await {
        Ok((manifest, entries)) => {
            let status = offer_from_manifest(&manifest, &asset, installed);
            GithubOutcome::Done(status, Some(SignedRelease { manifest, pack: asset, entries }))
        }
        // Not signed by the publisher: nothing of it is offered (and no fallback, like the C++)
        Err(ZipError::Signature) => GithubOutcome::Done(
            UpdateStatus::Error {
                text: SIGNATURE_REJECTED_TEXT.to_string(),
            },
            None,
        ),
        Err(ZipError::Read) => GithubOutcome::Fallback,
    }
}

enum ZipError {
    Read,
    Signature,
}

async fn range(http: &reqwest::Client, url: &str, from: i64, to: i64) -> Option<Vec<u8>> {
    let r = http
        .get(url)
        .header("Range", format!("bytes={from}-{to}"))
        .timeout(GITHUB_RANGE_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.bytes().await.ok().map(|b| b.to_vec())
}

/// The signed list inside the release zip, read with Range requests (not counted against the API limit).
async fn read_signed_zip(
    http: &reqwest::Client,
    asset: &GithubZipAsset,
    github_pub: &str,
) -> Result<(Vec<u8>, HashMap<String, ZipEntry>), ZipError> {
    let (from, to) = zip_tail_range(asset.size).ok_or(ZipError::Read)?;
    let tail = range(http, &asset.url, from, to).await.ok_or(ZipError::Read)?;
    let dir_at = zip_directory(&tail).ok_or(ZipError::Read)?;
    if dir_at.offset < 0 || dir_at.size <= 0 {
        return Err(ZipError::Read);
    }
    let dir = range(http, &asset.url, dir_at.offset, (dir_at.offset + dir_at.size - 1).min(asset.size - 1))
        .await
        .ok_or(ZipError::Read)?;
    let entries = zip_entries(&dir);
    let (Some(list), Some(sig)) = (entries.get(ZIP_LIST_PATH), entries.get(ZIP_LIST_SIG_PATH)) else {
        return Err(ZipError::Read);
    };
    if list.csize <= 0 || sig.csize <= 0 {
        return Err(ZipError::Read);
    }
    let (la, lb) = zip_entry_range(list, asset.size).ok_or(ZipError::Read)?;
    let (sa, sb) = zip_entry_range(sig, asset.size).ok_or(ZipError::Read)?;
    let (a, b) = tokio::join!(range(http, &asset.url, la, lb), range(http, &asset.url, sa, sb));
    let manifest = a.and_then(|c| zip_entry_data(&c, list)).filter(|m| !m.is_empty()).ok_or(ZipError::Read)?;
    let signature = b.and_then(|c| zip_entry_data(&c, sig)).unwrap_or_default();
    if !verify_signature_b64(github_pub, &manifest, String::from_utf8_lossy(&signature).trim()) {
        return Err(ZipError::Signature);
    }
    Ok((manifest, entries))
}

/// The version decision of `takeManifest` (never back; same version is up to date).
fn offer_from_manifest(manifest: &[u8], asset: &GithubZipAsset, installed: &str) -> UpdateStatus {
    let m = parse_manifest(manifest);
    let merged = merge_release_notes(&m.version, &m.notes, &m.history, installed);
    if !installed.is_empty() && compare_versions(&m.version, installed) != VersionRelation::Newer {
        return UpdateStatus::None {
            text: format!("Oviora güncel (sürüm {installed})."),
        };
    }
    UpdateStatus::Available {
        version: m.version,
        notes: merged.notes,
        notes_count: merged.count,
        pack_url: asset.url.clone(),
        pack_size: asset.size,
    }
}

/// For callers holding a reply already (tests).
pub fn status_from_signed_manifest(manifest: &[u8], signature_b64: &str, installed: &str) -> UpdateStatus {
    if !verify_signature_b64(GITHUB_PUBLISHER_PUB, manifest, signature_b64) {
        return UpdateStatus::Error {
            text: SIGNATURE_REJECTED_TEXT.to_string(),
        };
    }
    offer_from_manifest(
        manifest,
        &GithubZipAsset {
            url: String::new(),
            size: 0,
            version: None,
        },
        installed,
    )
}
