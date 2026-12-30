//! Replacing the installed application with a freshly downloaded artifact.
#![doc = include_str!("../../docs/install.md")]

use std::path::{Path, PathBuf};

use crate::error::Result;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod stage_dir;
#[cfg(target_os = "windows")]
pub(crate) mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// Platforms without an install strategy.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod platform {
    use super::{InstallOptions, Installed, Path, Result};

    #[derive(Debug)]
    pub(crate) enum Staged {}

    impl Staged {
        pub(crate) fn finish(self) -> Result<Installed> {
            match self {}
        }

        pub(crate) fn finish_on_quit(self) -> Result<()> {
            match self {}
        }
    }

    pub(crate) fn stage(_: &Path, _: &Path, _: &InstallOptions) -> Result<Staged> {
        Err(crate::Error::UnsupportedPlatform(std::env::consts::OS))
    }
}

mod ownership;
pub use ownership::{Ownership, OwnershipHints, PackageManager, ownership};

/// Outcome of installing an update.
#[derive(Debug, Clone)]
pub struct Installed {
    /// Path to relaunch into the new version, fed to `App::set_restart_path` by
    /// the GPUI integration. This is what GPUI's platform `restart` consumes, so
    /// it is platform-shaped: on macOS the `.app` bundle (relaunched via `open`,
    /// which needs the bundle, not the inner Mach-O — that would open in
    /// Terminal); on Linux the executable itself; on Windows the executable —
    /// or, for a staged MSI, the generated apply script that installs the
    /// package and relaunches the app (GPUI's Windows `restart` spawns the path
    /// only after this process exits, which is the ordering msiexec needs).
    /// `None` means the running location was updated in place with no new path
    /// to restart into.
    pub restart_path: Option<PathBuf>,
}

/// How much of the Windows Installer UI an `.msi` update shows. The package
/// installs after the app exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum MsiUi {
    /// A progress bar and no questions (`/passive`).
    #[default]
    Passive,
    /// The basic UI: progress, a Cancel button, and error dialogs (`/qb`).
    Basic,
    /// No UI at all (`/quiet`). A per-machine package cannot ask for
    /// elevation then, so use it for per-user packages or an elevated app.
    Quiet,
}

impl MsiUi {
    /// The msiexec option for this UI level.
    #[cfg_attr(
        not(any(target_os = "windows", test)),
        expect(dead_code, reason = "msiexec runs on Windows only")
    )]
    pub(crate) fn flag(self) -> &'static str {
        match self {
            Self::Passive => "/passive",
            Self::Basic => "/qb",
            Self::Quiet => "/quiet",
        }
    }
}

/// How [`install_with`] installs an update.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct InstallOptions {
    /// The Windows Installer UI for an `.msi` update.
    pub msi_ui: MsiUi,
}

impl InstallOptions {
    /// The defaults: [`MsiUi::Passive`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the Windows Installer UI for an `.msi` update.
    #[must_use]
    pub fn msi_ui(mut self, ui: MsiUi) -> Self {
        self.msi_ui = ui;
        self
    }
}

/// Install a downloaded update artifact over `install_root`.
///
/// - `artifact`: the downloaded file (`.dmg` on macOS, `.tar.gz` or
///   `.AppImage` on Linux, `.exe` or `.msi` on Windows). It may also be a
///   directory holding an already-unpacked payload, which is what
///   [`UpdateEngine::download`](crate::UpdateEngine::download) returns after
///   rebuilding an update from a delta: the `.app` bundle on macOS, the
///   executable or app directory on Linux, or on Windows the executable,
///   under the install root's file name.
/// - `install_root`: what to replace — on macOS the `.app` bundle directory;
///   on Linux the executable file, the `AppImage` file, or a directory that
///   holds the whole app (replaced as a whole from the `.tar.gz`); on
///   Windows the executable. Use [`current_install_root`] to derive it, or set
///   [`EngineConfig::install_root`](crate::EngineConfig::install_root) to an
///   app directory.
///
/// # Errors
/// Returns [`Error::Install`](crate::Error::Install) on any failure during
/// mounting, copying, or swapping, and
/// [`Error::UnsupportedPlatform`](crate::Error::UnsupportedPlatform) on
/// platforms without an install strategy.
pub fn install(artifact: &Path, install_root: &Path) -> Result<Installed> {
    install_with(artifact, install_root, &InstallOptions::new())
}

/// [`install`] with `options`, such as the Windows Installer UI for an
/// `.msi`.
///
/// # Errors
/// As [`install`].
pub fn install_with(
    artifact: &Path,
    install_root: &Path,
    options: &InstallOptions,
) -> Result<Installed> {
    stage(artifact, install_root, options)?.finish()
}

