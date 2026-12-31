# Releasing a Maktab app

Every suite app releases the same way, through the kit's reusable workflow
`.github/workflows/release.yml`. On a version tag it:

1. builds the app on Windows, macOS and Linux;
2. on Windows, signs `<App>.exe` and `uninstall.exe` with the owner's Certum
   certificate, packs them into the kit's per-user setup program, then signs
   `<App>Setup-<version>-windows-x64.exe` (`.github/actions/certum-sign`);
3. installs, updates and uninstalls that setup on the Windows runner and checks
   the signatures of the installed copies;
4. packs `<App>-<version>-macos-arm64.tar.gz` and `<App>-<version>-linux-x64.tar.gz`
   (not signed);
5. writes `SHA256SUMS.txt` over the final (signed) files;
6. publishes the GitHub release `v<version>` with the notes in
   `packaging/notes/v<version>.md`.

Nothing is built or signed on anyone's own machine.

## Adopting it in an app

An app adds **two files** and changes **one**:

| File | What |
| --- | --- |
| `.github/workflows/release.yml` | new: calls the kit's workflow (below) |
| `packaging/notes/v<version>.md` | new: the release notes for that version |
| `.github/workflows/certum-cache.yml` | keeps the installer that signing needs: see [Keep the installer in the cache](#keep-the-installer-in-the-cache) |
| `Cargo.toml` (and `Cargo.lock`) | the version bump |

The workflow puts the `.ico` into `<App>.exe` if the app's own build did not,
and fails if `<App>.exe`, `uninstall.exe` or the setup lacks one of its sizes.

The app needs an `.ico` and a logo (`.png` or `.svg`) in the repository; every
suite app already has `assets/<app>.ico` and `assets/logo.png`. The app's own
code does not change.

### `.github/workflows/release.yml`

Copy this and change the six `with:` values marked `# app`:

```yaml
# SPDX-License-Identifier: MPL-2.0
# Release <App> with the suite's shared release workflow in Maktab-Kit.
# See Maktab-Kit's docs/RELEASING.md.
name: Release
on:
  push:
    tags: ['v*']
    # A dry run, while this workflow is not on main yet (GitHub runs only
    # workflows on the default branch by hand). Never publishes.
    branches: ['dry-run/**']
  workflow_dispatch:
    inputs:
      publish:
        description: Publish the release (only from a v* tag); leave off for a dry run
        type: boolean
        default: false
permissions:
  contents: read
jobs:
  release:
    uses: Hamza-Labs-Core/Maktab-Kit/.github/workflows/release.yml@v0.9.47
    permissions:
      contents: write
    with:
      kit-ref: v0.9.47                 # the same ref as in `uses:`
      app-name: Nosos                 # app: English name, letters and digits
      app-name-ar: نصوص               # app
      package: nosos                  # app: the Cargo package of the desktop binary
      icon: assets/nosos.ico          # app
      logo: assets/logo.png           # app
      accent: '#2563eb'               # app: Accents.<app> in ui/tokens.slint
      publish: ${{ startsWith(github.ref, 'refs/tags/v') && (github.event_name == 'push' || inputs.publish) }}
    secrets:
      CERTUM_USERNAME: ${{ secrets.CERTUM_USERNAME }}
      CERTUM_TOTP_SECRET: ${{ secrets.CERTUM_TOTP_SECRET }}
```

The values for the other apps:

| App | `app-name` | `app-name-ar` | `package` | `icon` | `accent` |
| --- | --- | --- | --- | --- | --- |
| Nosos | `Nosos` | `نصوص` | `nosos` | `assets/nosos.ico` | `'#2563eb'` |
| Jadawel | `Jadawel` | `جداول` | `jadawel` | `assets/jadawel.ico` | `'#10b981'` |
| Shara2e7 | `Shara2e7` | `شرائح` | `shara2e7` | `assets/shara2e7.ico` | `'#f97316'` |
| Rosoom | `Rosoom` | `رسوم` | `rosoom-slint`, with `binary: rosoom` | `assets/rosoom.ico` | `'#06b6d4'` |
| Wathaeq | `Wathaeq` | `وثائق` | `wathaeq` | `assets/wathaeq.ico` | `'#e11d48'` |

These are from each app's main today; check `package` with `cargo metadata --no-deps --format-version 1` (the package
whose `targets` include the desktop `bin`). Optional inputs:

