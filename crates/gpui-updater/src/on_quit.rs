//! The update that goes into place when the app quits.

use gpui::{App, Global};
use gpui_updater_core::{Result, StagedInstall};

/// The staged update, if any. It belongs to the app and not to an
/// [`Updater`](crate::Updater): an app that quits when its last window closes
/// may have dropped the window's entities by then.
struct Pending(Option<StagedInstall>);

impl Global for Pending {}

/// Install `staged` when the app quits, in place of any earlier update.
pub(crate) fn set(staged: StagedInstall, cx: &mut App) {
    if !cx.has_global::<Pending>() {
        // For an app that calls `App::restart` itself. After
        // `Updater::restart`, nothing is pending any more.
        cx.on_app_restart(|cx| log_failure(finish_for_restart(cx)))
            .detach();
        // GPUI cuts off the returned future after a moment but not this
        // closure, so the update goes into place in the closure.
        cx.on_app_quit(|cx| {
            if let Some(staged) = take(cx) {
                log_failure(staged.finish_on_quit());
            }
            async {}
        })
        .detach();
    }
    cx.set_global(Pending(Some(staged)));
}

/// Install the pending update, if any, now and make [`App::restart`] launch it.
pub(crate) fn finish_for_restart(cx: &mut App) -> Result<()> {
    if let Some(staged) = take(cx)
        && let Some(path) = staged.finish()?.restart_path
    {
        cx.set_restart_path(path);
    }
    Ok(())
}

/// Remove the pending update. Dropping it deletes its files.
pub(crate) fn take(cx: &mut App) -> Option<StagedInstall> {
    if cx.has_global::<Pending>() {
        cx.global_mut::<Pending>().0.take()
    } else {
        None
    }
}

/// The app is about to exit, so nobody is left to show the error to. The next
/// check offers the update again.
fn log_failure(result: Result<()>) {
    if let Err(error) = result {
        tracing::error!(%error, "could not install the update while quitting");
    }
}
