use super::*;
use gpui::{AppContext as _, Entity, TestAppContext};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

struct Source {
    results: Mutex<VecDeque<Result<Release>>>,
    calls: Arc<AtomicUsize>,
}

impl UpdateSource for Source {
    fn fetch_latest(&self) -> Result<Release> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.results.lock().unwrap().pop_front().unwrap()
    }
}

fn release(version: u64) -> Release {
    Release::new(
        Version::new(version, 0, 0),
        Asset::new("update.tar.gz", "https://unused.invalid", 0),
    )
    .with_notes("fixture notes")
}

fn updater(
    cx: &mut TestAppContext,
    results: Vec<Result<Release>>,
    config: EngineConfig,
) -> (Entity<Updater>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let source = Source {
        results: Mutex::new(results.into()),
        calls: calls.clone(),
    };
    (cx.new(|cx| Updater::new(source, config, cx)), calls)
}

fn observe(cx: &TestAppContext, updater: &Entity<Updater>) -> Rc<RefCell<Vec<UpdateStatus>>> {
    let states = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        cx.observe(updater, {
            let states = states.clone();
            move |entity, cx| states.borrow_mut().push(entity.read(cx).status().clone())
        })
        .detach();
    });
    states
}

#[gpui::test]
fn check_notifies_and_busy_requests_do_not_duplicate(cx: &mut TestAppContext) {
    let (updater, calls) = updater(
        cx,
        vec![
            Ok(release(2)),
            Ok(release(1)),
            Err(Error::Parse("broken".into())),
        ],
        EngineConfig::new(Version::new(1, 0, 0)),
    );
    let states = observe(cx, &updater);
    cx.read(|cx| assert_eq!(updater.read(cx).status(), &UpdateStatus::Idle));
    updater.update(cx, super::Updater::download_and_install);
    assert!(states.borrow().is_empty());
    updater.update(cx, super::Updater::check);
    assert_eq!(*states.borrow(), vec![UpdateStatus::Checking]);
    updater.update(cx, |u, cx| {
        u.check(cx);
        u.download_and_install(cx);
    });
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cx.read(|cx| {
        assert_eq!(
            updater.read(cx).available().unwrap().notes.as_deref(),
            Some("fixture notes")
        );
        assert!(updater.read(cx).task.is_none());
    });

    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        *states.borrow(),
        vec![
            UpdateStatus::Checking,
            UpdateStatus::Available(Version::new(2, 0, 0)),
            UpdateStatus::Checking,
            UpdateStatus::UpToDate,
            UpdateStatus::Checking,
            UpdateStatus::Errored(UpdateError::new(
                ErrorKind::Metadata,
                "failed to parse release metadata: broken"
            )),
        ]
    );
    // Preserve the existing API: unsuccessful/no-newer checks do not clear
    // the previously available release, and a finished task is released.
    cx.read(|cx| {
        assert_eq!(
            updater.read(cx).available().unwrap().version,
            Version::new(2, 0, 0)
        );
        assert!(updater.read(cx).task.is_none());
    });
}

#[gpui::test]
fn dropping_before_poll_cancels_the_check(cx: &mut TestAppContext) {
    let (updater, calls) = updater(
        cx,
        vec![Ok(release(2))],
        EngineConfig::new(Version::new(1, 0, 0)),
    );
    let weak = updater.downgrade();
    updater.update(cx, super::Updater::check);
    drop(updater);
    cx.update(|_| {});
    cx.run_until_parked();
    assert!(weak.upgrade().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// The server thread performs only socket I/O. GPUI work stays on its seeded
// deterministic executor; no sleeps, live URLs, or application paths are used.
fn serve(body: Vec<u8>, content_length: bool) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/update.tar.gz", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n").unwrap();
        if content_length {
            write!(stream, "Content-Length: {}\r\n", body.len()).unwrap();
        }
        stream.write_all(b"\r\n").unwrap();
        stream.write_all(&body).unwrap();
    });
    (url, server)
}

#[cfg(target_os = "linux")]
fn tarball(dir: &std::path::Path) -> Vec<u8> {
    let payload = dir.join("payload");
    std::fs::create_dir(&payload).unwrap();
    std::fs::write(payload.join("demo"), b"new executable fixture").unwrap();
    let archive = dir.join("fixture.tar.gz");
    assert!(
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(payload)
            .arg("demo")
            .status()
            .unwrap()
            .success()
    );
    std::fs::read(archive).unwrap()
}

