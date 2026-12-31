//! Change notifications for a config directory's `projects/` and `sessions/`.

use std::path::{Path, PathBuf};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// The folders of a config dir that hold sessions.
const DIRS: [&str; 2] = ["projects", "sessions"];

/// The change notifications of one config dir. Dropping it stops them.
pub struct ConfigWatcher {
    watcher: RecommendedWatcher,
    config: PathBuf,
    /// What is watched now: the config dir itself and those of its `DIRS` that exist.
    watched: Vec<PathBuf>,
}

impl ConfigWatcher {
    /// Watch what appeared since the last call (a new config dir has no `sessions/` before its first Claude) and
    /// forget what is gone. A folder that appears notifies, so calling this before each scan misses nothing.
    pub fn refresh(&mut self) -> notify::Result<()> {
        self.watched.retain(|path| path.is_dir());
        let config = (self.config.clone(), RecursiveMode::NonRecursive);
        let dirs = DIRS.map(|dir| (self.config.join(dir), RecursiveMode::Recursive));
        for (path, mode) in std::iter::once(config).chain(dirs) {
            if path.is_dir() && !self.watched.contains(&path) {
                match self.watcher.watch(&path, mode) {
                    Ok(()) => self.watched.push(path),
                    // Removed meanwhile: watched again once it is back.
                    Err(_) if !path.is_dir() => {}
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }
}

/// Call `on_change` whenever `config/projects`, `config/sessions` or something under them is created, modified or
/// removed (reads do not count). Folders that do not exist yet are watched from the first `refresh` after they appear.
pub fn watch(config: &Path, on_change: impl Fn() + Send + 'static) -> notify::Result<ConfigWatcher> {
    // macOS reports real paths, also for a config dir reached through a symlink.
    let roots = [config.to_path_buf(), config.canonicalize().unwrap_or_else(|_| config.to_path_buf())];
    let ours = move |path: &PathBuf| roots.iter().any(|root| DIRS.iter().any(|dir| path.starts_with(root.join(dir))));
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Only real changes: inotify also reports opens and reads, and the index's own scan reads
        // every watched file, so counting those would make every scan trigger the next one.
        if event.is_ok_and(|event| {
            matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_))
                && event.paths.iter().any(&ours)
        }) {
            on_change();
        }
    })?;
    let mut watcher = ConfigWatcher { watcher, config: config.to_path_buf(), watched: Vec::new() };
    watcher.refresh()?;
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn writing_a_transcript_notifies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("projects/-a")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _watcher = watch(dir.path(), move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::write(dir.path().join("projects/-a/s.jsonl"), "{}\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("no change notification");
    }

    // Windows reports reads as changes (not handled yet).
    #[cfg(not(windows))]
    #[test]
    fn reading_does_not_notify() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("projects/-a")).unwrap();
        std::fs::write(dir.path().join("projects/-a/s.jsonl"), "{}\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _watcher = watch(dir.path(), move || {
            let _ = tx.send(());
        })
        .unwrap();
        // What a scan does: list folders, stat and read transcripts.
        for entry in std::fs::read_dir(dir.path().join("projects/-a")).unwrap().flatten() {
            let _ = entry.metadata();
            let _ = std::fs::read(entry.path());
        }
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "a read-only scan woke the index");
    }

    #[test]
    fn a_folder_that_appears_later_is_watched() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = watch(dir.path(), move || {
            let _ = tx.send(());
        })
        .unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("the new folder did not notify");
        watcher.refresh().unwrap();
        while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
        std::fs::write(sessions.join("1.json"), "{}").unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("a file in the new folder did not notify");
    }

    // Claude writes other files in its config dir all the time (its history, its settings).
    #[test]
    fn other_files_in_the_config_dir_do_not_notify() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _watcher = watch(dir.path(), move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::write(dir.path().join("history.jsonl"), "{}\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "an unrelated file woke the index");
    }

    #[test]
    fn a_config_dir_without_subdirectories_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(watch(dir.path(), || {}).is_ok());
    }
}