| Input | Default | When to set it |
| --- | --- | --- |
| `binary` | the package name | the binary target is named differently from its package |
| `linux-packages` | `libfontconfig1-dev libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev` | the Linux build needs more, e.g. Jadawel's `libdbus-1-dev`: copy the list from the app's `ci.yml` |
| `extra-files` | `LICENSE` | more files to ship beside the app, one per line |
| `homepage` | the GitHub repository | another page for Installed apps and the signature |

### Licenses of the libraries

The release writes `LIBRARY-LICENSES.txt` from the app's `Cargo.lock` and ships
it beside the app on every system. It has the license of every Rust library in
the app, its setup and its uninstaller, and of code inside those libraries. The
app's repository does not keep this file. It keeps the licenses of what it
bundles itself, such as fonts and icons, and ships them through `extra-files`.

Check it on every pull request, so a release cannot first fail on the tag. Add
a step to a CI job that has Rust, with the Kit version of `release.yml`:

```yaml
- uses: Hamza-Labs-Core/Maktab-Kit/.github/actions/library-notices@v0.9.47
  with:
    package: jadawel
```

It fails when a library has no license text in its package. Add the text by
hand in the Kit: the file goes in `.github/library-notices`, and its libraries
and source in `missing.json` there.

### Optional in-app update feed inputs

Apps that adopt Maktab-Kit's in-app self-update (see [In-app self-update](#in-app-self-update) below) also pass:

| Input / Secret | Default | When to set it |
| --- | --- | --- |
| `publish-feed` | `false` | Set `true` to generate and sign `release.json` beside `SHA256SUMS.txt` and attach it to the GitHub release |
| `feed-public-key` | `''` | Path to the committed 64-hex Ed25519 public key (e.g. `packaging/release.pub`) so CI fails if `RELEASE_SIGNING_KEY` does not match |
| `feed-url` | `''` | Optional custom HTTPS feed URL shown in the run summary (defaults to `https://github.com/<owner>/<repo>/releases/latest/download/release.json`) |
| `RELEASE_SIGNING_KEY` (secret) | — | 64-hex-char Ed25519 private signing seed used to sign `release.json` |

Existing callers that omit these inputs and secret keep their exact previous behaviour.

`secrets:` passes only the named secrets (`CERTUM_USERNAME`, `CERTUM_TOTP_SECRET`, and optionally `RELEASE_SIGNING_KEY`): do not use `secrets: inherit`, which would hand
the kit every secret the app can see.

`kit-ref` must be the same ref as the one after `@` in `uses:`. The workflow
comes from the `uses:` ref, but the setup program and the signing action are
checked out at `kit-ref`; the `check` job fails when the two differ, so a
release never mixes two versions of the kit. Pin a kit `v*` tag in both.

### `packaging/notes/v<version>.md`

What changed, for the people who download it: no tech-stack talk, nothing the
version does not do. Say that Windows files are signed and installed per user,
that macOS and Linux archives are not signed, and that the app does not update
itself yet. Wathaeq's `packaging/notes/v0.1.4.md` is an example.

## Releasing

1. Bump the version in `Cargo.toml` (`cargo update --workspace` refreshes
   `Cargo.lock`) and add `packaging/notes/v<version>.md`, in a PR. Merge it
   once checks pass.
2. Tag the merge commit on main and push the tag:
   `git tag v<version> && git push origin v<version>`.
3. The Release workflow checks that the tag matches the version and is on the
   default branch, and that the notes exist, then builds, signs and publishes.

If the release already exists, the run fails instead of changing it.

Release suite apps one after another, not all at once: every app's Windows
job logs in to the same Certum SimplySign account, and two jobs hitting the
same 30-second TOTP window collide. Retries recover from an occasional
collision, but they do not prevent collisions and repeated rejections across
concurrent runs risk locking the Certum account.

## Dry runs

A dry run builds and signs exactly like a release, tests the setup on the
runner, and keeps every file (`windows-x64`, `macos-arm64`, `linux-x64`, and
`release-<version>` with `SHA256SUMS.txt`) as workflow artifacts. It never
publishes.

- **Release workflow on main:** Actions → Release → Run workflow on any
  branch, with **publish** off (`gh workflow run release.yml --ref <branch>`).
- **First adoption, before the workflow is on main:** GitHub only runs
  workflows on the default branch by hand, so push the branch as
  `dry-run/<anything>`: `git push origin HEAD:refs/heads/dry-run/release-<version>`.
  Delete that branch afterwards.