#[cfg(target_os = "linux")]
#[gpui::test]
async fn download_samples_progress_installs_and_releases_task(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::write(&root, b"old").unwrap();
    let body = tarball(dir.path());
    let length = body.len() as u64;
    let (url, server) = serve(body, true);
    let mut latest = release(3);
    latest.asset.url = url;
    let config = EngineConfig::new(Version::new(1, 0, 0))
        .download_dir(dir.path().join("downloads"))
        .install_root(&root);
    let (updater, calls) = updater(cx, vec![Ok(latest)], config);
    let states = observe(cx, &updater);
    // Exercise the busy guard during Installing, not just during Checking.
    cx.update(|cx| {
        cx.observe(&updater, |entity, cx| {
            if entity.read(cx).status() == &UpdateStatus::Installing {
                entity.update(cx, |u, cx| {
                    u.check(cx);
                    u.download_and_install(cx);
                });
            }
        })
        .detach();
    });
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install);
    updater.update(cx, |u, cx| {
        u.check(cx);
        u.download_and_install(cx);
    });
    cx.run_until_parked();
    server.join().unwrap();
    assert_eq!(std::fs::read(&root).unwrap(), b"old");
    cx.executor().advance_clock(Duration::from_millis(119));
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            updater.read(cx).status(),
            &UpdateStatus::Downloading {
                downloaded: 0,
                total: None
            }
        );
    });
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            updater.read(cx).status(),
            &UpdateStatus::Staged(Version::new(3, 0, 0))
        );
        assert!(updater.read(cx).task.is_none());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let states = states.borrow();
        assert!(states.contains(&UpdateStatus::Downloading {
            downloaded: length,
            total: Some(length)
        }));
        assert!(states.contains(&UpdateStatus::Installing));
        assert_eq!(
            states.last(),
            Some(&UpdateStatus::Staged(Version::new(3, 0, 0)))
        );
    }
    assert_eq!(std::fs::read(&root).unwrap(), b"new executable fixture");
    // gpui-pre exposes the fake platform's restart request. This never
    // launches the fixture or restarts this test process.
    let restart = cx.expect_restart();
    updater.update(cx, super::Updater::restart);
    let (path, arguments) = restart.await.unwrap();
    assert_eq!(path, Some(root.clone()));
    assert_eq!(arguments, [] as [std::ffi::OsString; 0]);
    drop(updater);
    cx.update(|_| {});
    // Entity/task drop is not installation rollback.
    assert_eq!(std::fs::read(&root).unwrap(), b"new executable fixture");
}

