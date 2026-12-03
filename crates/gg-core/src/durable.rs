//! Crash-durable filesystem helpers.
//!
//! An atomic rename or a synced file is not enough on its own to survive a
//! power failure: the directory entry that names the new file, directory, or
//! removal lives in the parent directory, which must be synced too. These
//! helpers perform that parent-directory sync at every boundary and report
//! post-replacement sync failures explicitly so callers can keep in-memory
//! state aligned with what is already visible on disk.
//!
//! Every helper takes a directory-sync callback so tests can inject
//! deterministic faults at each boundary. Production callers pass
//! [`sync_dir`].

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// Reads only `schema_version` from a JSON state file, ignoring every other
/// field, so a writer can refuse to replace a file a newer gg wrote.
#[derive(serde::Deserialize)]
pub(crate) struct SchemaProbe {
    #[serde(default)]
    pub(crate) schema_version: u32,
}

/// The schema version of the JSON file at `path`: `None` when it is absent or
/// unparsable (an unparsable file is not evidence of a newer writer).
pub(crate) fn on_disk_schema_version(path: &Path) -> io::Result<Option<u32>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice::<SchemaProbe>(&bytes)
            .ok()
            .map(|probe| probe.schema_version)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Outcome of an atomic replacement or removal whose directory entry changed.
#[derive(Debug)]
pub(crate) enum ReplaceOutcome {
    /// The entry change landed and its parent directory was synced.
    Durable,
    /// The entry change already landed (rename or removal is visible), but
    /// syncing the parent directory failed, so it may not survive a crash.
    ReplacedButDirectorySyncFailed(io::Error),
}

