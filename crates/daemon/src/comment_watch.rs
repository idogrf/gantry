//! Watching the comment files of the files the GUI shows, so a change from Claude's tools (or another writer)
//! reaches the GUI.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use protocol::comments::Comment;

use crate::comments::CommentStore;

/// The path of a commented file as the daemon reads it: `~` expanded to `home`.
pub fn comment_path(path: &str, home: Option<&Path>) -> PathBuf {
    app_core::settings::expand_home(Path::new(path), home)
}

/// What a comment file looked like at the last tick: `None` = no file.
type Seen = Option<(SystemTime, u64)>;

/// The last seen modification time and length of each watched path's comment file.
#[derive(Debug, Default)]
pub struct CommentWatch {
    seen: HashMap<String, Seen>,
}

impl CommentWatch {
    /// The comments of every path in `paths` (as the GUI wrote them) that is new to the watch or whose comment file
    /// changed since the last call. Paths no longer watched are dropped.
    pub fn tick(&mut self, store: &CommentStore, paths: &HashSet<String>) -> Vec<(String, Vec<Comment>)> {
        self.seen.retain(|path, _| paths.contains(path));
        let home = std::env::home_dir();
        let mut changes = Vec::new();
        for path in paths {
            let file = comment_path(path, home.as_deref());
            // Read before loading: a write between the two is seen again at the next tick.
            let now = std::fs::metadata(store.file_for(&file))
                .ok()
                .map(|meta| (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len()));
            if self.seen.get(path) == Some(&now) {
                continue;
            }
            match store.load(&file) {
                Ok(comments) => {
                    self.seen.insert(path.clone(), now);
                    changes.push((path.clone(), comments));
                }
                Err(err) => tracing::debug!("could not read the comments of {path}: {err}"),
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::comments::NewComment;

    fn new_comment(text: &str) -> NewComment {
        NewComment { quote: "q".into(), before: String::new(), after: String::new(), block: 0, text: text.into() }
    }

    #[test]
    fn a_new_path_is_reported_once_then_only_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = CommentStore::new(dir.path().join("comments"));
        let paths: HashSet<String> = ["/w/plan.md".to_string()].into();
        let mut watch = CommentWatch::default();
        assert_eq!(watch.tick(&store, &paths), vec![("/w/plan.md".to_string(), Vec::new())]);
        assert!(watch.tick(&store, &paths).is_empty());
        let added = store.add(Path::new("/w/plan.md"), new_comment("why"), 1).unwrap();
        assert_eq!(watch.tick(&store, &paths), vec![("/w/plan.md".to_string(), vec![added.clone()])]);
        assert!(watch.tick(&store, &paths).is_empty());
        store.delete(Path::new("/w/plan.md"), &added.id).unwrap();
        assert_eq!(watch.tick(&store, &paths), vec![("/w/plan.md".to_string(), Vec::new())]);
    }

    #[test]
    fn a_path_watched_again_is_reported_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = CommentStore::new(dir.path().join("comments"));
        let paths: HashSet<String> = ["/w/plan.md".to_string()].into();
        let mut watch = CommentWatch::default();
        watch.tick(&store, &paths);
        watch.tick(&store, &HashSet::new());
        assert_eq!(watch.tick(&store, &paths).len(), 1);
    }

    #[test]
    fn a_tilde_path_reads_the_home_files_comments() {
        let Some(home) = std::env::home_dir() else { return };
        let dir = tempfile::tempdir().unwrap();
        let store = CommentStore::new(dir.path().join("comments"));
        let added = store.add(&home.join("plan.md"), new_comment("why"), 1).unwrap();
        let paths: HashSet<String> = ["~/plan.md".to_string()].into();
        assert_eq!(CommentWatch::default().tick(&store, &paths), vec![("~/plan.md".to_string(), vec![added])]);
    }
}
