//! A directory beside the install root that holds an update until it goes into
//! place.
//!
//! It is on the install root's file system, so putting the update in place is
//! a rename. An update may wait there for as long as the app runs, and a crash
//! in that time leaves a whole copy of the app behind. So the process that
//! makes the directory locks a file in it, and the system releases that lock
//! when the process ends, however it ends. [`remove_abandoned`] deletes the
//! directories nobody holds a lock on, and leaves alone the update that another
//! running copy of the app has staged.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use fs4::FileExt;

use crate::error::{Error, Result};
use crate::staging;

const LOCK: &str = "lock";
/// Added to the directory's name for the app that an update replaces. Both
/// apps are in one parent directory when they change places: moving a
/// directory to another parent needs write permission on the directory itself,
/// which the user may not have on an app that someone else installed.
const REPLACED: &str = ".old";

/// The directory, deleted with everything in it on drop.
#[derive(Debug)]
pub(crate) struct StageDir {
    path: PathBuf,
    /// Open, and locked where the file system supports it, until drop.
    lock: Option<File>,
}

impl StageDir {
    /// Create one beside `install_root`, after deleting abandoned ones there.
    pub(super) fn beside(install_root: &Path) -> Result<Self> {
        remove_abandoned(install_root);
        let (parent, prefix) = parent_and_prefix(install_root)
            .ok_or_else(|| Error::Install("install root has no parent or file name".into()))?;
        let mut dir = Self {
            path: staging::private_dir(parent, &prefix)?,
            lock: None,
        };
        let lock = File::create_new(dir.path.join(LOCK))?;
        if let Err(e) = FileExt::try_lock(&lock) {
            // `remove_abandoned` cannot lock it either, so it stays safe.
            tracing::debug!(path = %dir.path.display(), error = %e, "could not lock the staged update");
        }
        dir.lock = Some(lock);
        Ok(dir)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Move the directory `new`, which is in this one, to `root`, and delete
    /// the directory it replaces. The two change places in one step, so there is
    /// a whole app at `root` at every moment, also when the process is killed.
    /// A file system that cannot do this gets two renames, and `root` is put
    /// back when the second one fails.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn swap_in(self, new: &Path, root: &Path) -> Result<()> {
        let mut old = self.path.clone().into_os_string();
        old.push(REPLACED);
        let old = PathBuf::from(old);
        let replaces = root.exists();
        if replaces && exchange(new, &old, root)? {
            if let Err(e) = fs::remove_dir_all(&old) {
                tracing::warn!(path = %old.display(), error = %e, "could not remove the previous app");
            }
            return Ok(());
        }
        if replaces {
            fs::rename(root, &old)
                .map_err(|e| Error::install_io("could not move the current app aside", &e))?;
        }
        if let Err(e) = fs::rename(new, root) {
            if replaces {
                if let Err(e) = fs::rename(&old, root) {
                    tracing::error!(path = %old.display(), error = %e, "could not move the current app back");
                }
            }
            return Err(Error::install_io(
                "could not move the new app into place",
                &e,
            ));
        }
        if replaces {
            if let Err(e) = fs::remove_dir_all(&old) {
                tracing::warn!(path = %old.display(), error = %e, "could not remove the previous app");
            }
        }
        Ok(())
    }
}

/// Move `new` to `beside`, a free name in the parent of `root`, and let it and
/// `root` change places in one step. Returns `false`, with everything back
/// where it was, when the file system does not do that.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn exchange(new: &Path, beside: &Path, root: &Path) -> Result<bool> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    let failed = |e| Error::install_io("could not move the new app into place", &e);
    fs::rename(new, beside).map_err(failed)?;
    // Every error leads to the two renames, which then report what is wrong.
    if renameat_with(CWD, beside, CWD, root, RenameFlags::EXCHANGE).is_ok() {
        return Ok(true);
    }
    fs::rename(beside, new).map_err(failed)?;
    Ok(false)
}

impl Drop for StageDir {
    fn drop(&mut self) {
        // Windows cannot delete a directory while a file in it is open.
        self.lock = None;
        if let Err(e) = fs::remove_dir_all(&self.path) {
            tracing::debug!(path = %self.path.display(), error = %e, "could not remove the staged update");
        }
    }
}