#[gpui::test]
fn unknown_length_and_verification_error_notify_without_install(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("never-replace.app");
    std::fs::write(&root, b"old").unwrap();
    let (url, server) = serve(b"abc".to_vec(), false);
    let mut latest = release(2);
    latest.asset.url = url;
    latest.sha256 = Some("deadbeef".into());
    let (updater, _) = updater(
        cx,
        vec![Ok(latest)],
        EngineConfig::new(Version::new(1, 0, 0))
            .verification(Verification::Checksum)
            .download_dir(dir.path().join("downloads"))
            .install_root(&root),
    );
    let states = observe(cx, &updater);
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install);
    cx.run_until_parked();
    server.join().unwrap();
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    assert!(states.borrow().contains(&UpdateStatus::Downloading {
        downloaded: 3,
        total: None
    }));
    cx.read(|cx| {
        assert_eq!(updater.read(cx).status(), &UpdateStatus::Errored(UpdateError::new(
                ErrorKind::Verification,
                "checksum mismatch: expected deadbeef, got ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            ))
        );
        assert_eq!(states.borrow().last(), Some(updater.read(cx).status()));
        assert!(updater.read(cx).task.is_none());
    });
    assert!(!states.borrow().contains(&UpdateStatus::Installing));
    assert_eq!(std::fs::read(root).unwrap(), b"old");
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn install_error_notifies_and_preserves_target(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::write(&root, b"old").unwrap();
    let (url, server) = serve(b"not a tarball".to_vec(), true);
    let mut latest = release(2);
    latest.asset.url = url;
    let (updater, _) = updater(
        cx,
        vec![Ok(latest)],
        EngineConfig::new(Version::new(1, 0, 0))
            .download_dir(dir.path().join("downloads"))
            .install_root(&root),
    );
    let states = observe(cx, &updater);
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install);
    cx.run_until_parked();
    server.join().unwrap();
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    assert!(states.borrow().contains(&UpdateStatus::Installing));
    cx.read(|cx| {
        assert!(matches!(updater.read(cx).status(), UpdateStatus::Errored(error) if error.kind() == ErrorKind::Install && error.message().starts_with("install failed: tar extract failed:")));
        assert_eq!(states.borrow().last(), Some(updater.read(cx).status()));
        assert!(updater.read(cx).task.is_none());
    });
    assert_eq!(std::fs::read(root).unwrap(), b"old");
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn dropping_during_progress_stops_foreground_but_keeps_download(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::write(&root, b"old").unwrap();
    let body = tarball(dir.path());
    let (url, server) = serve(body.clone(), true);
    let mut latest = release(2);
    latest.asset.url = url;
    let downloads = dir.path().join("downloads");
    let (updater, _) = updater(
        cx,
        vec![Ok(latest)],
        EngineConfig::new(Version::new(1, 0, 0))
            .download_dir(&downloads)
            .install_root(&root),
    );
    let states = observe(cx, &updater);
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install);
    cx.run_until_parked();
    server.join().unwrap();
    let weak = updater.downgrade();
    cx.read(|cx| assert!(updater.read(cx).task.is_some()));
    let notifications = states.borrow().len();
    drop(updater);
    cx.update(|_| {});
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(weak.upgrade().is_none());
    assert_eq!(states.borrow().len(), notifications);
    assert_eq!(std::fs::read(root).unwrap(), b"old");
    assert_eq!(
        std::fs::read(downloads.join("update.tar.gz")).unwrap(),
        body
    );
    // The download finished before the drop, so its file stays; a drop during
    // the download would cancel it. A synchronous install already running
    // cannot be interrupted or rolled back by dropping Task.
}

#[gpui::test]
fn cancel_returns_the_download_to_available(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (updater, _) = updater(
        cx,
        vec![Ok(release(2))],
        EngineConfig::new(Version::new(1, 0, 0)).download_dir(dir.path().join("downloads")),
    );
    // Nothing is downloading yet, so this changes nothing.
    updater.update(cx, super::Updater::cancel);
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    let states = observe(cx, &updater);
    updater.update(cx, |u, cx| {
        u.download_and_install(cx);
        // The background download has not run yet, so it never connects.
        u.cancel(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    cx.read(|cx| {
        let u = updater.read(cx);
        assert_eq!(u.status(), &UpdateStatus::Available(Version::new(2, 0, 0)));
        assert_eq!(u.available().unwrap().version, Version::new(2, 0, 0));
        assert!(u.task.is_none());
        assert!(u.cancel.is_none());
    });
    let states = states.borrow();
    assert!(
        !states.iter().any(|s| matches!(s, UpdateStatus::Errored(_))),
        "{states:?}"
    );
    assert!(!states.contains(&UpdateStatus::Installing));
}

/// Download the update that the next check finds, to install on quit.
#[cfg(target_os = "linux")]
fn stage_on_quit(cx: &mut TestAppContext, updater: &Entity<Updater>) {
    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install_on_quit);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
}

/// An updater for the app `root` that finds versions 2, 3, and so on, one per
/// archive in `bodies`.
#[cfg(target_os = "linux")]
fn served(
    cx: &mut TestAppContext,
    root: &std::path::Path,
    bodies: Vec<Vec<u8>>,
) -> Entity<Updater> {
    let releases = (2..).zip(bodies).map(|(version, body)| {
        let mut latest = release(version);
        latest.asset.url = serve(body, true).0;
        Ok(latest)
    });
    updater(
        cx,
        releases.collect(),
        EngineConfig::new(Version::new(1, 0, 0)).install_root(root),
    )
    .0
}

/// The names in the directory of the app `root`.
#[cfg(target_os = "linux")]
fn beside(root: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(root.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn installs_on_quit_after_the_entity_is_gone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("apps/demo");
    std::fs::create_dir(root.parent().unwrap()).unwrap();
    std::fs::write(&root, b"old").unwrap();
    let updater = served(cx, &root, vec![tarball(dir.path())]);
    stage_on_quit(cx, &updater);
    cx.read(|cx| {
        assert_eq!(
            updater.read(cx).status(),
            &UpdateStatus::Staged(Version::new(2, 0, 0))
        );
    });
    // As when the app quits because its last window, which held it, closed.
    drop(updater);
    cx.update(|_| {});
    assert_eq!(std::fs::read(&root).unwrap(), b"old");

    cx.quit();
    assert_eq!(std::fs::read(&root).unwrap(), b"new executable fixture");
    assert_eq!(beside(&root), ["demo"]);
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn installing_now_discards_an_older_update_staged_for_quit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("apps/demo");
    std::fs::create_dir(root.parent().unwrap()).unwrap();
    std::fs::write(&root, b"old").unwrap();
    let newer = tempfile::tempdir().unwrap();
    std::fs::create_dir(newer.path().join("bin")).unwrap();
    std::fs::write(newer.path().join("bin/demo"), b"newer").unwrap();
    let archive = newer.path().join("newer.tar.gz");
    assert!(
        std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(newer.path().join("bin"))
            .arg("demo")
            .status()
            .unwrap()
            .success()
    );
    let bodies = vec![tarball(dir.path()), std::fs::read(archive).unwrap()];
    let updater = served(cx, &root, bodies);
    stage_on_quit(cx, &updater);

    updater.update(cx, super::Updater::check);
    cx.run_until_parked();
    updater.update(cx, super::Updater::download_and_install);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(120));
    cx.run_until_parked();
    assert_eq!(std::fs::read(&root).unwrap(), b"newer");

    cx.quit();
    assert_eq!(std::fs::read(&root).unwrap(), b"newer");
    assert_eq!(beside(&root), ["demo"]);
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn a_failed_restart_install_keeps_the_app_running(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::write(&root, b"old").unwrap();
    let updater = served(cx, &root, vec![tarball(dir.path())]);
    stage_on_quit(cx, &updater);
    let restarted = Rc::new(RefCell::new(false));
    cx.update(|cx| {
        let restarted = restarted.clone();
        cx.on_app_restart(move |_| *restarted.borrow_mut() = true)
            .detach();
    });
    // The user uninstalled the app while it ran.
    std::fs::remove_file(&root).unwrap();
    updater.update(cx, super::Updater::restart);
    cx.read(|cx| {
        assert!(matches!(
            updater.read(cx).status(),
            UpdateStatus::Errored(error) if error.kind() == ErrorKind::Install
        ));
    });
    assert!(!*restarted.borrow());
    assert!(!root.exists());
}

#[cfg(target_os = "linux")]
#[gpui::test]
async fn restart_installs_the_update_staged_for_quit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("demo");
    std::fs::write(&root, b"old").unwrap();
    // `Updater::restart`, and an app that restarts itself.
    let restarts: [fn(&mut Updater, &mut Context<Updater>); 2] =
        [super::Updater::restart, |_, cx| cx.restart()];
    let updater = served(cx, &root, vec![tarball(dir.path()); 2]);
    for request in restarts {
        std::fs::write(&root, b"old").unwrap();
        stage_on_quit(cx, &updater);
        assert_eq!(std::fs::read(&root).unwrap(), b"old");
        let restart = cx.expect_restart();
        updater.update(cx, request);
        assert_eq!(restart.await.unwrap().0, Some(root.clone()));
        assert_eq!(std::fs::read(&root).unwrap(), b"new executable fixture");
    }
}

/// Records the calls an `Updater` forwards; the test emits events through the
/// handle it was started with.
#[derive(Default)]
struct FakeDriver {
    events: Rc<RefCell<Option<DriverEvents>>>,
    calls: Rc<RefCell<Vec<&'static str>>>,
}

impl UpdateDriver for FakeDriver {
    fn start(&mut self, events: DriverEvents) {
        *self.events.borrow_mut() = Some(events);
        self.calls.borrow_mut().push("start");
    }

    fn check(&mut self) {
        self.calls.borrow_mut().push("check");
    }

    fn install(&mut self) {
        self.calls.borrow_mut().push("install");
    }

    fn relaunch(&mut self) {
        self.calls.borrow_mut().push("relaunch");
    }

    fn cancel(&mut self) {
        self.calls.borrow_mut().push("cancel");
    }
}

type Calls = Rc<RefCell<Vec<&'static str>>>;

fn driven(cx: &mut TestAppContext) -> (Entity<Updater>, DriverEvents, Calls) {
    let driver = FakeDriver::default();
    let (events, calls) = (driver.events.clone(), driver.calls.clone());
    let updater = cx.new(|cx| Updater::with_driver(driver, cx));
    let events = events.borrow().clone().unwrap();
    (updater, events, calls)
}

#[gpui::test]
fn driver_is_started_and_calls_are_forwarded_even_while_busy(cx: &mut TestAppContext) {
    let (updater, events, calls) = driven(cx);
    events.emit(DriverEvent::Checking);
    cx.run_until_parked();
    updater.update(cx, |u, cx| {
        u.check(cx);
        u.download_and_install(cx);
        u.restart(cx);
        u.cancel(cx);
    });
    assert_eq!(
        *calls.borrow(),
        ["start", "check", "install", "relaunch", "cancel"]
    );
    cx.read(|cx| {
        let u = updater.read(cx);
        assert!(u.is_driver_backed());
        assert!(u.task.is_none());
        assert_eq!(u.status(), &UpdateStatus::Checking);
    });
}

#[gpui::test]
fn driver_events_map_onto_status(cx: &mut TestAppContext) {
    let (updater, events, _) = driven(cx);
    let states = observe(cx, &updater);
    for event in [
        DriverEvent::Checking,
        DriverEvent::Found(release(2)),
        DriverEvent::Downloading {
            downloaded: 0,
            total: None,
        },
        DriverEvent::Installing,
        DriverEvent::ReadyToRelaunch(Version::new(2, 0, 0)),
        DriverEvent::Failed(UpdateError::new(ErrorKind::Network, "fixture failure")),
        DriverEvent::UpToDate,
    ] {
        events.emit(event);
        cx.run_until_parked();
    }
    assert_eq!(
        *states.borrow(),
        vec![
            UpdateStatus::Checking,
            UpdateStatus::Available(Version::new(2, 0, 0)),
            UpdateStatus::Downloading {
                downloaded: 0,
                total: None,
            },
            UpdateStatus::Installing,
            UpdateStatus::Staged(Version::new(2, 0, 0)),
            UpdateStatus::Errored(UpdateError::new(ErrorKind::Network, "fixture failure")),
            UpdateStatus::UpToDate,
        ]
    );
    // A driver's "up to date" forgets the earlier release.
    cx.read(|cx| assert!(updater.read(cx).available().is_none()));
}

#[gpui::test]
fn settled_returns_to_idle_or_the_known_update(cx: &mut TestAppContext) {
    let (updater, events, _) = driven(cx);
    let states = observe(cx, &updater);
    for event in [
        // Not busy: ignored.
        DriverEvent::Settled,
        // A check that found nothing (e.g. dismissed): back to idle.
        DriverEvent::Checking,
        DriverEvent::Settled,
        // A cancelled download: the update is still available.
        DriverEvent::Found(release(3)),
        DriverEvent::Downloading {
            downloaded: 0,
            total: None,
        },
        DriverEvent::Settled,
        // Not busy any more: ignored.
        DriverEvent::Settled,
    ] {
        events.emit(event);
        cx.run_until_parked();
    }
    assert_eq!(
        *states.borrow(),
        vec![
            UpdateStatus::Checking,
            UpdateStatus::Idle,
            UpdateStatus::Available(Version::new(3, 0, 0)),
            UpdateStatus::Downloading {
                downloaded: 0,
                total: None,
            },
            UpdateStatus::Available(Version::new(3, 0, 0)),
        ]
    );
}

#[gpui::test]
fn driver_mut_reaches_only_the_concrete_driver(cx: &mut TestAppContext) {
    let (driven_updater, _, calls) = driven(cx);
    driven_updater.update(cx, |u, _| {
        u.driver_mut::<FakeDriver>()
            .unwrap()
            .calls
            .borrow_mut()
            .push("downcast");
    });
    assert_eq!(*calls.borrow(), ["start", "downcast"]);

    let (engine_updater, _) = updater(cx, Vec::new(), EngineConfig::new(Version::new(1, 0, 0)));
    engine_updater.update(cx, |u, _| {
        assert!(!u.is_driver_backed());
        assert!(u.driver_mut::<FakeDriver>().is_none());
    });
}

#[gpui::test]
fn driver_events_after_drop_are_discarded(cx: &mut TestAppContext) {
    let (updater, events, _) = driven(cx);
    drop(updater);
    cx.run_until_parked();
    events.emit(DriverEvent::Checking);
    cx.run_until_parked();
}

#[test]
fn entity_handle_stays_send_and_sync() {
    // `Updater` may hold a main-thread-only driver (Sparkle's, for example), so
    // it is neither `Send` nor `Sync`. The `Entity<Updater>` handle still is.
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Entity<Updater>>();
}
