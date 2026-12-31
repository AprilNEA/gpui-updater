//! macOS install strategy: mount a `.dmg` and swap the `.app` bundle in place.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::stage_dir::StageDir;
use super::{InstallOptions, Installed};
use crate::error::{Error, Result};

/// Walk up from `exe` to the enclosing `*.app` bundle directory.
pub(crate) fn bundle_root(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

/// A copy of the new bundle, ready to go into place with a rename.
#[derive(Debug)]
pub(crate) struct Staged {
    dir: StageDir,
    /// The new bundle, in `dir`. Its name does not end in `.app`, so that
    /// Launch Services does not offer it as a second copy of the app.
    new: PathBuf,
    root: PathBuf,
}

impl Staged {
    pub(crate) fn finish_on_quit(self) -> Result<()> {
        self.finish().map(drop)
    }

    pub(crate) fn finish(self) -> Result<Installed> {
        self.dir.swap_in(&self.new, &self.root)?;
        // Restart into the `.app` bundle, not the executable inside it. GPUI's
        // macOS `restart` relaunches via `open <path>`; pointed at a bare
        // Mach-O binary, `open` has no GUI handler for it and falls back to
        // running it inside Terminal. Handing `open` the bundle launches it
        // detached, as a GUI app.
        Ok(Installed {
            restart_path: Some(self.root),
        })
    }
}

/// Copy the `.app` inside `artifact` next to `app_root`.
pub(crate) fn stage(artifact: &Path, app_root: &Path, _options: &InstallOptions) -> Result<Staged> {
    with_app(artifact, |app| {
        let dir = StageDir::beside(app_root)?;
        let new = dir.path().join("new");
        ditto(app, &new)?;
        Ok(Staged {
            dir,
            new,
            root: app_root.to_path_buf(),
        })
    })
}

/// Run `f` on the `.app` inside `artifact`: a `.dmg`, mounted read-only for
/// the duration of the call, or a directory holding an unpacked payload, such
/// as a bundle the engine rebuilt from a delta.
pub(crate) fn with_app<T>(artifact: &Path, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    if artifact.is_dir() {
        return f(&find_app(artifact)?);
    }
    ensure_disk_image(artifact)?;
    let mount = Mount::attach(artifact)?;
    f(&find_app(&mount.dir)?)
}

/// Only disk images are installable on macOS. Sparkle appcasts often ship
/// `.zip` or `.tar.xz` archives instead; reject those up front with a clear
/// message rather than letting `hdiutil` fail on them.
fn ensure_disk_image(artifact: &Path) -> Result<()> {
    if artifact
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("dmg"))
    {
        return Ok(());
    }
    Err(Error::Install(format!(
        "cannot install `{}` on macOS: only .dmg disk images are supported",
        artifact.file_name().map_or_else(
            || artifact.display().to_string(),
            |n| n.to_string_lossy().into_owned()
        )
    )))
}

/// A mounted DMG that detaches itself (and removes its mount point) on drop.
struct Mount {
    dir: PathBuf,
}

