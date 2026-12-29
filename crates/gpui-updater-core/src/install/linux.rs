//! Linux install strategies, chosen by what the install root is:
//!
//! - **An executable file**: extract the `.tar.gz` and replace that file.
//! - **An `AppImage`** (the artifact ends `.AppImage`): replace the file with
//!   the new `AppImage`. [`current_install_root`](super::current_install_root)
//!   returns the `AppImage` file, not the executable inside its read-only
//!   mount.
//! - **A directory**, such as an `app.app/` that holds `bin/` and `lib/`:
//!   extract the `.tar.gz` and replace the whole directory.
//!
//! Each strategy stages next to the install root, on the same file system, so
//! the final rename is atomic (see [`StageDir`]). Linux lets a running
//! process's executable and libraries be renamed or removed: the process keeps
//! the old inodes.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::stage_dir::StageDir;
use super::{InstallOptions, Installed};
use crate::error::{Error, Result};

/// An update ready to go into place with a rename.
#[derive(Debug)]
pub(crate) struct Staged {
    dir: StageDir,
    /// The new executable or app directory, in `dir`.
    new: PathBuf,
    /// What `new` replaces.
    root: PathBuf,
    restart_path: Option<PathBuf>,
}

impl Staged {
    pub(crate) fn finish_on_quit(self) -> Result<()> {
        self.finish().map(drop)
    }

    pub(crate) fn finish(self) -> Result<Installed> {
        if self.new.is_dir() {
            self.dir.swap_in(&self.new, &self.root)?;
        } else {
            // Replacing a running executable by rename is permitted on Linux
            // (the old inode stays live for the running process).
            fs::rename(&self.new, &self.root)
                .map_err(|e| Error::install_io("could not replace binary", &e))?;
        }
        Ok(Installed {
            restart_path: self.restart_path,
        })
    }
}

pub(crate) fn stage(
    artifact: &Path,
    install_root: &Path,
    _options: &InstallOptions,
) -> Result<Staged> {
    if install_root.is_dir() {
        let running = std::env::current_exe().ok();
        return stage_directory(artifact, install_root, running.as_deref());
    }
    let name = file_name(install_root)?;
    let dir = StageDir::beside(install_root)?;
    let binary = if is_appimage(artifact) {
        artifact.to_path_buf()
    } else if artifact.is_dir() {
        // A payload that is already unpacked, such as a binary the engine
        // rebuilt from a delta. Treat it like an extracted archive.
        find_binary(artifact, name)?
    } else {
        let payload = dir.path().join("payload");
        extract_tar_gz(artifact, &payload)?;
        find_binary(&payload, name)?
    };
    let new = dir.path().join("new");
    fs::copy(binary, &new)?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o755))?;
    Ok(Staged {
        dir,
        new,
        root: install_root.to_path_buf(),
        restart_path: Some(install_root.to_path_buf()),
    })
}

fn file_name(install_root: &Path) -> Result<&str> {
    install_root
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| Error::Install("install root has no file name".to_string()))
}

fn is_appimage(artifact: &Path) -> bool {
    artifact.is_file()
        && artifact
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
}

/// The `AppImage` file this process runs from: `$APPIMAGE`, when the running
/// executable `exe` is inside `$APPDIR`, the `AppImage`'s mount point. A
/// process started from inside another `AppImage` (a terminal, say) inherits
/// both variables but runs from elsewhere, so it never replaces that file.
pub(crate) fn appimage_root(exe: &Path) -> Option<PathBuf> {
    appimage_root_from(
        std::env::var_os("APPIMAGE"),
        std::env::var_os("APPDIR"),
        exe,
    )
}

fn appimage_root_from(
    appimage: Option<OsString>,
    appdir: Option<OsString>,
    exe: &Path,
) -> Option<PathBuf> {
    let appimage = PathBuf::from(appimage?);
    let appdir = PathBuf::from(appdir?);
    let mounted = appdir.is_absolute() && appdir.parent().is_some() && exe.starts_with(&appdir);
    (mounted && appimage.is_absolute() && appimage.is_file()).then_some(appimage)
}

