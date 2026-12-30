//! Self-update for desktop apps built with [GPUI](https://www.gpui.rs/).
//!
#![doc = include_str!("../docs/intro.md")]
#![doc = "```no_run"]
#![doc = include_str!("../examples/update_button.rs")]
#![doc = "```"]
#![doc = include_str!("../docs/guide.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{Context, Task};

// The types most apps name get a page here. The rest stay one click away in
// the core's documentation, so that `Updater` is not lost among them.
#[doc(no_inline)]
pub use gpui_updater_core::*;
#[doc(inline)]
pub use gpui_updater_core::{
    AppcastSource, EngineConfig, ErrorKind, GitHubSource, Release, StaticManifestSource,
    UpdateError, UpdateStatus, Verification,
};

mod on_quit;

type BoxedEngine = UpdateEngine<Box<dyn UpdateSource>>;

/// A GPUI entity that checks for, downloads, and installs updates.
///
/// Create one with [`cx.new`](gpui::AppContext::new), keep the `Entity` for as
/// long as the app runs, and share it between the views that show updates.
/// Each view observes it and reads [`status`](Self::status) to render:
///
/// ```no_run
/// use gpui::{App, AppContext as _, Entity};
/// use gpui_updater_pre::{EngineConfig, StaticManifestSource, Updater, Version};
///
/// fn build(current: Version, cx: &mut App) -> Entity<Updater> {
///     let source = StaticManifestSource::new("https://dl.example.com/latest.json");
///     let updater = cx.new(|cx| Updater::new(source, EngineConfig::new(current), cx));
///     cx.observe(&updater, |updater, cx| println!("{:?}", updater.read(cx).status()))
///         .detach();
///     updater
/// }
/// ```
///
/// Nothing happens until you call a method: the updater never contacts a
/// server on its own. The exception is a driver with its own schedule (see
/// [`with_driver`](Self::with_driver)).
///
/// Dropping the entity cancels a running download, as [`cancel`](Self::cancel)
/// does. It does not stop an install that has started or undo one that has
/// finished, and a finished download may stay on disk.
pub struct Updater {
    status: UpdateStatus,
    available: Option<Release>,
    backend: Backend,
    task: Option<Task<()>>,
    /// Stops the download in progress, if any.
    cancel: Option<CancelToken>,
}

/// When a downloaded update replaces the installed app.
#[derive(Clone, Copy)]
enum InstallWhen {
    Now,
    OnQuit,
}

enum Prepared {
    Installed(Installed),
    Staged(StagedInstall),
}

enum Backend {
    Engine(Arc<BoxedEngine>),
    Driver {
        driver: Box<dyn UpdateDriver>,
        /// Applies queued driver events on the foreground; dropped with the
        /// `Updater`, which stops the pump.
        _events: Task<()>,
    },
}

impl Updater {
    /// Create an updater that finds releases with `source`, such as
    /// [`GitHubSource`], and downloads, verifies, and installs them as `config`
    /// says.
    pub fn new<S: UpdateSource>(source: S, config: EngineConfig, _cx: &mut Context<Self>) -> Self {
        let engine = UpdateEngine::new(Box::new(source) as Box<dyn UpdateSource>, config);
        Self {
            status: UpdateStatus::Idle,
            available: None,
            backend: Backend::Engine(Arc::new(engine)),
            task: None,
            cancel: None,
        }
    }

