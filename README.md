# Local Tugboat

Local Tugboat ("Tugboat") syncs photos and files between your Android phone and Windows PC over your own Wi-Fi only. Files are temporary by default.

## Download

- Windows: installer from https://github.com/Page011/LocalTugboat/releases/latest
  (the installer is not code-signed yet; Windows may warn: More info > Run anyway)
- Android: Google Play, coming soon

The Windows app updates itself: once a day it checks GitHub for a newer version and offers it with an Install button (Windows asks for administrator rights). To turn the check off, clear Check for updates in Settings. The Android app updates through Google Play.

## Requirements

- A Windows PC (64-bit). The installer asks for administrator rights.
- A 64-bit Android phone running Android 12 or newer.
- Both on the same Wi-Fi network, one that lets devices talk to each other.

## Link your phone

1. Install Tugboat on the PC and on the phone.
2. On the PC, click Link phone, then Show QR code. On the phone, scan it.
3. Check that both screens show the same 6-digit code, then click Link on the PC.

One phone can link up to 5 PCs. More in the [help page](https://page011.github.io/LocalTugboat/help.html).

## Stays on your network

Phone and PC talk only to each other over your local network. There is no cloud, no relay and no account. The Windows app's only internet use is the daily update check from GitHub: an ordinary HTTPS request that sends nothing about you or your files, and that you can turn off in Settings. The Android app makes no internet connections. The Windows installer may download Microsoft's WebView2 runtime during install.

- Privacy: https://page011.github.io/LocalTugboat/privacy.html
- Help: https://page011.github.io/LocalTugboat/help.html
- Website: https://page011.github.io/LocalTugboat/

## For maintainers

### Make a release

Before the first release, and whenever the secrets are missing: set up the update key (next section). When a tag is pushed, the workflow fails before the build if either of the two secrets `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` is empty or if the public key in `tauri.conf.json` is still the placeholder. It also fails, before the draft is made, if the signature does not verify against that public key (the secret key is from a different key pair).

1. Set the same version in `apps/desktop/src-tauri/tauri.conf.json`, `apps/desktop/package.json` and `[workspace.package]` in the root `Cargo.toml` (the desktop crate inherits it). Run `cargo check -p tugboat-desktop` so `Cargo.lock` updates, and commit all four files.
2. Commit to `main` and push `main` first. Then tag `vX.Y.Z` on that commit and push the tag (a tag pushed before its commit is on `main` on GitHub fails the run after the full build; push `main`, then use "Re-run failed jobs").
3. GitHub Actions (`.github/workflows/release.yml`) runs the checks, builds the installer, signs it in a separate job that builds nothing (the build job never gets the key), and creates a draft release with the installer, its `.sha256` file and `latest.json` (the file the app's update check reads; leave it attached). The run fails if the tag and the three versions differ, if the tag is not on `main`, if the tag was moved during the run, or if `Cargo.lock` is out of date.
4. Check the draft release and its installer, then publish it. Installed PCs find the new version once the release is published (a draft is invisible to them) and normally check once a day. A tag with a suffix (`v0.4.0-rc.1`) is made as a pre-release: installed PCs never receive it unless you untick the pre-release box.

The Android version (`versionName` and `versionCode` in `apps/android/app/build.gradle.kts`) is set separately; the workflow does not check it.

To test the build on GitHub without a tag, run the workflow manually (Actions, Release, Run workflow); the installer is kept as a workflow artifact. Only a pushed tag gets the signing secrets, so that installer is unsigned and there is no `latest.json`, even if you start the run on a tag.

### Update key

The Windows app only installs an update that is signed with the update key. Make it once:

1. In `apps/desktop` run `bun run tauri signer generate -w <path>\tugboat-update.key`. Type a password at the prompt (do not leave it empty). It writes the private key to that file and the public key to `<path>\tugboat-update.key.pub`.
2. Put the contents of the `.pub` file in `plugins.updater.pubkey` in `apps/desktop/src-tauri/tauri.conf.json`, replacing `UPDATER_PUBKEY_MISSING`, and commit it. While the placeholder is there, the app never checks for updates.
3. On GitHub, Settings, Secrets and variables, Actions, add the secrets `TAURI_SIGNING_PRIVATE_KEY` (the contents of the private key file) and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` (the password).
4. Keep the private key file and the password safe, outside the repository. If either is lost, installed PCs can never update automatically again: they trust only this key, so everyone would have to install a new version by hand.

### Build from source

Needs Bun and Rust (see `RUST_VERSION` and `BUN_VERSION` in the release workflow for the pinned versions).

- Windows: also needs the Visual Studio C++ Build Tools (MSVC Rust target). In `apps/desktop` run `bun install`, then `bun run tauri build`. The installer lands in `target/release/bundle/nsis`. The build also signs the installer for the update check, so it needs the real public key in `tauri.conf.json` and `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` in your environment (see Update key above). Without them it ends with an error after writing the installer. For a local test build that is not meant for updates, switch the signing off, in Git Bash: `bun run tauri build --config '{"bundle":{"createUpdaterArtifacts":false}}'` (in `cmd.exe`: `--config "{\"bundle\":{\"createUpdaterArtifacts\":false}}"`).
- Android: needs the Android SDK with platform 37 (Gradle finds it through `ANDROID_HOME` or `sdk.dir` in `apps/android/local.properties`; Android Studio's SDK Manager installs it), the Rust targets `aarch64-linux-android` and `x86_64-linux-android`, `cargo-ndk`, NDK 30.0.16248370 (`ANDROID_NDK_HOME`, the default used by `build-rust.cmd`) and JDK 17. Run `apps/android/build-rust.cmd` (it builds the Windows host library first, so the Visual Studio C++ Build Tools are needed here too), then `gradlew.bat bundleRelease` in `apps/android`. The bundle is unsigned: sign it before uploading to Google Play.

## Licence

Apache-2.0, see `LICENSE`.