/// Stage the tree in `artifact`, a `.tar.gz` or a directory holding an unpacked
/// payload, to replace the directory `install_root`.
///
/// When `running` (the running executable) is inside the install root, the
/// new tree must hold an executable at the same relative path, and that path
/// is the restart path. Otherwise there is no restart path.
fn stage_directory(artifact: &Path, install_root: &Path, running: Option<&Path>) -> Result<Staged> {
    // Replace the real directory, keeping any symlink that points to it.
    let root = fs::canonicalize(install_root)?;
    let name = file_name(&root)?;
    let relaunch = running
        .and_then(|exe| fs::canonicalize(exe).ok())
        .and_then(|exe| exe.strip_prefix(&root).ok().map(Path::to_path_buf));

    let dir = StageDir::beside(&root)?;
    let payload = dir.path().join("payload");
    if artifact.is_dir() {
        copy_tree(artifact, &payload)?;
    } else {
        extract_tar_gz(artifact, &payload)?;
    }
    let new = new_tree_root(&payload, name, &root)?;
    if let Some(rel) = &relaunch {
        let is_exec = fs::metadata(new.join(rel))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if !is_exec {
            return Err(Error::Install(format!(
                "the update has no executable {}",
                rel.display()
            )));
        }
    }
    fs::set_permissions(&new, fs::metadata(&root)?.permissions())?;

    Ok(Staged {
        dir,
        new,
        restart_path: relaunch.map(|rel| root.join(rel)),
        root,
    })
}

/// The directory to install from an extraction: its only top-level entry when
/// that is a directory named like the install root, or a wrapper such as
/// `app-1.2.0/` whose name the current tree does not use. Otherwise the
/// extraction itself.
fn new_tree_root(staging: &Path, name: &str, current: &Path) -> Result<PathBuf> {
    let entries = fs::read_dir(staging)?.collect::<io::Result<Vec<_>>>()?;
    match entries.as_slice() {
        [] => Err(Error::Install("the update archive is empty".to_string())),
        [only] if only.file_type()?.is_dir() => {
            let only_name = only.file_name();
            let wrapper = only_name == name || !current.join(&only_name).exists();
            Ok(if wrapper {
                only.path()
            } else {
                staging.to_path_buf()
            })
        }
        _ => Ok(staging.to_path_buf()),
    }
}