/// Delete the directories that processes which ended without cleaning up left
/// beside `install_root`.
pub(super) fn remove_abandoned(install_root: &Path) {
    let Some((parent, prefix)) = parent_and_prefix(install_root) else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let stage = name.strip_suffix(REPLACED).unwrap_or(name);
        if staging::is_private_dir_name(stage, &prefix) && is_abandoned(&parent.join(stage)) {
            if let Err(e) = fs::remove_dir_all(entry.path()) {
                tracing::debug!(path = %entry.path().display(), error = %e, "could not remove an abandoned update");
            }
        }
    }
}

/// Whether no process holds `stage`. One without a lock file may be about to
/// get it, so it is not abandoned.
fn is_abandoned(stage: &Path) -> bool {
    if !stage.exists() {
        return true;
    }
    File::open(stage.join(LOCK)).is_ok_and(|lock| FileExt::try_lock(&lock).is_ok())
}

/// Where the directories for `install_root` go, and what their names start
/// with.
fn parent_and_prefix(install_root: &Path) -> Option<(&Path, String)> {
    let name = install_root.file_name()?.to_string_lossy();
    Some((
        install_root.parent()?,
        format!(".gpui-updater-stage-{name}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// What a process that crashed with a staged update leaves behind.
    fn crash(mut stage: StageDir) -> PathBuf {
        stage.lock = None;
        let path = stage.path().to_path_buf();
        std::mem::forget(stage);
        path
    }

    #[test]
    fn removes_only_what_no_process_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("App");
        let held = StageDir::beside(&root).unwrap();
        // Another app's, whose name starts with this one's.
        let other = crash(StageDir::beside(&dir.path().join("App-2")).unwrap());
        let abandoned = crash(StageDir::beside(&root).unwrap());
        fs::create_dir(abandoned.join("payload")).unwrap();
        let mut replaced = abandoned.clone().into_os_string();
        replaced.push(REPLACED);
        fs::create_dir(&replaced).unwrap();
        fs::create_dir(dir.path().join(".gpui-updater-stage-App-notes")).unwrap();

        remove_abandoned(&root);

        let mut left = vec![
            ".gpui-updater-stage-App-notes".to_string(),
            held.path().file_name().unwrap().to_str().unwrap().into(),
            other.file_name().unwrap().to_str().unwrap().into(),
        ];
        left.sort();
        assert_eq!(names(dir.path()), left);
    }

    #[test]
    fn is_deleted_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let stage = StageDir::beside(&dir.path().join("App")).unwrap();
        fs::write(stage.path().join("new"), b"new").unwrap();
        drop(stage);
        assert_eq!(names(dir.path()), Vec::<String>::new());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn an_app_is_in_place_at_every_moment_of_a_swap() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("App");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("app"), b"0").unwrap();
        let done = AtomicBool::new(false);
        let missing = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let mut missing = 0;
                while !done.load(Ordering::Relaxed) {
                    missing += u32::from(!root.exists());
                }
                missing
            });
            for n in 1..=200 {
                let stage = StageDir::beside(&root).unwrap();
                let new = stage.path().join("new");
                fs::create_dir(&new).unwrap();
                fs::write(new.join("app"), n.to_string()).unwrap();
                stage.swap_in(&new, &root).unwrap();
                assert_eq!(fs::read_to_string(root.join("app")).unwrap(), n.to_string());
            }
            done.store(true, Ordering::Relaxed);
            watcher.join().unwrap()
        });
        assert_eq!(missing, 0, "there was no app at times");
        assert_eq!(names(dir.path()), ["App"]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_failed_swap_puts_the_app_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("App");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("app"), b"old").unwrap();
        let stage = StageDir::beside(&root).unwrap();
        let missing = stage.path().join("new");
        assert!(stage.swap_in(&missing, &root).is_err());
        assert_eq!(fs::read(root.join("app")).unwrap(), b"old");
        assert_eq!(names(dir.path()), ["App"]);
    }
}