/// Prepare an update next to `install_root` without touching what is there:
/// everything [`install_with`] does up to putting the update in place, which
/// [`StagedInstall::finish`] does later. The arguments are those of
/// [`install_with`].
///
/// # Errors
/// As [`install`]. Nearly everything that can go wrong with an install does so
/// here, while the app still runs and can tell the user.
pub fn stage(
    artifact: &Path,
    install_root: &Path,
    options: &InstallOptions,
) -> Result<StagedInstall> {
    Ok(StagedInstall {
        replaces: install_root.exists().then(|| install_root.to_path_buf()),
        staged: platform::stage(artifact, install_root, options)?,
    })
}

/// An update prepared next to the installed app, which is unchanged until
/// [`finish`](Self::finish) or [`finish_on_quit`](Self::finish_on_quit).
/// Dropping it deletes the prepared copy. See [`stage`].
#[derive(Debug)]
#[must_use = "dropping a staged install discards the update"]
pub struct StagedInstall {
    staged: platform::Staged,
    /// The app at the install root when the update was staged, if any.
    replaces: Option<PathBuf>,
}

impl StagedInstall {
    /// Put the update in place. Relaunch the app into
    /// [`Installed::restart_path`] afterwards.
    ///
    /// # Errors
    /// Returns [`Error::Install`](crate::Error::Install) when the installed app
    /// is gone, because an update must not bring back an app that was
    /// uninstalled, and any error from moving the update into place. The
    /// installed app is then unchanged.
    pub fn finish(self) -> Result<Installed> {
        self.ensure_still_installed()?;
        self.staged.finish()
    }

    /// Put the update in place as the app quits, without relaunching it. Call
    /// it last, because the process should exit soon after.
    ///
    /// This is [`finish`](Self::finish), except for a Windows `.msi`: msiexec
    /// can only replace the app once it has exited, so this starts a process
    /// that waits for that and then runs msiexec, which logs to
    /// `<package>.log`.
    ///
    /// # Errors
    /// As [`finish`](Self::finish), and for an `.msi` also
    /// [`Error::Install`](crate::Error::Install) while Windows shuts down or
    /// logs the user off, because that would interrupt msiexec. A failure of
    /// msiexec comes after the app has exited and is only in its log.
    pub fn finish_on_quit(self) -> Result<()> {
        self.ensure_still_installed()?;
        self.staged.finish_on_quit()
    }

    fn ensure_still_installed(&self) -> Result<()> {
        match &self.replaces {
            Some(root) if !root.exists() => Err(crate::Error::Install(format!(
                "the app is no longer at {}",
                root.display()
            ))),
            _ => Ok(()),
        }
    }
}

/// Remove what an earlier run left next to `install_root`: an update that was
/// [staged](stage) when the app crashed, and on Windows the previous
/// executable (`<app>.old.exe`), which was still running when a bare-`.exe`
/// install renamed it aside. An update that another running copy of the app
/// has staged stays. Call it at startup. It does nothing when there is nothing
/// to remove, and it ignores failures, because the next call tries again.
pub fn remove_leftovers(install_root: &Path) {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    stage_dir::remove_abandoned(install_root);
    #[cfg(target_os = "windows")]
    windows::remove_leftovers(install_root);
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let _ = install_root;
}

/// Whether an update rebuilt from deltas can replace `install_root`, for a
/// release whose full artifact is named `artifact_name`. On macOS and Linux it
/// always can. On Windows only a bare `.exe` can: the install root and the
/// full artifact must both be `.exe` files. The files an `.msi` installed
/// belong to Windows Installer, so those installs take the full download.
#[cfg(feature = "delta")]
pub(crate) fn accepts_rebuilt(install_root: &Path, artifact_name: &str) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _ = (install_root, artifact_name);
        true
    }
    #[cfg(target_os = "windows")]
    {
        windows::accepts_rebuilt(install_root, artifact_name)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (install_root, artifact_name);
        false
    }
}

/// Best-effort path of the currently installed application to replace.
///
/// On macOS this walks up from the running executable to the enclosing `.app`
/// bundle. On Linux it is the `AppImage` file (`$APPIMAGE`) when the app runs
/// from inside that `AppImage`'s mount (`$APPDIR`), and otherwise the running
/// executable. On Windows it is the running executable.
///
/// # Errors
/// Returns [`Error::Io`](crate::Error::Io) if the current executable path
/// cannot be determined.
pub fn current_install_root() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "macos")]
    {
        Ok(macos::bundle_root(&exe).unwrap_or(exe))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(linux::appimage_root(&exe).unwrap_or(exe))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(exe)
    }
}