The run summary shows each signature (signer and timestamp authority) and the
install, update and uninstall checks.

## Signing

`.github/actions/certum-sign` signs files on a Windows runner:

```yaml
- uses: ./.maktab-kit/.github/actions/certum-sign   # or Hamza-Labs-Core/Maktab-Kit/.github/actions/certum-sign@v0.9.47
  with:
    files: |
      dist/app/App.exe
    username: ${{ secrets.CERTUM_USERNAME }}
    totp-secret: ${{ secrets.CERTUM_TOTP_SECRET }}
    description: App
    url: https://github.com/Hamza-Labs-Core/App
```

It installs SimplySign Desktop 9.4.3.90 (pinned SHA-256, and the installer's
own Asseco/Certum signature checked), logs in with a one-time code computed
from `CERTUM_TOTP_SECRET` (at most three codes in all — initial login plus up
to 2 retries on fresh 30-second TOTP windows with a clean client reset between
attempts — so an occasional cross-repo collision can recover without risking
account lockout), signs
with signtool
(SHA-256, RFC 3161 timestamp from `http://time.certum.pl`, retried), then
checks each file with `signtool verify /pa` and `Get-AuthenticodeSignature`:
valid, signed by the logged-in Certum certificate, timestamped. A second call
in the same job reuses the session. Neither secret nor any code is printed;
each derived value is masked. The action refuses `pull_request` events, and the
release workflow runs only for `v*` tags, manual runs and `dry-run/*` pushes.
Any failure fails the run, so nothing unsigned is published for Windows.

### Keep the installer in the cache

The release takes the installer (273 MB) from the Actions cache of the app at the
start of the Windows job (`prepare: true`), long before it signs, because GitHub
may delete the entry during the build. It warns when there was no entry. Then it
downloads the installer from `files.certum.eu`: for up to 3 minutes at the start
of the job, and if that fails, when it signs, in 6 tries that take about 7
minutes when Certum is silent and never more than 10. From either place, its hash
and signature are checked before every installation. A file that fails is deleted
and downloaded again.

A tag can read only its own caches and those of the default branch. So add
`.github/workflows/certum-cache.yml` to the app, with the Kit version of
`release.yml`:

```yaml
name: Certum cache
on:
  push:
    branches: [main]
  schedule:
    - cron: '41 4 * * *'
  workflow_dispatch:
permissions:
  contents: read
jobs:
  keep:
    uses: Hamza-Labs-Core/Maktab-Kit/.github/workflows/certum-cache.yml@v<Kit version>
```

It gets no secrets and installs nothing.

- Raise the Kit version in both workflows together.
- Tag only when this workflow has passed on main for the last merge. When it
  fails, Certum did not answer or the cache was not saved: run it again first.
- GitHub deletes the entries used longest ago once a repository has more than
  10 GB of caches. That can take less than a day, so it runs on each push to
  main too, not only once a day.
- GitHub pauses the daily run after 60 days without activity in the repository.
  After such a time, run it by hand (and enable it again) before you tag.

## The setup program

`setup/` (the `maktab-setup` crate) is built twice per release from the app's
inputs: without a payload it is `uninstall.exe`, which goes inside the app
folder; with the payload (a `.tgz` of the signed app folder) it is the setup.
The installing itself, without the window, is the `maktab-install` library in
`install/`.

- Installs for the current user to `%LOCALAPPDATA%\Programs\<App>\<App>.exe`
  (where the suite switcher looks), with `<App>.ico`, `uninstall.exe` and
  `LICENSE`. No administrator rights; the manifest keeps Windows from asking.
- Adds the Start menu shortcut `<App>.lnk` and the Installed apps entry
  `HKCU\...\Uninstall\HamzaLabs.<App>` (version, publisher, icon, size, quiet
  uninstall).
- Running a newer setup over an installed app updates it: the new folder is
  unpacked beside the old one and swapped in, so a failure leaves the
  previous version in place. If the app is open, setup asks to close it.
- Setup waits up to 20 seconds for another setup or uninstall of the app, and up
  to 30 seconds for a folder that was just removed but is still in use. Then it
  says so and changes nothing.
