//! What Sony's sign-in page needs on this computer, brought there without a question to the user: the loader (a
//! copy is inside the program) and Microsoft's web component (WebView2 runtime). The component is fetched only when
//! the page is wanted and missing: Microsoft's own small installer, over HTTPS, into a new empty folder; it runs only
//! when its Authenticode signature is good and Microsoft's, silently and without asking for administrator rights.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const INSTALLER_URL: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
const INSTALLER_NAME: &str = "MicrosoftEdgeWebview2Setup.exe";
const TEMP_PREFIX: &str = "oviora-giris-";
/// The small installer is about 2 MB
const INSTALLER_MAX: usize = 32 * 1024 * 1024;
const INSTALL_LIMIT: Duration = Duration::from_secs(5 * 60);

/// third_party/webview2/x64/WebView2Loader.dll, for an installation without the file beside the program
static LOADER_DLL: &[u8] = include_bytes!("../../../../third_party/webview2/x64/WebView2Loader.dll");

/// The built-in loader as a file in `dir`: written when missing or different
pub fn loader_file(dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join("WebView2Loader.dll");
    if std::fs::read(&path).is_ok_and(|b| b == LOADER_DLL) {
        return Ok(path);
    }
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!("WebView2Loader.{}.tmp", std::process::id()));
    std::fs::write(&temp, LOADER_DLL)?;
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    Ok(path)
}

/// Fetches, checks and runs the installer. The caller looks for the component afterwards: that is the answer that counts.
pub async fn install() -> Result<(), String> {
    remove_leftovers();
    let dir = new_folder().map_err(|e| format!("temp folder: {e}"))?;
    let result = install_in(&dir).await;
    // Windows may hold the program for a moment after it ended
    for _ in 0..10 {
        if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    result
}

async fn install_in(dir: &Path) -> Result<(), String> {
    let bytes = download().await?;
    let path = dir.join(INSTALLER_NAME);
    let held = write_and_hold(&path, &bytes).map_err(|e| format!("write: {e}"))?;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // `held` keeps others from changing the file between the check and the end of the run
        let _held = held;
        if !signed_by_microsoft(&path) {
            return Err("the installer is not signed by Microsoft".to_string());
        }
        run(&path, &dir)
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn download() -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let mut reply = client.get(INSTALLER_URL).send().await.and_then(|r| r.error_for_status()).map_err(|e| format!("download: {e}"))?;
    let mut out = Vec::new();
    while let Some(part) = reply.chunk().await.map_err(|e| format!("download: {e}"))? {
        out.extend_from_slice(&part);
        if out.len() > INSTALLER_MAX {
            return Err("download: too large".into());
        }
    }
    Ok(out)
}

/// A folder of our own that did not exist before
fn new_folder() -> std::io::Result<PathBuf> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("{TEMP_PREFIX}{}-{nanos}", std::process::id()));
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

/// Folders of a run that was cut off (the program closed meanwhile)
fn remove_leftovers() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > Duration::from_secs(3600));
        if old && e.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Writes the file and opens it again so that others can only read it
fn write_and_hold(path: &Path, bytes: &[u8]) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)?;
    // Changed between the two: not what was downloaded
    if std::fs::read(path)? != bytes {
        return Err(std::io::Error::other("the file changed"));
    }
    Ok(held)
}

fn run(path: &Path, dir: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = std::process::Command::new(path)
        .args(["/silent", "/install"])
        .current_dir(dir)
        // For this user only: never the administrator question
        .env("__COMPAT_LAYER", "RunAsInvoker")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("start: {e}"))?;
    let until = Instant::now() + INSTALL_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(code)) if code.success() => return Ok(()),
            Ok(Some(code)) => return Err(format!("the installer ended with {code}")),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(250)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the installer took too long".into());
            }
            Err(e) => return Err(format!("wait: {e}")),
        }
    }
}

/// A good Authenticode signature whose signer is Microsoft Corporation
pub fn signed_by_microsoft(path: &Path) -> bool {
    signer_of(path).as_deref() == Some("Microsoft Corporation")
}

/// The organisation that signed the file; `None` without a signature Windows accepts
fn signer_of(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CertGetNameStringW};
    use windows_sys::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
        WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
        WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide.as_ptr(),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // No window to ask in
    let nobody = -1isize as *mut std::ffi::c_void;
    // SAFETY: `wide`, `file` and `data` outlive both calls; the provider data is read only between VERIFY and CLOSE.
    unsafe {
        let trusted = WinVerifyTrust(nobody, &mut action, (&raw mut data).cast()) == 0;
        let mut signer = None;
        if trusted {
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            let first = if provider.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
            let cert = if first.is_null() { std::ptr::null_mut() } else { WTHelperGetProvCertFromChain(first, 0) };
            if !cert.is_null() && !(*cert).pCert.is_null() {
                let mut name = [0u16; 256];
                // szOID_ORGANIZATION_NAME
                let organisation = c"2.5.4.10";
                let n = CertGetNameStringW((*cert).pCert, CERT_NAME_ATTR_TYPE, 0, organisation.as_ptr().cast(), name.as_mut_ptr(), name.len() as u32);
                if n > 1 {
                    signer = Some(String::from_utf16_lossy(&name[..n as usize - 1]));
                }
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(nobody, &mut action, (&raw mut data).cast());
        signer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_microsoft_signature_is_accepted() {
        // The loader itself is a file Microsoft signed
        let dir = std::env::temp_dir().join(format!("oviora-imza-test-{}", std::process::id()));
        let good = loader_file(&dir).unwrap();
        assert!(signed_by_microsoft(&good), "{:?}", signer_of(&good));
        // One changed byte in the middle breaks the signature
        let mut bytes = LOADER_DLL.to_vec();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 1;
        let broken = dir.join("bozuk.dll");
        std::fs::write(&broken, bytes).unwrap();
        assert!(!signed_by_microsoft(&broken));
        // Our own test program has no signature, a missing file neither
        assert!(!signed_by_microsoft(&std::env::current_exe().unwrap()));
        assert!(!signed_by_microsoft(&dir.join("yok.exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_built_in_loader_is_written_once_and_repaired() {
        let dir = std::env::temp_dir().join(format!("oviora-yukleyici-test-{}", std::process::id()));
        let path = loader_file(&dir).unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(loader_file(&dir).unwrap(), path);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
        std::fs::write(&path, b"yarim").unwrap();
        loader_file(&dir).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), LOADER_DLL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_installer_cannot_be_changed() {
        let dir = new_folder().unwrap();
        let path = dir.join(INSTALLER_NAME);
        let held = write_and_hold(&path, b"deneme").unwrap();
        assert!(std::fs::write(&path, b"baska").is_err());
        assert!(std::fs::remove_file(&path).is_err());
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
