# Patch updates (0.4.1 and later)

How a small fix reaches installed copies of REPLAYX through the in-app updater, without shipping unrelated work. 0.4.1 is the first: NVIDIA Overlay compatibility and crosshair capture, on top of 0.4.0.

## What already exists

Installed copies of 0.4.0 already update themselves, so no installer has to be downloaded by hand.

| Part | Where | What it does |
| --- | --- | --- |
| Tauri updater plugin | `src-tauri/src/update_flow.rs`, `updates.rs` | Checks, downloads, verifies and installs. |
| Update signing key | public half in `src-tauri/tauri.conf.json`; private half in `%USERPROFILE%\.replayx-signing`, never in the repository | Every update must carry an Ed25519 signature made for exactly its version (`requireSignedVersion`). |
| Endpoints (HTTPS only) | `https://api.github.com/repos/PrithviGhale/REPLAYX/releases`, then that tag's `latest.json` | Discovery. The download address must be one of this repository's release assets. |
| Version checks | `updates.rs` | Only a newer semantic version on the same channel or stable. Drafts and mislabeled prereleases are refused. |
| Checks on startup | Settings → Updates (default "Notify me") | Checks after start and every 6 hours, with backoff on failures. |
| Notification | pop-up and tray notice | Shows the release highlights. The user chooses Download / Update now. |
| Safe install | `update_flow.rs` | Never interrupts a recording, save, export or recovery. Capture is finalized first, then the NSIS installer runs passively and restarts REPLAYX. |
| Release automation | `.github/workflows/release.yml`, `installer-qualification.yml` | Builds signed prerelease drafts only; never publishes. Qualifies installers on clean Windows: fresh install, upgrades, and the updater's passive install. |

Every installed 0.4.0 finds a published, signed 0.4.1 on its own. 0.4.0 is the first release with the updater; the 0.3.1 alphas have none (their `tauri.conf.json` has no updater plugin). Alpha users must install 0.4.1 by hand once, from the release page or the README download link. After that they update in place.

## The 0.4.1 patch branch

- Branch `release/0.4.1-overlay-fix` in worktree `replayx-patch-0.4.1`, based on tag `v0.4.0` (`cf98c4f`), the published build.
- It has `31bc4dc` from `perf/codex-hybrid-transport`, cherry-picked with `-x`, plus the version bump, release notes and migration tests. Nothing else from the experimental branch is included: no EcoQoS, no Native engine changes, no benchmark harness.
- The experimental branch is untouched.

What the patch preserves:

- **Settings:** a 0.4.0 settings file loads with every stored value unchanged, and only the two new options are added. This is checked by a unit test, and on a copy of a real installed 0.4.0 settings file (`real_settings_file_loads_unchanged`, ignored by default).
- **Clips, playtime and shortcuts:** the installer replaces only program files.

## Building the QA candidate (local, publishes nothing)

```powershell
powershell -NoProfile -ExecutionPolicy RemoteSigned -File scripts\build-update-qa.ps1
```

The script:

1. Builds the installer as a release does.
2. Signs those bytes with the updater key for exactly this version.
3. Verifies the signature against the key built into the app, and confirms that tampered bytes and another version are refused.
4. Stages these files in `test-output/update-qa-<version>/`:
   - `REPLAYX.exe`
   - `REPLAYX.exe.sig`
   - `latest.json`
   - `SHA256SUMS.txt`

## Verifying before publication

| Check | How | Where |
| --- | --- | --- |
| Unit, frontend, format, Clippy | `scripts/check.ps1` | local, and CI on the pull request |
| Settings migration | unit test plus a copy of a real 0.4.0 file | local |
| Signature, version binding, tamper refusal | `build-update-qa.ps1` | local |
| Update detection, download, signature refusal, server errors, offline | `node dev/update-e2e.mjs --background`: a local fake GitHub and the real updater code. It installs nothing, and `--background` keeps the app hidden in the tray. | local |
| Clean install; upgrades from Alpha.4, Alpha.6, Alpha.9, rc.1, rc.2 and 0.4.0; passive updater install and restart from 0.4.0 | `installer-qualification.yml` from an unpublished QA draft. Scenarios `clean`, `upgrades`, `alpha6`, `v040`, `v040-updater`. The `v040` scenarios check that every 0.4.0 setting is kept: shortcuts, crosshair, overlay. | disposable GitHub-hosted runner |
| Discovery from GitHub, download, verification, install and restart | scenario `v040-live-update`: an installed 0.4.0 set to update automatically updates itself from the published release | disposable runner, after publication |

## Publishing

1. **Windows signing.** A stable updater build requires Authenticode. 0.4.0 and 0.4.1 shipped under one-time unsigned exceptions, each pinned to its exact bytes; see `RELEASING.md`. Sign later releases.
2. **Stage.** Build with `build-update-qa.ps1`, then run `prepare-stable-assets.ps1 -AllowUnsigned041`. It writes `latest.json`, the three public files, `SHA256SUMS.txt` and the QA ZIP, and checks their integrity offline.
3. **Qualify.** Upload the QA ZIP to an unpublished QA draft (`qa-stable-<version>`). Dispatch the installer qualification on the release branch for each scenario above, except `v040-live-update`.
4. **Push and tag.** Push the release branch and open a pull request into `main`. When CI passes, merge it and tag `v<version>` on the merge.
5. **Create the release.** Create a **draft** release with exactly `REPLAYX.exe`, `latest.json` and `FFmpeg-source.tar` (0.4.1 reuses the 0.4.0 package: same pinned runtime). Put the checksums in the notes. Download the uploaded files and compare them with the staged ones.
6. **Publish.** Publish the draft (stable, not a prerelease). Installed copies check about 20 seconds after start and every 6 hours; "Check now" finds the update at once.
7. **Confirm.** Run `v040-live-update`. Point the README download link at the new release.
8. **Merge forward.** Merge the release into the experimental branch, so later releases contain the fix once.

## Failure recovery

- **Download or signature failure.** A failed download, a bad signature, a wrong version or a foreign download address is refused before anything runs. The app shows the failure, keeps 0.4.0 running, and tries again with backoff.
- **Interrupted installer.** If the installer is interrupted, the previous program files stay until NSIS replaces them. Running the 0.4.1 installer again reinstalls the program files. Settings and clips live in `%LOCALAPPDATA%\io.replayx.desktop`, which the installer does not touch.
- **Withdrawing an update.** Turn the release back into a draft, or delete its `latest.json`. Copies that have not updated stop seeing it. Copies that already updated get the fix-forward release (0.4.2). Reinstalling 0.4.0 by hand over 0.4.1 has not been qualified.