- The window is Arabic or English (following Windows; the globe button
  switches), light or dark (following Windows), using one shared polished
  layout branded by each app's own color (light/dark WCAG AA shades derived
  automatically from `accent`), logo, domain header artwork, and bilingual
  tagline. Built-in presets cover `bareed`, `nosos`, `jadawel`, `wathaeq`,
  `rosoom`, `shara2e7`, and `maktab`; apps can also override individual colors,
  artwork, taglines, font, radius, or supply a custom `.slint` window via
  `MAKTAB_SETUP_WINDOW` / `setup-window` (compile-time checked against the
  shared `Setup` contract; Bareed uses `setup/ui/bareed_setup.slint` to match
  its existing window pixel for pixel).
- `--quiet` installs or uninstalls without a window; `--quiet --close` closes
  a running app cooperatively; `--update [<lang> <Dark|Light> <sha256:size>]`
  runs the supervised in-app update with the compact "Updating <App>..." window
  and relaunch guard; `--lang=ar|en` picks the language.
- Uninstalling removes the folder, the shortcut and the entry. The user's
  documents are never touched. Its settings stay too, unless the app sets
  `delete-data: true` and the user ticks **Delete my data**, which is off by
  default. That deletes the whole folder `%LOCALAPPDATA%\<App>`, so an app may
  turn it on only if all its data is there and nothing of the user's documents
  is. Links in the folder are not followed. A quiet uninstall never deletes it.
  The folder comes from Windows, not only from `%LOCALAPPDATA%`. The box is not
  offered, and the data stays, if the two differ, if the folder is not apart
  from the programs folder, or if the app is registered at another location.
  This is checked again after the app is removed, and the data stays if it was
  not. A custom setup window (`setup-window`) must have the properties
  `data-folder` (string, in) and `delete-data` (bool, in-out), even if the app
  does not offer this.
  The uninstaller runs from a copy in `%TEMP%`, which cannot delete
  itself: it stays as `<App>Uninstall-<sha256>.exe` until the app's next setup or
  uninstall removes it (the lightweight `maktab-uninstall` Windows TaskDialog binary shares
  `maktab_kit::update::uninstall` with zero UI-toolkit overhead).

To see the window: `cargo test -p maktab-setup -- --ignored --exact tests::screenshots`
with `MAKTAB_SETUP_SCREENSHOTS=<folder>` and `MAKTAB_SETUP_BRAND=<app>` (and
optionally any `MAKTAB_SETUP_*` variables in `setup/build.rs`). CI renders all
six suite apps side by side in light and dark, English and Arabic, and proves
Bareed's setup window matches its original design pixel for pixel.

## In-app self-update

`maktab-kit` ships a shared, signed in-app updater behind the optional Cargo
feature `update` (off by default so UI-only or `console`-only crates stay lean)
together with the opt-in Slint `UpdateBanner` component in `ui/update.slint`.
The feed format (`{"body": "<manifest>", "signature": "<hex>"}`) is 100%
compatible with Bareed's `release.json`.

### Adopting in-app self-update in Nosos, Jadawel, Shara2e7, Rosoom, and Wathaeq

1. **Generate an Ed25519 release signing keypair (once per app):**
   Create a 32-byte random seed (64 lowercase hex characters), store the seed as
   the repository secret `RELEASE_SIGNING_KEY` in GitHub Actions, and commit
   the matching 32-byte public key (64 lowercase hex characters) to
   `packaging/release.pub`.

2. **Enable signed feed generation in `.github/workflows/release.yml`:**
   ```yaml
   with:
     publish-feed: true
     feed-public-key: packaging/release.pub
   secrets:
     CERTUM_USERNAME: ${{ secrets.CERTUM_USERNAME }}
     CERTUM_TOTP_SECRET: ${{ secrets.CERTUM_TOTP_SECRET }}
     RELEASE_SIGNING_KEY: ${{ secrets.RELEASE_SIGNING_KEY }}
   ```
   The `release` job signs `dist/release.json` with Ed25519, cross-checks it
   against `packaging/release.pub`, verifies the signature, and attaches
   `release.json` to the GitHub release. Its HTTPS feed URL is automatically:

   | App | Default signed feed URL |
   | --- | --- |
   | Nosos | `https://github.com/Hamza-Labs-Core/Nosos/releases/latest/download/release.json` |
   | Jadawel | `https://github.com/Hamza-Labs-Core/Jadawel/releases/latest/download/release.json` |
   | Shara2e7 | `https://github.com/Hamza-Labs-Core/Shara2e7/releases/latest/download/release.json` |
   | Rosoom | `https://github.com/Hamza-Labs-Core/Rosoom/releases/latest/download/release.json` |
   | Wathaeq | `https://github.com/Hamza-Labs-Core/Wathaeq/releases/latest/download/release.json` |

   Apps with their own website can also mirror `release.json` at
   `https://<app>.hamzalabs.dev/release.json` and pass that URL to `UpdateConfig`.