/// Check, before anything is downloaded, that an update can be installed over
/// `install_root`. `artifact_name` is the release asset's file name, which
/// decides how it installs.
///
/// Installing replaces `install_root` from inside its parent directory, so
/// that directory must be writable — except for a Windows `.msi`, which
/// msiexec installs with its own elevation. On macOS an app that runs from
/// an App Translocation path is rejected too: macOS runs a quarantined app
/// from a randomized read-only copy until the user moves it. So is a program
/// outside an `.app` bundle, as under `cargo run`, because the update is a
/// whole bundle.
///
/// # Errors
/// [`Error::Install`](crate::Error::Install) for a macOS `install_root` that is
/// not an `.app` bundle,
/// [`Error::Location`](crate::Error::Location) for an App Translocation path
/// or a read-only volume (such as a mounted disk image), and
/// [`Error::Permission`](crate::Error::Permission) when the user may not
/// write to the parent directory. Any other failure to probe the directory
/// is left for the install to report.
pub fn check_location(install_root: &Path, artifact_name: &str) -> Result<()> {
    if cfg!(target_os = "macos")
        && install_root
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
    {
        return Err(crate::Error::Location(
            "the app runs from a read-only App Translocation copy; move it to /Applications and open it again"
                .into(),
        ));
    }
    if cfg!(target_os = "macos") && install_root.extension().is_none_or(|e| e != "app") {
        return Err(crate::Error::Install(format!(
            "an update replaces an .app bundle, but the app runs from {}",
            install_root.display()
        )));
    }
    let installer_elevates =
        cfg!(target_os = "windows") && artifact_name.to_ascii_lowercase().ends_with(".msi");
    if installer_elevates {
        return Ok(());
    }
    match install_root.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => probe_write(dir),
        _ => Ok(()),
    }
}

/// Create and remove a file in `dir` to learn whether the user may write
/// there.
fn probe_write(dir: &Path) -> Result<()> {
    use std::io::ErrorKind;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(
        ".gpui-updater-probe-{}-{nanos}",
        std::process::id()
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::ReadOnlyFilesystem => {
            Err(crate::Error::Location(format!(
                "{} is on a read-only volume, such as a mounted disk image; move the app to a writable folder",
                dir.display()
            )))
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(crate::Error::Permission(
            format!("no permission to write to {}", dir.display()),
        )),
        Err(e) => {
            tracing::debug!(dir = %dir.display(), error = %e, "could not probe the install directory");
            Ok(())
        }
    }
}

#[cfg(test)]
mod location_tests {
    use super::*;
    #[cfg(unix)]
    use crate::error::{Error, ErrorKind};

    #[test]
    fn accepts_a_writable_folder_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        check_location(&dir.path().join("App.app"), "App.dmg").unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn leaves_a_missing_folder_for_the_install_to_report() {
        let dir = tempfile::tempdir().unwrap();
        check_location(&dir.path().join("gone/App.app"), "App.dmg").unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_app_translocation() {
        let root = Path::new("/private/var/folders/x/T/AppTranslocation/1A2B/d/App.app");
        let err = check_location(root, "App.dmg").unwrap_err();
        assert!(matches!(err, Error::Location(_)), "{err:?}");
        assert_eq!(err.kind(), ErrorKind::Location);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_a_program_outside_an_app_bundle() {
        // As under `cargo run`: the update would replace the file with a
        // directory.
        let dir = tempfile::tempdir().unwrap();
        let err = check_location(&dir.path().join("debug/app"), "App.dmg").unwrap_err();
        assert!(matches!(err, Error::Install(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_folder_the_user_may_not_write() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A privileged user may write anyway, so the check passes there.
        let privileged = std::fs::write(locked.join("probe"), b"").is_ok();
        let result = check_location(&locked.join("App.app"), "App.dmg");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            return;
        }
        let err = result.unwrap_err();
        assert!(matches!(err, Error::Permission(_)), "{err:?}");
        assert_eq!(err.kind(), ErrorKind::Permission);
    }
}

#[cfg(test)]
mod options_tests {
    use super::*;

    #[test]
    fn msi_ui_levels_map_to_msiexec_options() {
        assert_eq!(InstallOptions::new().msi_ui, MsiUi::Passive);
        assert_eq!(
            InstallOptions::new().msi_ui(MsiUi::Basic).msi_ui,
            MsiUi::Basic
        );
        assert_eq!(MsiUi::Passive.flag(), "/passive");
        assert_eq!(MsiUi::Basic.flag(), "/qb");
        assert_eq!(MsiUi::Quiet.flag(), "/quiet");
    }
}
