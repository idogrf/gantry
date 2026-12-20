//! The review comments of previewed files, one JSON file per previewed file.
//!
//! The GUI's daemon and Claude's `preview-mcp` process both write here, so every change takes an exclusive lock on
//! `<file>.lock`, reads, changes and replaces the file through a temp file.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use protocol::comments::{Comment, CommentState, NewComment};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Why a comment change failed.
#[derive(Debug)]
pub enum CommentError {
    /// Reading or writing the file failed.
    Io(io::Error),
    /// No comment has that id.
    NoSuchComment,
    /// The comment is not open, so it cannot be edited or deleted.
    NotOpen,
}

impl From<io::Error> for CommentError {
    fn from(err: io::Error) -> Self {
        CommentError::Io(err)
    }
}

/// What one file holds.
#[derive(Serialize, Deserialize)]
struct Stored {
    path: String,
    next_id: u64,
    comments: Vec<Comment>,
}

/// The comment files of one profile, in one folder.
pub struct CommentStore {
    dir: PathBuf,
}

impl CommentStore {
    /// A store keeping its files in `dir` (created on the first write).
    pub fn new(dir: PathBuf) -> Self {
        CommentStore { dir }
    }

    /// The file holding the comments of `path`: the first 16 hex characters of the sha256 of the path, then `.json`.
    pub fn file_for(&self, path: &Path) -> PathBuf {
        let digest = Sha256::digest(path.to_string_lossy().as_bytes());
        let name: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
        self.dir.join(format!("{name}.json"))
    }

    /// The comments of `path`, oldest first. A file never commented on has none.
    pub fn load(&self, path: &Path) -> io::Result<Vec<Comment>> {
        match fs::read(self.file_for(path)) {
            Ok(bytes) => Ok(serde_json::from_slice::<Stored>(&bytes).map_err(io::Error::other)?.comments),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    /// Add a comment to `path` as open, with the next id.
    pub fn add(&self, path: &Path, new: NewComment, now_ms: u64) -> io::Result<Comment> {
        self.change(path, |stored| {
            stored.next_id += 1;
            let comment = Comment {
                id: format!("c{}", stored.next_id),
                quote: new.quote,
                before: new.before,
                after: new.after,
                block: new.block,
                text: new.text,
                state: CommentState::Open,
                created_ms: now_ms,
                sent_ms: None,
                resolved_ms: None,
                note: None,
                session: None,
            };
            stored.comments.push(comment.clone());
            Ok(comment)
        })
    }

    /// Change the text of an open comment.
    pub fn edit(&self, path: &Path, id: &str, text: &str) -> Result<(), CommentError> {
        self.change(path, |stored| {
            let comment = find(stored, id)?;
            if comment.state != CommentState::Open {
                return Err(CommentError::NotOpen);
            }
            comment.text = text.to_string();
            Ok(())
        })
    }

    /// Mark the comments `ids` as sent to `session`. An id that is gone or already resolved is skipped.
    pub fn mark_sent(&self, path: &Path, ids: &[String], session: Option<&str>, now_ms: u64) -> io::Result<()> {
        self.change(path, |stored| {
            for comment in stored.comments.iter_mut().filter(|c| ids.contains(&c.id)) {
                if comment.state == CommentState::Resolved {
                    continue;
                }
                comment.state = CommentState::Sent;
                comment.sent_ms = Some(now_ms);
                comment.session = session.map(str::to_string);
            }
            Ok(())
        })
    }

    /// Resolve a comment with Claude's one-line `note`.
    pub fn resolve(&self, path: &Path, id: &str, note: &str, now_ms: u64) -> Result<Comment, CommentError> {
        self.change(path, |stored| {
            let comment = find(stored, id)?;
            comment.state = CommentState::Resolved;
            comment.resolved_ms = Some(now_ms);
            comment.note = Some(note.to_string());
            Ok(comment.clone())
        })
    }

    /// Make a comment open again, unsent. Claude's note stays until the next resolve.
    pub fn reopen(&self, path: &Path, id: &str) -> Result<(), CommentError> {
        self.change(path, |stored| {
            let comment = find(stored, id)?;
            comment.state = CommentState::Open;
            comment.sent_ms = None;
            comment.resolved_ms = None;
            comment.session = None;
            Ok(())
        })
    }

    /// Delete an open comment. The file goes with the last comment.
    pub fn delete(&self, path: &Path, id: &str) -> Result<(), CommentError> {
        self.change(path, |stored| {
            let index = stored.comments.iter().position(|c| c.id == id).ok_or(CommentError::NoSuchComment)?;
            if stored.comments[index].state != CommentState::Open {
                return Err(CommentError::NotOpen);
            }
            stored.comments.remove(index);
            Ok(())
        })
    }

    /// Run `edit` on the file of `path` under its lock, then write the result back (or remove the file when no
    /// comment is left). Nothing is written when `edit` fails.
    fn change<T, E: From<io::Error>>(
        &self,
        path: &Path,
        edit: impl FnOnce(&mut Stored) -> Result<T, E>,
    ) -> Result<T, E> {
        fs::create_dir_all(&self.dir)?;
        let file = self.file_for(path);
        let lock = File::options().create(true).write(true).truncate(false).open(file.with_extension("lock"))?;
        #[cfg(unix)]
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).map_err(io::Error::from)?;
        let mut stored = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Stored { path: path.to_string_lossy().into_owned(), next_id: 0, comments: Vec::new() }
            }
            Err(err) => return Err(err.into()),
        };
        let result = edit(&mut stored)?;
        if stored.comments.is_empty() {
            match fs::remove_file(&file) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        } else {
            let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
            temp.write_all(&serde_json::to_vec_pretty(&stored).map_err(io::Error::other)?)?;
            temp.persist(&file).map_err(|err| err.error)?;
        }
        drop(lock);
        Ok(result)
    }
}