impl Mount {
    fn attach(dmg: &Path) -> Result<Self> {
        let dir = crate::staging::private_temp_dir("gpui-updater-dmg")?;
        let out = Command::new("hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&dir)
            .arg(dmg)
            .output()?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dir);
            return Err(Error::Install(format!(
                "hdiutil attach failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Self { dir })
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.dir)
            .output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Find the single `*.app` at the root of a mounted volume or payload directory.
fn find_app(mount: &Path) -> Result<PathBuf> {
    for entry in fs::read_dir(mount)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "app") {
            return Ok(path);
        }
    }
    Err(Error::Install(
        "no .app found in the mounted disk image".to_string(),
    ))
}

/// Copy a directory tree preserving metadata and signatures via `ditto`.
fn ditto(src: &Path, dst: &Path) -> Result<()> {
    let out = Command::new("ditto").arg(src).arg(dst).output()?;
    if !out.status.success() {
        return Err(Error::Install(format!(
            "ditto failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    // On macOS 27.2, ditto exits 0 after "No space left on device" and leaves
    // out the file that did not fit.
    ensure_copied(src, dst).map_err(|e| {
        Error::Install(format!(
            "ditto left an incomplete copy ({e}): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    })
}

/// Fail unless everything below `src` is below `dst` too, with the same type
/// and, for files, the same size.
fn ensure_copied(src: &Path, dst: &Path) -> io::Result<()> {
    let incomplete = |why: &str| io::Error::other(format!("{}: {why}", dst.display()));
    let wanted = fs::symlink_metadata(src)?;
    let found = fs::symlink_metadata(dst).map_err(|e| incomplete(&e.to_string()))?;
    if wanted.file_type() != found.file_type() {
        return Err(incomplete("another type of file"));
    }
    if wanted.is_file() && wanted.len() != found.len() {
        return Err(incomplete(&format!(
            "{} of {} bytes",
            found.len(),
            wanted.len()
        )));
    }
    if wanted.is_dir() {
        for entry in fs::read_dir(src)? {
            let name = entry?.file_name();
            ensure_copied(&src.join(&name), &dst.join(&name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{InstallOptions, Installed, bundle_root, stage};
    use crate::error::{Error, Result};
    use crate::staging::private_temp_dir;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn install(artifact: &Path, app_root: &Path) -> Result<Installed> {
        stage(artifact, app_root, &InstallOptions::new())?.finish()
    }

    #[test]
    fn finds_enclosing_app_bundle() {
        let exe = Path::new("/Applications/OpenLogi.app/Contents/MacOS/openlogi-gui");
        assert_eq!(
            bundle_root(exe),
            Some(PathBuf::from("/Applications/OpenLogi.app"))
        );
    }

    #[test]
    fn returns_none_when_not_in_a_bundle() {
        assert_eq!(bundle_root(Path::new("/usr/local/bin/tool")), None);
    }

    #[test]
    fn install_restart_path_is_the_app_bundle_root() {
        let work = private_temp_dir("gpui-updater-test").unwrap();
        let payload = work.join("payload");
        fs::create_dir_all(payload.join("Demo.app/Contents/MacOS")).unwrap();
        fs::write(payload.join("Demo.app/Contents/MacOS/demo"), "new").unwrap();

        let dmg = work.join("update.dmg");
        let status = Command::new("hdiutil")
            .args(["create", "-quiet", "-srcfolder"])
            .arg(&payload)
            .arg(&dmg)
            .status()
            .unwrap();
        assert!(status.success(), "hdiutil create failed");

        let app_root = work.join("Applications/Demo.app");
        fs::create_dir_all(app_root.join("Contents/MacOS")).unwrap();
        fs::write(app_root.join("Contents/MacOS/demo"), "old").unwrap();

        let installed = install(&dmg, &app_root).unwrap();
        assert_eq!(installed.restart_path, Some(app_root.clone()));
        let swapped = fs::read_to_string(app_root.join("Contents/MacOS/demo")).unwrap();
        assert_eq!(swapped, "new");

        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn installs_an_unpacked_payload_directory() {
        let work = private_temp_dir("gpui-updater-test").unwrap();
        let payload = work.join("rebuilt");
        fs::create_dir_all(payload.join("Demo.app/Contents/MacOS")).unwrap();
        fs::write(payload.join("Demo.app/Contents/MacOS/demo"), "rebuilt").unwrap();

        let app_root = work.join("Applications/Demo.app");
        fs::create_dir_all(app_root.join("Contents/MacOS")).unwrap();
        fs::write(app_root.join("Contents/MacOS/demo"), "old").unwrap();
        fs::write(app_root.join("Contents/stale"), "removed by the swap").unwrap();

        let installed = install(&payload, &app_root).unwrap();
        assert_eq!(installed.restart_path, Some(app_root.clone()));
        let swapped = fs::read_to_string(app_root.join("Contents/MacOS/demo")).unwrap();
        assert_eq!(swapped, "rebuilt");
        assert!(!app_root.join("Contents/stale").exists());
        let left = fs::read_dir(work.join("Applications")).unwrap().count();
        assert_eq!(left, 1, "only the app is left");

        let _ = fs::remove_dir_all(&work);
    }

    /// A volume of its own, detached on drop.
    struct Volume(PathBuf);

    impl Volume {
        fn create(work: &Path, kind: &str, size: &str) -> Self {
            let (image, mount) = (work.join("volume.dmg"), work.join("volume"));
            fs::create_dir(&mount).unwrap();
            let hdiutil = |args: &[&str], paths: &[&Path]| {
                let status = Command::new("hdiutil").args(args).args(paths).status();
                assert!(status.unwrap().success(), "hdiutil {args:?} failed");
            };
            hdiutil(&["create", "-quiet", "-fs", kind, "-size", size], &[&image]);
            hdiutil(
                &["attach", "-quiet", "-nobrowse", "-mountpoint"],
                &[&mount, &image],
            );
            Self(mount)
        }
    }

    impl Drop for Volume {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.0)
                .status();
        }
    }

    #[test]
    fn installs_on_file_systems_that_cannot_swap() {
        for kind in ["HFS+", "ExFAT", "MS-DOS"] {
            let work = private_temp_dir("gpui-updater-test").unwrap();
            let payload = work.join("payload/Demo.app/Contents/MacOS");
            fs::create_dir_all(&payload).unwrap();
            fs::write(payload.join("demo"), "new").unwrap();

            let volume = Volume::create(&work, kind, "40m");
            let app_root = volume.0.join("Applications/Demo.app");
            fs::create_dir_all(app_root.join("Contents/MacOS")).unwrap();
            fs::write(app_root.join("Contents/MacOS/demo"), "old").unwrap();

            install(&work.join("payload"), &app_root).unwrap();
            let demo = fs::read_to_string(app_root.join("Contents/MacOS/demo")).unwrap();
            assert_eq!(demo, "new", "{kind}");
            // macOS keeps extended attributes in `._` files where the file
            // system has none.
            let left: Vec<_> = fs::read_dir(volume.0.join("Applications"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| !name.starts_with("._"))
                .collect();
            assert_eq!(left, ["Demo.app"], "{kind}");

            drop(volume);
            let _ = fs::remove_dir_all(&work);
        }
    }

    #[test]
    fn a_full_disk_fails_the_stage_and_keeps_the_app() {
        let work = private_temp_dir("gpui-updater-test").unwrap();
        let payload = work.join("payload/Demo.app/Contents/MacOS");
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("demo"), vec![7; 8_000_000]).unwrap();
        fs::write(payload.join("helper"), "new").unwrap();

        let volume = Volume::create(&work, "HFS+", "6m");
        let app_root = volume.0.join("Demo.app");
        fs::create_dir_all(app_root.join("Contents/MacOS")).unwrap();
        fs::write(app_root.join("Contents/MacOS/demo"), "old").unwrap();

        let result = install(&work.join("payload"), &app_root);
        assert!(matches!(&result, Err(Error::Install(_))), "{result:?}");
        let demo = fs::read_to_string(app_root.join("Contents/MacOS/demo")).unwrap();
        assert_eq!(demo, "old");

        drop(volume);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn rejects_archives_that_are_not_disk_images() {
        let target = Path::new("/nonexistent/App.app");
        for artifact in ["/tmp/App-1.0.zip", "/tmp/App-1.0.tar.xz", "/tmp/App"] {
            match install(Path::new(artifact), target) {
                Err(Error::Install(message)) => assert!(message.contains(".dmg"), "{message}"),
                other => panic!("{artifact}: expected an install error, got {other:?}"),
            }
        }
    }
}