/// Copy the contents of `src` into the directory `dest`, keeping modes and
/// symlinks.
fn copy_tree(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    let out = Command::new("cp")
        .arg("-a")
        .arg("--")
        .arg(src.join("."))
        .arg(dest)
        .output()?;
    if !out.status.success() {
        return Err(Error::Install(format!(
            "copying the update failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

fn extract_tar_gz(tarball: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    let out = Command::new("tar")
        .arg("-xzf")
        .arg(tarball)
        .arg("-C")
        .arg(dest)
        .output()?;
    if !out.status.success() {
        return Err(Error::Install(format!(
            "tar extract failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Find the new executable: prefer one named `wanted`, else the first regular
/// file with an executable bit set (searched recursively).
fn find_binary(dir: &Path, wanted: &str) -> Result<PathBuf> {
    let mut fallback = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            if path.file_name().and_then(OsStr::to_str) == Some(wanted) {
                return Ok(path);
            }
            let is_exec = fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
            if is_exec && fallback.is_none() {
                fallback = Some(path);
            }
        }
    }
    fallback.ok_or_else(|| Error::Install("no executable found in archive".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install(artifact: &Path, install_root: &Path) -> Result<Installed> {
        stage(artifact, install_root, &InstallOptions::new())?.finish()
    }

    fn install_directory(
        artifact: &Path,
        install_root: &Path,
        running: Option<&Path>,
    ) -> Result<Installed> {
        stage_directory(artifact, install_root, running)?.finish()
    }

    fn tar(dir: &Path, payload: &Path, entries: &[&str]) -> PathBuf {
        let archive = dir.join(format!("update-{}.tar.gz", entries.join("-")));
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(payload)
                .args(entries)
                .status()
                .unwrap()
                .success()
        );
        archive
    }

    fn write_exec(path: &Path, body: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An app directory `demo.app` with `bin/demo` and `lib/old.so`.
    fn app_dir(dir: &Path) -> PathBuf {
        let root = dir.join("demo.app");
        write_exec(&root.join("bin/demo"), b"old binary");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib/old.so"), b"old lib").unwrap();
        root
    }

    /// A new tree for `demo.app` at `payload/<top>`.
    fn new_tree(payload: &Path, top: &str) {
        let tree = payload.join(top);
        write_exec(&tree.join("bin/demo"), b"new binary");
        fs::create_dir_all(tree.join("lib")).unwrap();
        fs::write(tree.join("lib/new.so"), b"new lib").unwrap();
    }

    fn assert_new_tree(root: &Path) {
        assert_eq!(fs::read(root.join("bin/demo")).unwrap(), b"new binary");
        assert_eq!(fs::read(root.join("lib/new.so")).unwrap(), b"new lib");
        assert!(!root.join("lib/old.so").exists());
    }

    fn assert_no_leftovers(dir: &Path) {
        let names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|n| !n.starts_with(".gpui-updater-stage")),
            "{names:?}"
        );
    }

    #[test]
    fn installs_to_temporary_root_and_preserves_it_on_bad_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        let payload = dir.path().join("payload");
        fs::create_dir(&payload).unwrap();
        fs::write(&root, b"old binary").unwrap();
        fs::write(payload.join("demo"), b"new binary").unwrap();
        // A differently named executable must not override the exact-name match.
        write_exec(&payload.join("helper"), b"wrong binary");
        let archive = tar(dir.path(), &payload, &["."]);

        let installed = install(&archive, &root).unwrap();
        assert_eq!(installed.restart_path, Some(root.clone()));
        assert_eq!(fs::read(&root).unwrap(), b"new binary");
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );

        fs::write(&archive, b"not a tarball").unwrap();
        assert!(matches!(install(&archive, &root), Err(Error::Install(_))));
        assert_eq!(fs::read(&root).unwrap(), b"new binary");
        assert!(!dir.path().join(".demo.new").exists());
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn installs_an_unpacked_payload_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        fs::write(&root, b"old binary").unwrap();
        let payload = dir.path().join("rebuilt");
        fs::create_dir(&payload).unwrap();
        fs::write(payload.join("demo"), b"rebuilt binary").unwrap();

        let installed = install(&payload, &root).unwrap();
        assert_eq!(installed.restart_path, Some(root.clone()));
        assert_eq!(fs::read(&root).unwrap(), b"rebuilt binary");
        assert!(!dir.path().join(".demo.new").exists());
    }

    #[test]
    fn replaces_an_appimage_with_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Demo-x86_64.AppImage");
        write_exec(&root, b"old appimage");
        let artifact = dir.path().join("downloads/Demo-2.0-x86_64.AppImage");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, b"new appimage").unwrap();

        let installed = install(&artifact, &root).unwrap();
        assert_eq!(installed.restart_path, Some(root.clone()));
        assert_eq!(fs::read(&root).unwrap(), b"new appimage");
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn finds_the_appimage_only_for_its_own_mount() {
        let dir = tempfile::tempdir().unwrap();
        let appimage = dir.path().join("Demo.AppImage");
        fs::write(&appimage, b"appimage").unwrap();
        let mount = OsString::from("/tmp/.mount_DemoAb12");
        let inside = Path::new("/tmp/.mount_DemoAb12/usr/bin/demo");
        let found = |appimage: Option<OsString>, appdir: Option<OsString>, exe: &Path| {
            appimage_root_from(appimage, appdir, exe)
        };
        assert_eq!(
            found(Some(appimage.clone().into()), Some(mount.clone()), inside),
            Some(appimage.clone())
        );
        // Inherited from another AppImage: this process runs from elsewhere.
        assert_eq!(
            found(
                Some(appimage.clone().into()),
                Some(mount.clone()),
                Path::new("/usr/bin/demo")
            ),
            None
        );
        assert_eq!(found(None, Some(mount.clone()), inside), None);
        assert_eq!(found(Some(appimage.clone().into()), None, inside), None);
        assert_eq!(
            found(Some("Demo.AppImage".into()), Some(mount.clone()), inside),
            None
        );
        assert_eq!(found(Some(appimage.into()), Some("/".into()), inside), None);
        let missing = dir.path().join("gone.AppImage");
        assert_eq!(found(Some(missing.into()), Some(mount), inside), None);
    }

    #[test]
    fn replaces_a_directory_from_a_wrapped_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = app_dir(dir.path());
        let payload = dir.path().join("payload");
        new_tree(&payload, "demo-2.0.0-linux-x86_64");
        let archive = tar(dir.path(), &payload, &["demo-2.0.0-linux-x86_64"]);

        let installed = install_directory(&archive, &root, Some(&root.join("bin/demo"))).unwrap();
        assert_eq!(
            installed.restart_path,
            Some(fs::canonicalize(&root).unwrap().join("bin/demo"))
        );
        assert_new_tree(&root);
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn replaces_a_directory_from_an_archive_of_the_same_name_or_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = app_dir(dir.path());
        let named = dir.path().join("named");
        new_tree(&named, "demo.app");
        install(&tar(dir.path(), &named, &["demo.app"]), &root).unwrap();
        assert_new_tree(&root);

        let root = app_dir(&dir.path().join("second"));
        let contents = dir.path().join("contents");
        new_tree(&contents, "");
        let installed = install(&tar(dir.path(), &contents, &["bin", "lib"]), &root).unwrap();
        // The test binary does not run from the install root.
        assert_eq!(installed.restart_path, None);
        assert_new_tree(&root);
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn a_staged_update_waits_until_it_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("payload");
        new_tree(&payload, "demo.app");
        let archive = tar(dir.path(), &payload, &["demo.app"]);
        let root = app_dir(&dir.path().join("apps"));
        let stage = || super::super::stage(&archive, &root, &InstallOptions::new()).unwrap();

        // Dropped: the app stays, and nothing is left beside it.
        drop(stage());
        assert_eq!(fs::read(root.join("bin/demo")).unwrap(), b"old binary");
        assert_eq!(fs::read_dir(root.parent().unwrap()).unwrap().count(), 1);

        let staged = stage();
        assert_eq!(fs::read(root.join("bin/demo")).unwrap(), b"old binary");
        staged.finish_on_quit().unwrap();
        assert_new_tree(&root);
        assert_eq!(fs::read_dir(root.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_staged_update_does_not_bring_back_an_uninstalled_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Demo.AppImage");
        fs::write(&root, b"old").unwrap();
        let artifact = dir.path().join("Demo-2.AppImage");
        fs::write(&artifact, b"new").unwrap();
        let staged = super::super::stage(&artifact, &root, &InstallOptions::new()).unwrap();
        fs::remove_file(&root).unwrap();
        let err = staged.finish_on_quit().unwrap_err();
        assert!(matches!(err, Error::Install(_)), "{err:?}");
        assert!(!root.exists());
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn a_lone_top_level_folder_the_app_already_has_is_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = app_dir(dir.path());
        let payload = dir.path().join("payload");
        write_exec(&payload.join("bin/demo"), b"new binary");
        install(&tar(dir.path(), &payload, &["bin"]), &root).unwrap();
        assert_eq!(fs::read(root.join("bin/demo")).unwrap(), b"new binary");
        assert!(!root.join("bin/bin").exists());
    }

    #[test]
    fn keeps_the_directory_when_the_update_lacks_the_running_executable() {
        let dir = tempfile::tempdir().unwrap();
        let root = app_dir(dir.path());
        let payload = dir.path().join("payload");
        fs::create_dir_all(payload.join("demo.app/lib")).unwrap();
        fs::write(payload.join("demo.app/lib/new.so"), b"new lib").unwrap();
        let archive = tar(dir.path(), &payload, &["demo.app"]);

        let err = install_directory(&archive, &root, Some(&root.join("bin/demo"))).unwrap_err();
        assert!(matches!(err, Error::Install(_)), "{err:?}");
        assert_eq!(fs::read(root.join("bin/demo")).unwrap(), b"old binary");
        assert!(root.join("lib/old.so").exists());
        assert_no_leftovers(dir.path());
    }

    #[test]
    fn replaces_a_directory_from_an_unpacked_payload_and_keeps_a_symlink_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = app_dir(dir.path());
        let link = dir.path().join("current");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let payload = dir.path().join("rebuilt");
        new_tree(&payload, "");

        install(&payload, &link).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_new_tree(&root);
        assert!(
            payload.join("bin/demo").exists(),
            "the payload is copied, not moved"
        );
    }
}
