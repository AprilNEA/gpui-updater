
Give your app a "Check for updates" button. An [`Updater`] entity finds a
newer release, downloads it, verifies its signature, and replaces the
installed app. The work runs in the background, and your view renders again
whenever the status changes.

![Three states of one window: an update is available, it downloads, and it is ready to restart](https://raw.githubusercontent.com/AprilNEA/gpui-updater/master/docs/update-button.png)

Releases can come from GitHub, from a JSON file on any web host, or from a
[Sparkle] appcast.

| Platform | Installs | Checks, besides your own signature |
| --- | --- | --- |
| macOS | `.dmg` | The update is signed by the same Apple developer team as the installed app |
| Windows | `.msi`, `.exe` | The update is signed by the same Authenticode publisher as the installed app |
| Linux | `.tar.gz`, `.AppImage` | None |

[Sparkle]: https://sparkle-project.org

# Install

```toml
[dependencies]
gpui = { package = "gpui-pre", version = "0.3.4" }
gpui_platform = { package = "gpui-pre-platform", version = "0.3.4", features = ["font-kit", "wayland", "x11"] }
gpui-updater-pre = "0.5"
```

| Your app uses | Depend on |
| --- | --- |
| `gpui-pre` | `gpui-updater-pre`, this crate |
| `gpui` 0.3 | [`gpui-updater`](https://docs.rs/gpui-updater), which has the same API |
| No GPUI | [`gpui-updater-core`](https://docs.rs/gpui-updater-core), the same steps as blocking calls |

# Example

This is a whole program: one button that checks, installs, cancels, and
restarts. It reads the real releases of [OpenLogi] and accepts only files
signed with OpenLogi's key.

[OpenLogi]: https://github.com/AprilNEA/OpenLogi
