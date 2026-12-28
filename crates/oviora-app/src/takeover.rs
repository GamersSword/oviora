// The settings of the Qt Oviora this program was updated from. The Qt app keeps them in
// <runtime_local>\user-data-2.0.0 (preferences, subtitle settings, the picture settings of the last game, presets)
// and the PS5 stream settings in %LOCALAPPDATA%\Oviora\remoteplay\settings.ini; this app reads runtime_local itself.
// So at every start the files that are missing here, or that the Qt app has written since (going back to it and
// updating again), are copied. The Qt app's own files stay as they are.
use std::path::Path;
use std::time::SystemTime;

const QT_FOLDER: &str = "user-data-2.0.0";

/// Before anything reads the settings. `data`: runtime_local; `pairings`: the installed app's remoteplay folder
pub fn run(data: &Path, pairings: Option<&Path>) -> Vec<String> {
    let mut taken = Vec::new();
    copy_newer(&data.join(QT_FOLDER), data, &mut taken);
    if let Some(dir) = pairings {
        take(&dir.join("settings.ini"), &data.join("remoteplay").join("settings.ini"), &mut taken);
    }
    taken
}

fn copy_newer(from: &Path, to: &Path, taken: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(from) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        // The Qt app's own mark of its move from an older version
        if name.to_string_lossy().starts_with("migration-") {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => copy_newer(&e.path(), &to.join(&name), taken),
            Ok(t) if t.is_file() => take(&e.path(), &to.join(&name), taken),
            _ => {}
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn take(from: &Path, to: &Path, taken: &mut Vec<String>) {
    let Some(theirs) = modified(from) else { return };
    if modified(to).is_some_and(|ours| ours >= theirs) {
        return;
    }
    if let Some(dir) = to.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Beside it first: a stop halfway leaves the old file whole
    let temp = to.with_extension("aliniyor");
    let done = std::fs::copy(from, &temp).and_then(|_| std::fs::rename(&temp, to));
    match done {
        // Windows' copy keeps the time of the original, so the next start does not take it again
        Ok(()) => taken.push(to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        Err(_) => {
            let _ = std::fs::remove_file(&temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn settings_of_the_qt_app_are_taken_over_once() {
        let root = std::env::temp_dir().join(format!("oviora-takeover-{}", std::process::id()));
        let data = root.join("runtime_local");
        let qt = data.join(QT_FOLDER);
        let pairings = root.join("remoteplay");
        std::fs::create_dir_all(&qt).unwrap();
        std::fs::create_dir_all(&pairings).unwrap();
        std::fs::write(qt.join("qml-preferences.v1.json"), "qt").unwrap();
        std::fs::write(qt.join("chain-session.v1"), "zincir").unwrap();
        std::fs::write(qt.join("migration-from-1.4.4.v1"), "x").unwrap();
        std::fs::write(pairings.join("settings.ini"), "[Stream]").unwrap();
        // A file of the 15 December version: older than what the Qt app wrote since
        let old = data.join("qml-preferences.v1.json");
        std::fs::write(&old, "eski").unwrap();
        let f = std::fs::File::options().write(true).open(&old).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        drop(f);

        let mut names = run(&data, Some(&pairings));
        names.sort();
        assert_eq!(names, ["chain-session.v1", "qml-preferences.v1.json", "settings.ini"]);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "qt");
        assert_eq!(std::fs::read_to_string(data.join("remoteplay/settings.ini")).unwrap(), "[Stream]");
        assert!(!data.join("migration-from-1.4.4.v1").exists());

        // Changed here afterwards: stays, and nothing is taken twice
        std::fs::write(&old, "yeni").unwrap();
        assert!(run(&data, Some(&pairings)).is_empty());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "yeni");
        // The Qt app's files are still there
        assert_eq!(std::fs::read_to_string(qt.join("qml-preferences.v1.json")).unwrap(), "qt");
        let _ = std::fs::remove_dir_all(&root);
    }
}