3. **Enable the `update` feature in the desktop crate's `Cargo.toml`:**
   ```toml
   maktab-kit = { git = "https://github.com/Hamza-Labs-Core/Maktab-Kit", tag = "v0.9.47", features = ["update"] }
   ```

4. **Wire the updater and `UpdateBanner` / "Check for updates" command:**
   ```rust
   use maktab_kit::update::{
       AuthenticodePolicy, Lang, StatusState, UpdateConfig, Updater, decode_hex,
   };
   use std::sync::atomic::AtomicBool;

   const RELEASE_PUB_HEX: &str = include_str!("../packaging/release.pub");

   let verifying_key = decode_hex::<32>(RELEASE_PUB_HEX.trim())?;
   let mut config = UpdateConfig::for_github_repo(
       "Nosos",
       "نصوص",
       env!("CARGO_PKG_VERSION"),
       "Hamza-Labs-Core/Nosos",
       verifying_key,
   )?;
   // Enforce Certum Authenticode trust on Windows releases.
   config.authenticode_policy = AuthenticodePolicy::RequireValid;

   let updater = Updater::new(config);
   // On a background thread when the user triggers "Check for updates" (or on schedule):
   let asked = AtomicBool::new(true);
   if let Some(staged) = updater.check_and_stage(&asked)? {
       // Show UpdateBanner (UpdatePhase::Available) with
       // updater.config().format_status(&StatusState::Available(staged.version.clone()), lang)
       // When the user clicks "Update now", see "Updating every window" below.
   }
   ```
   In `.slint`, import `UpdateBanner`, `UpdatePhase`, and `KitText` from
   `@maktab-kit/kit.slint`, place `UpdateBanner` below `TitleBar`, and add a
   `PaletteItem` / menu action using `KitText.check-for-updates` ("Check for
   updates" / "التحقق من وجود تحديثات") wired to `check-updates`.

### Updating every window

Each window of an app is its own process, and Windows cannot replace a program
that any of them runs. `maktab_kit::update::peers` asks them all first:

```rust
use maktab_kit::update::{peers::{self, Request}, reopen, Lang};

// main: only a plain start brings documents back.
let args: Vec<_> = std::env::args_os().skip(1).collect();
let (window, failed) = reopen::plain_start(&args, default_update_config);

// Every window, once, when it is created. Keep `watch` as long as the window.
let watch = peers::watch(&config, move |request| match request {
    // Save, or show the save question and keep `answer` until it is settled.
    // After `ready`, block editing. Dropping `answer` refuses.
    Request::Prepare(answer) => answer.ready(Some((path, view))),
    // Nothing closes: dismiss the question and allow editing again.
    Request::Release => {}
    // Everyone agreed: exit without asking.
    Request::Close => { let _ = slint::quit_event_loop(); }
});

// "Update now", on a worker thread:
let initiator = watch.initiator();
match initiator.install(&staged, lang, Path::new("nosos"), &cancel,
    &mut |step| show(step.message(&config, lang)), || Ok(()))
{
    // Windows: setup is waiting for this process. Exit now.
    Ok(handoff) => { handoff.accepted(); quit(); }
    // The window is open and usable. Unix gets here only on failure.
    Err(stopped) => show(stopped.message(&config, lang)),
}
```

- The updating window is asked through the same handler, so it needs no save
  check of its own. It leaves last.
- A copy that never registered, such as an older version or a running command,
  cannot be asked. The updating window stays open and says to close it, then
  goes on by itself.
- On Unix the archive is swapped in when the others are gone and the new
  version takes over the same process. Do not start it separately.
- If installing fails after the others closed, they are opened again. If
  nobody is left to do that, because setup failed or the updating window died,
  the next plain start of either version brings the documents back.
- A document that cannot be reached, or a record that is busy, waits for a
  later plain start, for up to 24 hours.
- Starting the app with one file drops a waiting record of that document, so it
  does not open twice. Call `reopen::opened(&config, path)` to do the same for
  a document opened from inside the app.
- If records cannot be saved, nobody is told to close. The user closes the
  other windows by hand and the update goes on.
- `cargo test --features update --lib whatever_happens` runs random kills,
  hangs and busy files. `MAKTAB_PEER_ROUNDS` sets the number of rounds and
  `MAKTAB_PEER_SEED` repeats the kind of round a failure names; timing differs.
- Setup started with `--relaunch` also waits while the app is open instead of
  failing. This covers updates started by versions without this code.

### Not yet

- Signed and notarized macOS builds, and Linux packages.

## Releasing the kit

Bump `version` in `Cargo.toml`, `install/Cargo.toml`, `setup/Cargo.toml`, `suite-setup/Cargo.toml`,
`uninstaller/Cargo.toml`, and `examples/gallery/Cargo.toml`, and the `kit-ref`
default in `.github/workflows/release.yml` to the new tag, in a PR. After it
merges, tag it `v<version>`. Apps move by changing both `@v<version>` and
`kit-ref`.

**Every stable `Maktab-Kit` release (`vX.Y.Z`) must carry
`MaktabSetup-windows-x64.exe` and `MaktabSetup-SHA256SUMS.txt`** because the
website links directly to
`https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/latest/download/MaktabSetup-windows-x64.exe`.
`.github/workflows/maktab-setup-release.yml` calls
`.github/scripts/publish_maktab_setup.sh`, which inspects the GitHub release
state and app floors first:
- **M3 new-setup floors (`suite-setup/floors.json`)**: `verify_suite_floors.py`
  fails publishing while ANY of the six apps has an unset
  `min_new_setup_version` floor or its live Ed25519-signed `release.json` is
  below its floor. `close_flag_since` is the first version of each app whose
  setup accepts `--close`; for older ones Maktab Setup asks the person to
  close an open app and never passes the option.
- **Real install check**: before publishing, the signed installer updates an
  older Nosos and installs the other five from their live feeds on the runner.
- **Checksum integrity**: verifies `MaktabSetup-SHA256SUMS.txt` matches the
  actual SHA-256 of `MaktabSetup-windows-x64.exe` before uploading.
- Missing release → creates a draft, uploads both assets, verifies both assets
  are attached, and publishes (never marking an older tag as Latest if a newer
  stable Latest already exists).
- Existing draft release → uploads both assets (`--clobber`), verifies both
  assets are attached, and publishes.
- Already-published release → fails with an error and never overwrites live
  release assets.
- **Notices**: `MaktabSetup-NOTICES.txt` has the licenses of the fonts
  (`suite-setup/THIRD-PARTY-NOTICES.txt`) and of the Rust libraries, written
  from `Cargo.lock`. It is in the Linux archive and the macOS app, and beside
  the downloads of all systems.
- Suffixed/prerelease tags (such as `v0.9.3-rc1`) → never published from this
  workflow (neither automatically on tag push nor manually via
  `workflow_dispatch`) and never marked Latest.
- **Draft & published release guard**: `verify-published-release` runs on every
  `release: [created, edited, published]` event (including drafts before
  promotion) and fails if any stable `vX.Y.Z` Maktab-Kit release lacks
  `MaktabSetup-windows-x64.exe` or `MaktabSetup-SHA256SUMS.txt`.

`suite-setup/icons/maktab.ico` and `maktab.icns` are made from
`ui/icons/suite/maktab.svg` by `suite-setup/icons/make.mjs`. The build embeds the
`.ico`, and the workflow fails if the built program or Mac app lacks its icon.

### Several apps at the same time

Maktab Setup installs every app as soon as its download is ready, beside the
others and without a limit on their number. Only a disk without room for all
makes them take turns. So the setup of an app may run beside the setups of the
other five, and beside older ones:

- It changes only what belongs to its own app: its folder, Start menu shortcut,
  Installed apps entry, `.desktop` file, icon and lock.
- Whatever all apps share needs a lock that works across processes. Today that
  is only the list of file types on Linux, which `update-desktop-database` and
  `update-mime-database` rebuild from all entries.

CI installs and removes several apps at once on every system:
`.github/scripts/test-setups-together.ps1` on Windows, and
`suite-setup/src/tests/together.rs` on Linux and macOS. The workflow
**Measure installs** times the released apps one by one, two, three and all six
at once. Run it by hand after a change to how apps are installed.

### Maktab Setup installs itself (Windows)

The downloaded file copies itself to `%LOCALAPPDATA%\Programs\Maktab\current`
as `Maktab.exe`, adds `uninstall.exe`, the Start menu entry and the Installed
apps row, opens that copy and ends. The code is `suite-setup/src/home.rs` on
top of `maktab-install`.

- There is one window. A download that is the same or older brings it forward.
  A newer one asks it to close, takes its place and opens again. While apps are
  being installed the window stays, and the download waits, with Cancel.
- Only the installed copy can be asked to close. The window of a download that
  opened itself cannot: every one up to 0.9.15, and a newer one that could not
  install itself. The new download then says that Maktab Setup is already
  running and brings that window forward; close it and run the download again.
- Running a download again puts back a missing or outdated Start menu entry or
  Installed apps row.
- If any step fails, the download opens its own window and installs the apps as
  before. The reason is in `%TEMP%\maktab-suite-setup.log`.
- When there is a newer stable release, the installed copy updates itself
  (`self_update.rs`). It downloads `MaktabSetup-windows-x64.exe` beside
  everything else, into a new folder below `%LOCALAPPDATA%\MaktabSetup` that
  only this user can open. "Cancel update" skips it until the next start.
  The file must have the size and SHA-256 that GitHub states, a valid signature
  with a timestamp by our publisher, and the version of the release as its own.
  Windows must also get the answer that no certificate is revoked. Then it
  starts and takes the place of the window as described above, once nothing is
  being installed, no question is open and no failure is on the screen.
  The language, the options and the ticks of the apps go on to the new window.
  If anything is wrong the download is deleted, the new process is ended, and
  the window links to the release. Each version is tried once per start.
- Copies up to 0.9.37 only show the link. They need one last manual download.
- `--quiet` never installs or updates Maktab Setup itself.
- Its uninstaller never touches the apps or their files, and says so.

The build embeds the uninstaller from `MAKTAB_SUITE_UNINSTALLER`: `maktab-uninstall`
built with `MAKTAB_UNINSTALL_APP=Maktab` and `MAKTAB_UNINSTALL_LAYOUT=versioned`.
The release workflow signs it first and cannot build without it. A build without
it, such as `cargo run`, stays where it is.
`.github/scripts/test-self-install.ps1` goes through all of this in CI.
`test-self-update.ps1` lets an older build update itself: to a newer build, to a
broken release, to the one that is published, and in the release workflow to the
file it has just signed. That file must not contain the address of a test server.
The test of the published release has a job of its own there, because it may wait
up to an hour for GitHub's limit. Publishing needs both jobs.

#### A published version is broken

Installed copies that try it go on as they are, but the test of the published
release fails for every change, also for the repair:

1. Mark the broken release as a prerelease on GitHub. GitHub then names the
   version before it as the latest, so no more copies try the broken one.
2. If that is not possible, add its version to
   `.github/known-bad-releases.txt`. The test then skips exactly that version.
3. Release the repair under a higher number.

#### The publisher's name

Installed copies accept an update only if the signer's name is
`OFFICIAL_PUBLISHER` in `suite-setup/src/catalog.rs`. The release workflow stops
when a new file has another signer than the published one. Before the
certificate's name changes, first release a version, still signed with the old
name, that accepts both. Only the release after it may be signed with the new
name, with that workflow step changed in the same pull request. Copies that
skipped the version in between need one manual download.

### Maktab Setup on Linux and macOS

The same workflow builds `MaktabSetup-linux-x64`, its executable-preserving
`.tar.gz` and `MaktabSetup-macos-arm64.zip` containing Maktab Setup.app.
Dispatch with `unix_only: true` and `publish: false` to exercise the Unix
jobs without Windows signing. The Windows publish job runs independently.
The Unix upload requires both operating systems, the missing-library trial
and a successful stable Windows release.

The separate `MaktabSetup-unix-SHA256SUMS.txt` covers all three Unix downloads.
The release job downloads and verifies those files again after upload.
On a volume without atomic directory exchange, Setup records both directory
identities before moving the old folder aside. If interrupted between moves,
open Setup again to restore the app before launching it.

The Kit apps keep the updater’s flat layout under `HamzaLabs/<App>/app`
in XDG data or the user’s Library/Application Support folder. Bareed keeps
its own layout under `~/.local/opt/Bareed/current` or `~/Applications/Bareed.app`.
Setup verifies the signed feed and the exact size and SHA-256 of each payload.
There is no Unix publisher certificate or Apple notarization. The Mac bundle
has only a local ad hoc seal. Setup does not remove quarantine.

For a quiet install use `--quiet --lang=en` or `--quiet --lang=ar`.
Use `--quiet --uninstall --apps=nosos` to remove one app while keeping
its data. Only the interactive confirmation offers profile deletion.
On Linux the installer checks shared libraries before committing each app.
It shows package suggestions and never executes a package manager.

### Feed key rotation & format changes (Maktab Setup)

`MaktabSetup-windows-x64.exe` pins every app's Ed25519 release verifying key,
built-in minimum version floor, and feed schema at compile time
(`suite-setup/src/catalog.rs`). When rotating an app's Ed25519 signing key or
introducing a breaking feed schema change:
1. Update the pinned public key (and/or feed parser + `min_version` floors) in
   `Maktab-Kit` and publish a new stable `vX.Y.Z` `MaktabSetup-windows-x64.exe`
   release **before** publishing feeds signed solely with the new key or new
   schema.
2. Older `MaktabSetup-windows-x64.exe` binaries that encounter an unknown feed
   schema or rotated signing key fail closed, tell the user to download the
   latest `MaktabSetup-windows-x64.exe` with a direct link to
   `https://github.com/Hamza-Labs-Core/Maktab-Kit/releases/latest`, and do not
   offer an endless Retry loop.
3. On startup, `MaktabSetup` also checks whether a newer stable `Maktab-Kit`
   release exists and surfaces the same official download link when an update
   to `MaktabSetup` itself is available.

Apps hand their Certum secrets to whatever the kit tag points at, so protect
the kit's `v*` tags (a tag ruleset that blocks updates and deletions, with
only the owner allowed to create them): a moved tag would otherwise run new
code with the signing secrets.