fn find<'a>(stored: &'a mut Stored, id: &str) -> Result<&'a mut Comment, CommentError> {
    stored.comments.iter_mut().find(|c| c.id == id).ok_or(CommentError::NoSuchComment)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(text: &str) -> NewComment {
        NewComment { quote: "q".into(), before: "b".into(), after: "a".into(), block: 2, text: text.into() }
    }

    fn store() -> (tempfile::TempDir, CommentStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = CommentStore::new(dir.path().join("comments"));
        (dir, store)
    }

    const FILE: &str = "/p/a.md";

    #[test]
    fn add_assigns_ids_in_order() {
        let (_dir, store) = store();
        let first = store.add(Path::new(FILE), new("one"), 10).unwrap();
        let second = store.add(Path::new(FILE), new("two"), 20).unwrap();
        assert_eq!((first.id.as_str(), second.id.as_str()), ("c1", "c2"));
        assert_eq!(first.state, CommentState::Open);
        assert_eq!(store.load(Path::new(FILE)).unwrap(), vec![first, second]);
    }

    #[test]
    fn missing_file_loads_empty() {
        let (_dir, store) = store();
        assert!(store.load(Path::new(FILE)).unwrap().is_empty());
    }

    #[test]
    fn delete_only_open() {
        let (_dir, store) = store();
        let path = Path::new(FILE);
        store.add(path, new("one"), 1).unwrap();
        store.add(path, new("two"), 1).unwrap();
        store.mark_sent(path, &["c1".to_string()], Some("s"), 2).unwrap();
        assert!(matches!(store.delete(path, "c1"), Err(CommentError::NotOpen)));
        assert!(matches!(store.delete(path, "c9"), Err(CommentError::NoSuchComment)));
        store.delete(path, "c2").unwrap();
        assert_eq!(store.load(path).unwrap().len(), 1);
    }

    #[test]
    fn resolve_sets_note_and_time() {
        let (_dir, store) = store();
        let path = Path::new(FILE);
        store.add(path, new("one"), 1).unwrap();
        let resolved = store.resolve(path, "c1", "done", 99).unwrap();
        assert_eq!(resolved.state, CommentState::Resolved);
        assert_eq!(resolved.note.as_deref(), Some("done"));
        assert_eq!(resolved.resolved_ms, Some(99));
        assert!(matches!(store.resolve(path, "c5", "x", 1), Err(CommentError::NoSuchComment)));
    }

    #[test]
    fn reopen_keeps_note_and_returns_to_open() {
        let (_dir, store) = store();
        let path = Path::new(FILE);
        store.add(path, new("one"), 1).unwrap();
        store.mark_sent(path, &["c1".to_string()], Some("s"), 2).unwrap();
        store.resolve(path, "c1", "done", 3).unwrap();
        store.reopen(path, "c1").unwrap();
        let comment = store.load(path).unwrap().remove(0);
        assert_eq!(comment.state, CommentState::Open);
        assert_eq!(comment.note.as_deref(), Some("done"));
        assert_eq!((comment.sent_ms, comment.resolved_ms, comment.session), (None, None, None));
        store.edit(path, "c1", "better").unwrap();
        store.mark_sent(path, &["c1".to_string()], Some("t"), 4).unwrap();
        let comment = store.load(path).unwrap().remove(0);
        assert_eq!((comment.text.as_str(), comment.state), ("better", CommentState::Sent));
        assert!(matches!(store.edit(path, "c1", "no"), Err(CommentError::NotOpen)));
    }

    #[test]
    fn last_delete_removes_the_file() {
        let (_dir, store) = store();
        let path = Path::new(FILE);
        store.add(path, new("one"), 1).unwrap();
        assert!(store.file_for(path).exists());
        store.delete(path, "c1").unwrap();
        assert!(!store.file_for(path).exists());
        assert!(store.load(path).unwrap().is_empty());
    }

    #[test]
    fn two_stores_writing_at_once_lose_nothing() {
        let (dir, store) = store();
        let other = CommentStore::new(dir.path().join("comments"));
        std::thread::scope(|scope| {
            for store in [&store, &other] {
                scope.spawn(move || {
                    for n in 0..50 {
                        store.add(Path::new(FILE), new(&n.to_string()), 1).unwrap();
                    }
                });
            }
        });
        let comments = store.load(Path::new(FILE)).unwrap();
        assert_eq!(comments.len(), 100);
        let mut ids: Vec<_> = comments.iter().map(|c| c.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 100);
    }

    #[test]
    fn tilde_and_absolute_share_a_file() {
        let (_dir, store) = store();
        // The caller resolves `~` first, so the same resolved path always maps to the same file.
        assert_eq!(store.file_for(Path::new("/home/u/a.md")), store.file_for(Path::new("/home/u/a.md")));
        assert_ne!(store.file_for(Path::new("/home/u/a.md")), store.file_for(Path::new("/home/u/b.md")));
        let name = store.file_for(Path::new("/home/u/a.md"));
        let name = name.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 16 + ".json".len());
    }
}