    /// Create an updater that hands the whole update to `driver`, such as
    /// [Sparkle] on macOS. Your views do not change: they read the same
    /// [`status`](Self::status) and call the same methods, which forward to the
    /// driver.
    ///
    /// Sparkle can replace an app in `/Applications` for a user without
    /// administrator rights, which the built-in engine cannot. It needs
    /// `Sparkle.framework` in the app bundle, so fall back to the engine where
    /// that is missing, such as under `cargo run` and on other platforms:
    ///
    /// ```ignore
    /// use gpui_updater_pre::{AppcastSource, EngineConfig, Updater};
    /// use gpui_updater_sparkle::{SparkleDriver, SparkleOptions};
    ///
    /// let updater = cx.new(|cx| match SparkleDriver::load(SparkleOptions::new()) {
    ///     Ok(Some(sparkle)) => Updater::with_driver(sparkle, cx),
    ///     _ => Updater::new(
    ///         AppcastSource::new(FEED_URL),
    ///         EngineConfig::new(current_version).ed25519_public_key(SU_PUBLIC_ED_KEY),
    ///         cx,
    ///     ),
    /// });
    /// ```
    ///
    /// The [`gpui-updater-sparkle`] documentation lists what the bundle needs
    /// and how each method maps to Sparkle. The driver starts at once, and its
    /// [`DriverEvent`]s set the status.
    ///
    /// [Sparkle]: https://sparkle-project.org
    /// [`gpui-updater-sparkle`]: https://docs.rs/gpui-updater-sparkle
    pub fn with_driver<D: UpdateDriver>(mut driver: D, cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<DriverEvent>();
        // Sending fails only once the pump below is gone, i.e. the `Updater`
        // was dropped. Nobody is left to tell, so the event is discarded.
        driver.start(DriverEvents::new(move |event| {
            tx.unbounded_send(event).ok();
        }));
        let events = cx.spawn(async move |this, cx| {
            while let Some(event) = rx.next().await {
                if this
                    .update(cx, |this, cx| this.apply_driver_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            status: UpdateStatus::Idle,
            available: None,
            backend: Backend::Driver {
                driver: Box::new(driver),
                _events: events,
            },
            task: None,
            cancel: None,
        }
    }

    /// What the updater is doing. Read it in `render`; [`UpdateStatus`] lists
    /// what to show in each state.
    #[must_use]
    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    /// The newer release that a [`check`](Self::check) found, with its notes and
    /// its web page:
    ///
    /// ```no_run
    /// # fn show(updater: &gpui::Entity<gpui_updater_pre::Updater>, cx: &gpui::App) {
    /// if let Some(release) = updater.read(cx).available() {
    ///     println!("What is new in {}", release.version);
    ///     println!("{}", release.notes_for("zh-TW").unwrap_or("No release notes."));
    /// }
    /// # }
    /// ```
    ///
    /// A later check that finds nothing newer, or fails, keeps it.
    ///
    /// With a driver this is the release the driver last reported; its asset
    /// and signature fields describe what the driver will install, but the
    /// driver performs the download itself.
    #[must_use]
    pub fn available(&self) -> Option<&Release> {
        self.available.as_ref()
    }

    /// Whether this updater delegates to an external [`UpdateDriver`].
    #[must_use]
    pub fn is_driver_backed(&self) -> bool {
        matches!(self.backend, Backend::Driver { .. })
    }

    /// The driver of type `D`, if this updater was built with
    /// [`with_driver`](Self::with_driver) and that driver is a `D`. Use it to
    /// reach driver-specific settings (such as Sparkle's automatic checks).
    pub fn driver_mut<D: UpdateDriver>(&mut self) -> Option<&mut D> {
        match &mut self.backend {
            Backend::Driver { driver, .. } => (driver.as_mut() as &mut dyn Any).downcast_mut::<D>(),
            Backend::Engine(_) => None,
        }
    }

    fn set_status(&mut self, status: UpdateStatus, cx: &mut Context<Self>) {
        self.status = status;
        cx.notify();
    }

    fn apply_driver_event(&mut self, event: DriverEvent, cx: &mut Context<Self>) {
        let status = match event {
            DriverEvent::Checking => UpdateStatus::Checking,
            DriverEvent::UpToDate => {
                // Unlike an engine check, a driver's "up to date" means it has
                // nothing to install, so `Settled` must not resurrect an
                // earlier release.
                self.available = None;
                UpdateStatus::UpToDate
            }
            DriverEvent::Found(release) => {
                let version = release.version.clone();
                self.available = Some(release);
                UpdateStatus::Available(version)
            }
            DriverEvent::Downloading { downloaded, total } => {
                UpdateStatus::Downloading { downloaded, total }
            }
            DriverEvent::Installing => UpdateStatus::Installing,
            DriverEvent::ReadyToRelaunch(version) => UpdateStatus::Staged(version),
            DriverEvent::Failed(error) => UpdateStatus::Errored(error),
            DriverEvent::Settled => {
                if !self.status.is_busy() {
                    return;
                }
                self.available
                    .as_ref()
                    .map_or(UpdateStatus::Idle, |release| {
                        UpdateStatus::Available(release.version.clone())
                    })
            }
            // `DriverEvent` is non-exhaustive; ignore events this adapter
            // does not know yet.
            _ => return,
        };
        self.set_status(status, cx);
    }

    /// Check for a newer release. The status becomes
    /// [`UpdateStatus::Available`], [`UpdateStatus::UpToDate`], or
    /// [`UpdateStatus::Errored`].
    ///
    /// To check on a schedule, call it from a timer:
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use gpui::{App, Entity};
    /// use gpui_updater_pre::{UpdateStatus, Updater};
    ///
    /// fn check_every_day(updater: &Entity<Updater>, cx: &mut App) {
    ///     let updater = updater.downgrade();
    ///     cx.spawn(async move |cx| {
    ///         loop {
    ///             let checked = updater.update(cx, |updater, cx| {
    ///                 // An update that waits for a restart would be offered again.
    ///                 if !matches!(updater.status(), UpdateStatus::Staged(_)) {
    ///                     updater.check(cx);
    ///                 }
    ///             });
    ///             if checked.is_err() {
    ///                 break; // The entity is gone.
    ///             }
    ///             let day = Duration::from_secs(24 * 60 * 60);
    ///             cx.background_executor().timer(day).await;
    ///         }
    ///     })
    ///     .detach();
    /// }
    /// ```
    ///
    /// With the engine this is a no-op while already busy. With a driver it
    /// forwards to [`UpdateDriver::check`], which may also bring an update
    /// prompt the driver is already showing to the front.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        let engine = match &mut self.backend {
            Backend::Driver { driver, .. } => {
                driver.check();
                return;
            }
            Backend::Engine(engine) => engine.clone(),
        };
        if self.status.is_busy() {
            return;
        }
        self.set_status(UpdateStatus::Checking, cx);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { engine.check() })
                .await;
            this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(Some(release)) => {
                        let version = release.version.clone();
                        this.available = Some(release);
                        this.set_status(UpdateStatus::Available(version), cx);
                    }
                    Ok(None) => this.set_status(UpdateStatus::UpToDate, cx),
                    Err(e) => this.set_status(UpdateStatus::Errored(e.into()), cx),
                }
            })
            .ok();
        }));
    }

    /// Download the available update, verify it, and swap it into place.
    /// With the engine this is a no-op unless a newer release is
    /// [`available`](Self::available).
    ///
    /// On success the status becomes [`UpdateStatus::Staged`] and the app's
    /// restart path is set to the new binary; call [`restart`](Self::restart).
    /// With a driver this forwards to [`UpdateDriver::install`].
    ///
    /// Before it downloads anything, it checks that the app can be replaced
    /// where it is. It fails with [`ErrorKind::Location`] for an app that runs
    /// from a disk image, with [`ErrorKind::Permission`] when the user may not
    /// write to the folder, and with [`ErrorKind::Install`] for a macOS program
    /// outside an `.app` bundle, as under `cargo run`. To find out before offering the update, call
    /// [`UpdateEngine::check_location`].
    ///
    /// Until the restart, the old version runs on the new version's files. To
    /// leave them alone while the app runs, use
    /// [`download_and_install_on_quit`](Self::download_and_install_on_quit).
    pub fn download_and_install(&mut self, cx: &mut Context<Self>) {
        self.start_install(InstallWhen::Now, cx);
    }

    /// Download the available update and verify it now, and swap it into place
    /// when the app quits. The next start then runs the new version.
    ///
    /// The status becomes [`UpdateStatus::Staged`] once the update is ready
    /// next to the installed app, which stays unchanged until then.
    /// [`restart`](Self::restart) installs the update and relaunches into it
    /// at once. Whatever makes GPUI quit the app installs the update, except that
    /// a Windows shutdown or logoff does not install an `.msi`. A crash or
    /// `std::process::exit` installs nothing. The next check then offers it again. Call
    /// [`UpdateEngine::remove_leftovers`] at startup to delete the copy that such
    /// a run leaves behind.
    ///
    /// To update without asking, call it as soon as an update is available:
    ///
    /// ```no_run
    /// use gpui::{App, Entity};
    /// use gpui_updater_pre::{UpdateStatus, Updater};
    ///
    /// fn update_silently(updater: &Entity<Updater>, cx: &mut App) {
    ///     cx.observe(updater, |updater, cx| {
    ///         if matches!(updater.read(cx).status(), UpdateStatus::Available(_)) {
    ///             updater.update(cx, |updater, cx| updater.download_and_install_on_quit(cx));
    ///         }
    ///     })
    ///     .detach();
    /// }
    /// ```
    ///
    /// The staged update belongs to the app: it is installed even if this
    /// entity is dropped first, and a later update from any `Updater` replaces
    /// it. With a driver this forwards to [`UpdateDriver::install`], and the
    /// driver decides when to install.
    pub fn download_and_install_on_quit(&mut self, cx: &mut Context<Self>) {
        self.start_install(InstallWhen::OnQuit, cx);
    }

    fn start_install(&mut self, when: InstallWhen, cx: &mut Context<Self>) {
        let engine = match &mut self.backend {
            Backend::Driver { driver, .. } => {
                driver.install();
                return;
            }
            Backend::Engine(engine) => engine.clone(),
        };
        if self.status.is_busy() {
            return;
        }
        let Some(release) = self.available.clone() else {
            return;
        };
        let cancel = CancelToken::new();
        self.cancel = Some(cancel.clone());
        self.set_status(
            UpdateStatus::Downloading {
                downloaded: 0,
                total: None,
            },
            cx,
        );
        self.task = Some(cx.spawn(async move |this, cx| {
            // The blocking download runs on a background thread and reports
            // progress into shared atomics; this foreground task polls them so
            // the UI updates live without being spammed by every 64 KiB chunk.
            let downloaded = Arc::new(AtomicU64::new(0));
            let total = Arc::new(AtomicU64::new(0)); // 0 = unknown
            let done = Arc::new(AtomicBool::new(false));

            let dl_task = {
                let (engine, release) = (engine.clone(), release.clone());
                let (d, t, fin) = (downloaded.clone(), total.clone(), done.clone());
                cx.background_executor().spawn(async move {
                    let result = engine.download_cancellable(&release, &cancel, |got, tot| {
                        d.store(got, Ordering::Relaxed);
                        t.store(tot.unwrap_or(0), Ordering::Relaxed);
                    });
                    fin.store(true, Ordering::Relaxed);
                    result
                })
            };

            loop {
                let got = downloaded.load(Ordering::Relaxed);
                let tot = total.load(Ordering::Relaxed);
                this.update(cx, |this, cx| {
                    this.set_status(
                        UpdateStatus::Downloading {
                            downloaded: got,
                            total: (tot != 0).then_some(tot),
                        },
                        cx,
                    );
                })
                .ok();
                if done.load(Ordering::Relaxed) {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
            }

            let artifact = match dl_task.await {
                Ok(artifact) => artifact,
                Err(e) => {
                    this.update(cx, |this, cx| {
                        this.task = None;
                        this.cancel = None;
                        this.set_status(download_failed(e, release.version.clone()), cx);
                    })
                    .ok();
                    return;
                }
            };

            // An install cannot be cancelled.
            this.update(cx, |this, cx| {
                this.cancel = None;
                if matches!(when, InstallWhen::Now) {
                    // An older update must not replace this one on quit, even
                    // if this entity is dropped during the install.
                    drop(on_quit::take(cx));
                }
                this.set_status(UpdateStatus::Installing, cx);
            })
            .ok();

            let prepared = {
                let engine = engine.clone();
                cx.background_executor()
                    .spawn(async move {
                        let staged = engine.stage(&artifact)?;
                        Ok::<_, Error>(match when {
                            InstallWhen::Now => Prepared::Installed(staged.finish()?),
                            InstallWhen::OnQuit => Prepared::Staged(staged),
                        })
                    })
                    .await
            };
            this.update(cx, |this, cx| {
                this.task = None;
                this.finish_install(prepared, release.version, cx);
            })
            .ok();
        }));
    }

    /// Report how the install step ended and arrange what follows it.
    fn finish_install(
        &mut self,
        prepared: Result<Prepared>,
        version: Version,
        cx: &mut Context<Self>,
    ) {
        let status = match prepared {
            Ok(Prepared::Staged(staged)) => {
                on_quit::set(staged, cx);
                UpdateStatus::Staged(version)
            }
            Ok(Prepared::Installed(installed)) => {
                if let Some(path) = installed.restart_path {
                    cx.set_restart_path(path);
                }
                UpdateStatus::Staged(version)
            }
            Err(e) => UpdateStatus::Errored(e.into()),
        };
        self.set_status(status, cx);
    }

    /// Stop the download in progress.
    ///
    /// With the engine the download stops at its next checkpoint (see
    /// [`CancelToken`]), removes its partial file, and the status returns to
    /// [`UpdateStatus::Available`]. An install that has started is not
    /// stopped, and a call while nothing is downloading does nothing. With a
    /// driver this forwards to [`UpdateDriver::cancel`].
    pub fn cancel(&mut self, _cx: &mut Context<Self>) {
        match &mut self.backend {
            Backend::Driver { driver, .. } => driver.cancel(),
            Backend::Engine(_) => {
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
            }
        }
    }

    /// Relaunch into the staged update.
    ///
    /// With the engine this uses the restart path set during
    /// [`download_and_install`](Self::download_and_install). An update that
    /// waits for the app to quit
    /// ([`download_and_install_on_quit`](Self::download_and_install_on_quit))
    /// is installed first; if that fails, the status becomes
    /// [`UpdateStatus::Errored`] and the app keeps running. With a driver this
    /// forwards to [`UpdateDriver::relaunch`].
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        match &mut self.backend {
            Backend::Driver { driver, .. } => driver.relaunch(),
            Backend::Engine(_) => match on_quit::finish_for_restart(cx) {
                Ok(()) => cx.restart(),
                Err(e) => self.set_status(UpdateStatus::Errored(e.into()), cx),
            },
        }
    }
}

/// The status after a download that failed with `error`. Cancelling is not a
/// failure: the update is still there to download.
fn download_failed(error: Error, version: Version) -> UpdateStatus {
    if error.kind() == ErrorKind::Cancelled {
        UpdateStatus::Available(version)
    } else {
        UpdateStatus::Errored(error.into())
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        // Dropping the entity drops its foreground task, but the blocking
        // download runs on a background thread and only stops when told to.
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests;