/// Sync a directory so entry creations, renames, and removals inside it are
/// durable. Directory handles cannot be synced on non-Unix platforms, where
/// this is a no-op.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Create `dir` and any missing ancestors, syncing the parent directory after
/// each entry this call creates.
///
/// If syncing a parent fails, the just-created (still empty) directory is
/// removed on a best-effort basis so a retry recreates it and repeats the
/// sync instead of silently treating a non-durable entry as established.
pub(crate) fn create_dir_all_durable(
    dir: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let parent = dir.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        create_dir_all_durable(parent, sync)?;
    }
    match fs::create_dir(dir) {
        Ok(()) => {
            if let Some(parent) = parent {
                if let Err(error) = sync(parent) {
                    let _ = fs::remove_dir(dir);
                    return Err(error);
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Atomically replace `path` with `contents` via a synced same-directory
/// temporary file, then sync the parent directory.
///
/// Errors before the rename leave `path` untouched. A sync failure after the
/// rename is reported as [`ReplaceOutcome::ReplacedButDirectorySyncFailed`].
pub(crate) fn replace_file_durable(
    path: &Path,
    tmp: &Path,
    contents: &[u8],
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<ReplaceOutcome> {
    {
        let mut f = File::create(tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    fs::rename(tmp, path)?;
    Ok(sync_parent_outcome(path, sync))
}

/// Remove `path` and sync its parent directory.
///
/// A missing file still syncs the parent (when it exists) so a removal whose
/// earlier sync failed becomes durable on retry. A sync failure after the
/// removal is reported as [`ReplaceOutcome::ReplacedButDirectorySyncFailed`].
pub(crate) fn remove_file_durable(
    path: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<ReplaceOutcome> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !path.parent().is_some_and(Path::is_dir) {
                return Ok(ReplaceOutcome::Durable);
            }
        }
        Err(error) => return Err(error),
    }
    Ok(sync_parent_outcome(path, sync))
}

fn sync_parent_outcome(
    path: &Path,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> ReplaceOutcome {
    match path.parent().map(&mut *sync).transpose() {
        Ok(_) => ReplaceOutcome::Durable,
        Err(error) => ReplaceOutcome::ReplacedButDirectorySyncFailed(error),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::cell::RefCell;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    /// Deterministic directory-sync fault injector. Records every synced
    /// directory and fails syncs of `fail_on` directories.
    #[derive(Clone, Default)]
    pub(crate) struct SyncRecorder {
        pub(crate) synced: Rc<RefCell<Vec<PathBuf>>>,
        pub(crate) fail_on: Vec<PathBuf>,
    }

    impl SyncRecorder {
        pub(crate) fn failing_on(paths: &[&Path]) -> Self {
            Self {
                synced: Rc::default(),
                fail_on: paths.iter().map(|p| p.to_path_buf()).collect(),
            }
        }

        pub(crate) fn sync(&self, path: &Path) -> io::Result<()> {
            self.synced.borrow_mut().push(path.to_path_buf());
            if self.fail_on.iter().any(|p| p == path) {
                Err(io::Error::other(format!(
                    "injected directory sync failure: {}",
                    path.display()
                )))
            } else {
                Ok(())
            }
        }

        pub(crate) fn synced(&self) -> Vec<PathBuf> {
            self.synced.borrow().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::SyncRecorder;
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn creating_directories_syncs_each_new_entrys_parent() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let leaf = root.join("a").join("b");
        let recorder = SyncRecorder::default();

        create_dir_all_durable(&leaf, &mut |p| recorder.sync(p)).unwrap();

        assert!(leaf.is_dir());
        assert_eq!(recorder.synced(), vec![root.to_path_buf(), root.join("a")]);
    }

    #[test]
    fn existing_directory_needs_no_sync() {
        let temp = TempDir::new().unwrap();
        let recorder = SyncRecorder::default();

        create_dir_all_durable(temp.path(), &mut |p| recorder.sync(p)).unwrap();

        assert!(recorder.synced().is_empty());
    }

    #[test]
    fn failed_parent_sync_removes_new_directory_so_retry_resyncs() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let dir = root.join("gg");
        let failing = SyncRecorder::failing_on(&[root]);

        let error = create_dir_all_durable(&dir, &mut |p| failing.sync(p)).unwrap_err();
        assert!(error.to_string().contains("injected"));
        assert!(!dir.exists());

        let recorder = SyncRecorder::default();
        create_dir_all_durable(&dir, &mut |p| recorder.sync(p)).unwrap();
        assert!(dir.is_dir());
        assert_eq!(recorder.synced(), vec![root.to_path_buf()]);
    }

    #[test]
    fn replace_reports_post_rename_sync_failure() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("file.json");
        let tmp = temp.path().join("file.json.tmp");
        let failing = SyncRecorder::failing_on(&[temp.path()]);

        let outcome = replace_file_durable(&path, &tmp, b"new", &mut |p| failing.sync(p)).unwrap();

        assert!(matches!(
            outcome,
            ReplaceOutcome::ReplacedButDirectorySyncFailed(_)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
    }

    #[test]
    fn remove_syncs_parent_and_reports_post_removal_failure() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("marker.json");
        fs::write(&path, b"x").unwrap();

        let recorder = SyncRecorder::default();
        let outcome = remove_file_durable(&path, &mut |p| recorder.sync(p)).unwrap();
        assert!(matches!(outcome, ReplaceOutcome::Durable));
        assert_eq!(recorder.synced(), vec![temp.path().to_path_buf()]);

        fs::write(&path, b"x").unwrap();
        let failing = SyncRecorder::failing_on(&[temp.path()]);
        let outcome = remove_file_durable(&path, &mut |p| failing.sync(p)).unwrap();
        assert!(matches!(
            outcome,
            ReplaceOutcome::ReplacedButDirectorySyncFailed(_)
        ));
        assert!(!path.exists());
    }

    #[test]
    fn removing_missing_file_resyncs_existing_parent() {
        let temp = TempDir::new().unwrap();
        let recorder = SyncRecorder::default();

        let outcome =
            remove_file_durable(&temp.path().join("absent"), &mut |p| recorder.sync(p)).unwrap();

        assert!(matches!(outcome, ReplaceOutcome::Durable));
        assert_eq!(recorder.synced(), vec![temp.path().to_path_buf()]);
    }
}
