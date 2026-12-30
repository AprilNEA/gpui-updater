
For your own app, change the repository, the parts of the file name, and the
public key.

To run it, clone the [repository] and use
`cargo run -p gpui-updater-pre --example update_button`. On Linux the check then
reports that no file matches, because OpenLogi publishes no `.tar.gz`. Try
*Install* in a packaged app. Under `cargo run`, macOS has no `.app` to replace,
so it shows an error, and on Windows the `.msi` installs OpenLogi itself.

[repository]: https://github.com/AprilNEA/gpui-updater

# Publish a release

The example expects a GitHub release with an installer for each platform, a
signature next to each installer, and one file of checksums:

```text
OpenLogi-v0.9.0-macos-arm64.dmg
OpenLogi-v0.9.0-macos-arm64.dmg.minisig
OpenLogi-v0.9.0-windows-x86_64.msi
OpenLogi-v0.9.0-windows-x86_64.msi.minisig
SHA256SUMS
```

[`gpui-updater-release`] makes the key and the signatures:

```sh
cargo install gpui-updater-release --features cli --locked

# Once. Keep the file secret; the command prints the public key for your app.
gpui-updater-release keys generate-minisign --out minisign.key

# For each release, with the installers in dist/.
export MINISIGN_SECRET_KEY="$(cat minisign.key)"
gpui-updater-release sign minisign --version v1.2.3 dist/*
(cd dist && shasum -a 256 * > SHA256SUMS)
```

**Keep [`Verification::Strict`].** The default, [`Verification::BestEffort`],
also installs releases that have no signature.

[`gpui-updater-release`]: https://github.com/AprilNEA/gpui-updater/tree/master/crates/gpui-updater-release

# Next steps

| To | Read |
| --- | --- |
| Host releases on S3, R2, or a CDN, or read a Sparkle appcast | [`source`] |
| Rotate keys, or stop old releases from being replayed | [`verify`] |
| Decide what to show in each state | [`UpdateStatus`] and [`ErrorKind`] |
| Check on a schedule | [`Updater::check`] |
| Install silently when the app quits | [`Updater::download_and_install_on_quit`] |
| Show what is new, in the user's language | [`Updater::available`] |
| Leave updates to Homebrew, apt, or an app store | [`install`](install#installs-a-package-manager-owns) |
| Download only what changed | [`gpui_updater_core::delta`](https://docs.rs/gpui-updater-core/latest/gpui_updater_core/delta/index.html) |
| Let Sparkle run the whole update on macOS | [`Updater::with_driver`] |

Every public item of [`gpui_updater_core`] is also available from this crate.
The list below shows the ones most apps name.