## Adopting the shared desktop updater

Enable the kit's `update` feature. Add `slint` for the timer adapter. Configure
`UpdateConfig` with the running version, release key, feed, host allowlist,
publication floor and managed directories. Choose `InstallMode::Platform`
for Windows setup and Unix tarballs. Pass the executable path relative to the
install directory. Choose `InstallMode::Supervised` for a setup executable
that understands `--update <lang> <theme> <sha256:size>`.

```rust
use maktab_kit::update::{InstallMode, UpdateController};
use std::rc::Rc;

// host implements UpdateHost and holds weak handles to the app's windows.
let updates = UpdateController::new(config, installed, InstallMode::Platform("editor".into()), host)?;
let timer = updates.start_slint();
let weak = Rc::downgrade(&updates);
settings.on_check_updates(move || {
    if let Some(updates) = weak.upgrade() {
        updates.check();
    }
});
// Keep updates and timer alive for the whole event loop.
```

Use one controller per process. Set `installed` for managed copies to enable
the initial quiet check and subsequent scheduled checks. The timer drives
peer requests and worker results on the UI thread. Other toolkits can
call `poll()` every 150 ms. Construction runs interrupted-install recovery.
Use `reopen::startup` to consume a saved window and `reopen::opened` when
a user opens a document explicitly.

* In `render`, map the phase variants to the generated Slint enum. Send
  phase, message, available version and busy to both widgets. Enable
  `show-updates` on SettingsWindow. Bind Check, Install and Dismiss to
  `check()`, `install()` and `dismiss()`. Use `can_cancel` for a separate
  cancel action while waiting. Call `refresh()` when the language changes.
* In `prepare`, settle edits and prompt for unsaved documents or queued mail.
  Keep the answer until saves finish. Refuse if work cannot safely stop.
  Before calling `answer.ready(document)`, freeze edits, stop workers and
  release file locks. For multiple tabs, persist the app's session and
  include the restore information in the document view. Pass `None` when
  there is no document. Handle `release` by dismissing prompts and resuming
  work. Handle `exit` by closing cleanly without another prompt.
* Override `connection` for offline or metered networks. Metered background
  checks verify the feed and pause before downloading. Check authorizes
  the transfer. Offline failures back off automatically.
* The controller writes fixed event categories to `staging_dir/update.log`
  by default. Set `config.log_file = None` to disable file logging.

See [the gallery adapter](../examples/gallery/tests/update_banner.rs) for
the two Slint surfaces and [the peer tests](../src/update/peers/tests.rs)
for save, refusal and restart behavior.
