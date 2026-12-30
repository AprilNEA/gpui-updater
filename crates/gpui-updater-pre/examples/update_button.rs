use std::env::consts::{ARCH, OS};

use gpui::{
    Bounds, ClickEvent, Context, Entity, Window, WindowBounds, WindowOptions, div, prelude::*, px,
    size,
};
use gpui_updater_pre::{EngineConfig, GitHubSource, UpdateStatus, Updater, Verification, Version};

struct UpdatePanel {
    updater: Entity<Updater>,
}

impl UpdatePanel {
    fn new(current: Version, cx: &mut Context<Self>) -> Self {
        let source = GitHubSource::new("AprilNEA", "OpenLogi")
            .asset_patterns(installer())
            .with_checksums("SHA256SUMS")
            .with_minisig();
        let config = EngineConfig::new(current)
            .minisign_public_key("RWRRkFtw+rqkvTlCTGKUszSE5dX9CK1teaQD45jO4P9rYlWLO4/nHVUF")
            .verification(Verification::Strict);
        let updater = cx.new(|cx| Updater::new(source, config, cx));
        // Render again whenever the status changes.
        cx.observe(&updater, |_, _, cx| cx.notify()).detach();
        Self { updater }
    }

    fn on_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.updater.update(cx, |u, cx| match u.status() {
            UpdateStatus::Available(_) => u.download_and_install(cx),
            UpdateStatus::Downloading { .. } => u.cancel(cx),
            UpdateStatus::Staged(_) => u.restart(cx),
            _ => u.check(cx),
        });
    }
}

impl Render for UpdatePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (message, button) = match self.updater.read(cx).status() {
            UpdateStatus::Checking => ("Checking for updates…".into(), None),
            UpdateStatus::UpToDate => ("You are up to date.".into(), Some("Check again")),
            UpdateStatus::Available(v) => (format!("Version {v} is available."), Some("Install")),
            UpdateStatus::Downloading { downloaded, total } => {
                let percent = total.map_or(0, |total| downloaded * 100 / total.max(1));
                (format!("Downloading… {percent}%"), Some("Cancel"))
            }
            UpdateStatus::Installing => ("Installing…".into(), None),
            UpdateStatus::Staged(v) => (format!("Version {v} is ready."), Some("Restart")),
            UpdateStatus::Errored(error) => (error.to_string(), Some("Try again")),
            _ => ("Not checked yet.".into(), Some("Check for updates")),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(gpui::white())
            .child(message)
            .children(button.map(|label| {
                div()
                    .id("update")
                    .px_4()
                    .py_1()
                    .rounded_md()
                    .bg(gpui::black())
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .on_click(cx.listener(Self::on_click))
                    .child(label)
            }))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    gpui_platform::application().run(move |cx| {
        let bounds = Bounds::centered(None, size(px(320.), px(160.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        // From gpui-pre 0.3.16 this is a `Task`: call `.detach_and_log_err(cx)` on it.
        let window = cx.open_window(options, |_, cx| cx.new(|cx| UpdatePanel::new(current, cx)));
        if let Err(error) = window {
            eprintln!("could not open the window: {error}");
        }
    });
    Ok(())
}

/// The installer for this computer has all of these in its name, as in
/// `OpenLogi-v0.9.0-macos-arm64.dmg`.
fn installer() -> Vec<String> {
    let arch = if ARCH == "aarch64" { "arm64" } else { ARCH };
    let format = match OS {
        "macos" => ".dmg",
        "windows" => ".msi",
        _ => ".tar.gz",
    };
    [OS, arch, format].map(String::from).to_vec()
}
