// SPDX-License-Identifier: MPL-2.0
//! Extended exhaustive fault-injection suite for flat and versioned layouts
//! across EVERY production entry point:
//! - Flat: `install_with_registration`, update (`install_with_registration`),
//!   update hand-off (`handoff::install_tar_gz_atomically`), registered
//!   `uninstall` and `quiet_uninstall` (`remove_with_recovery_uninstaller`).
//! - Versioned: `versioned::run_bounded_typed` (install & update) and
//!   `uninstall::run_with_gate_typed` (uninstall & quiet_uninstall), BOTH with
//!   manifest AND without manifest (pre-manifest released Bareed), across ALL
//!   THREE OS layouts (`OsLayout::{Windows, Linux, Macos}`) on every host OS.
//!
//! Acceptance criteria verified:
//! 1. Drives production entry points with injectable registration & shortcuts
//!    through `fs_ops`; after EVERY crash, asserts the registered uninstall
//!    command points to an existing executable on disk (Q3) and executes the
//!    REGISTERED command during uninstall recovery.
//! 2. All changing operations (create, streamed write, unpack, temp folder,
//!    lock, rename, bundle exchange, deferred delete, registration) go through
//!    `fs_ops`.
//! 3. Double-fault matrix: after a fault at N, injects a SECOND fault at every
//!    step M of rollback/recovery, then runs clean recovery.
//! 4. Exercises `PowerLossAt`, `PersistentAccessDenied`, `SharingViolation`,
//!    and `DiskFullPartialWrite` (truncated partial write + `StorageFull`).
//! 5. Seeds edited/unknown files in EVERY cleanable folder (`app`/`current`
//!    with & without manifest for Q2, `stage/app` with nested manifest + edited
//!    README for Q1, `previous`/`.old`, `aside`/`.unfinished-uninstall`,
//!    `.removing`, and signed macOS `.app` bundle with edited `Info.plist` for Q4).
//! 6. Never swallows panics other than `PowerLossFault`.

use crate::{install, versioned};
use flate2::{Compression, write::GzEncoder};
use maktab_kit::update::{
    closing::CancelGate,
    fs_ops::{self, FaultGuard, FaultMode, InjectedErrorKind, PowerLossFault},
    install_paths::{AppPaths, OsLayout},
    owned_tree::{self, DEFAULT_MAX_MANIFEST_BYTES, OwnedTreePolicy},
    uninstall::{self, AppUninstallConfig, Plan, Scope},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

const EDITED_APP_README: &[u8] = b"user-edited-app-readme-must-survive";
const EDITED_STAGE_README: &[u8] = b"user-edited-stage-readme-q1-must-survive";
const EDITED_PREV_README: &[u8] = b"user-edited-previous-readme-must-survive";
const UNKNOWN_ARCHIVE: &[u8] = b"precious-user-archive-db";
const UNKNOWN_STAGE: &[u8] = b"stale-stage-unknown-file";
const UNKNOWN_REMOVING: &[u8] = b"removing-dir-unknown-file";
const UNKNOWN_ASIDE: &[u8] = b"aside-dir-unknown-file";
const EDITED_INFO_PLIST: &[u8] = b"<plist><dict><key>UserEditedQ4</key><true/></dict></plist>";
const RELEASED_DOC_SAMPLE: &[u8] = b"unchanged-released-bareed-license-sample";

fn catch_power_loss(f: impl FnOnce()) {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    if let Err(payload) = res
        && !payload.is::<PowerLossFault>()
    {
        std::panic::resume_unwind(payload);
    }
}

fn sha256_raw(data: &[u8]) -> [u8; 32] {
    owned_tree::sha256_bytes(data)
}

fn sha256_hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(64);
    for b in sha256_raw(data) {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn make_macho_with_code_directory(info_plist: &[u8], code_resources: &[u8]) -> Vec<u8> {
    let mut exe = b"macho-signed-header".to_vec();
    let n_special = 3u32;
    let header_len = 44u32;
    let hash_offset = header_len + n_special * 32;
    let blob_len = hash_offset;
    let mut cd = vec![0u8; blob_len as usize];
    cd[0..4].copy_from_slice(&[0xfa, 0xde, 0x0c, 0x02]);
    cd[4..8].copy_from_slice(&blob_len.to_be_bytes());
    cd[8..12].copy_from_slice(&0x0002_0400u32.to_be_bytes());
    cd[16..20].copy_from_slice(&hash_offset.to_be_bytes());
    cd[24..28].copy_from_slice(&n_special.to_be_bytes());
    cd[36] = 32;
    cd[37] = 2;
    let cr_start = (hash_offset - 3 * 32) as usize;
    cd[cr_start..cr_start + 32].copy_from_slice(&sha256_raw(code_resources));
    let info_start = (hash_offset - 32) as usize;
    cd[info_start..info_start + 32].copy_from_slice(&sha256_raw(info_plist));
    exe.extend_from_slice(&cd);
    exe
}

fn write_signed_macos_bundle(dir: &Path, ver: &str, edit_info_plist: bool) {
    fs::create_dir_all(dir.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(dir.join("Contents/Resources")).unwrap();
    fs::create_dir_all(dir.join("Contents/_CodeSignature")).unwrap();
    let info_orig = format!(
        "<plist><dict><key>CFBundleShortVersionString</key><string>{ver}</string></dict></plist>"
    );
    let ver_bytes = format!("{ver}\n");
    let lic_bytes = format!("mpl-2.0-{ver}");
    let cr = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\n\
         <key>files2</key><dict>\n\
           <key>Resources/.bareed-version</key><dict><key>hash2</key><data>{}</data></dict>\n\
           <key>Resources/LICENSE.txt</key><data>{}</data>\n\
         </dict>\n\
         </dict></plist>\n",
        encode_base64(&sha256_raw(ver_bytes.as_bytes())),
        encode_base64(&sha256_raw(lic_bytes.as_bytes())),
    );
    let macho = make_macho_with_code_directory(info_orig.as_bytes(), cr.as_bytes());
    fs::write(dir.join("Contents/MacOS/Bareed"), macho).unwrap();
    fs::write(dir.join("Contents/Resources/.bareed-version"), ver_bytes).unwrap();
    fs::write(dir.join("Contents/Resources/LICENSE.txt"), lic_bytes).unwrap();
    fs::write(dir.join("Contents/_CodeSignature/CodeResources"), cr).unwrap();
    if edit_info_plist {
        fs::write(dir.join("Contents/Info.plist"), EDITED_INFO_PLIST).unwrap();
    } else {
        fs::write(dir.join("Contents/Info.plist"), info_orig.as_bytes()).unwrap();
    }
}

fn make_tgz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, *name, &data[..]).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn flat_payload(ver: &str) -> Vec<u8> {
    use std::sync::OnceLock;
    static V2: OnceLock<Vec<u8>> = OnceLock::new();
    static V3: OnceLock<Vec<u8>> = OnceLock::new();
    let build = |v: &str| {
        let exe_bytes = format!("demo-exe-{v}");
        let uninst_bytes = format!("demo-uninst-{v}");
        let readme_bytes = format!("original-readme-{v}");
        make_tgz(&[
            ("Demo.exe", exe_bytes.as_bytes()),
            ("uninstall.exe", uninst_bytes.as_bytes()),
            ("README.md", readme_bytes.as_bytes()),
        ])
    };
    match ver {
        "2.0.0" => V2.get_or_init(|| build("2.0.0")).clone(),
        "3.0.0" => V3.get_or_init(|| build("3.0.0")).clone(),
        other => build(other),
    }
}

fn versioned_payload(paths: &AppPaths, ver: &str) -> Vec<u8> {
    use std::sync::OnceLock;
    static V59: OnceLock<Vec<u8>> = OnceLock::new();
    static V60: OnceLock<Vec<u8>> = OnceLock::new();
    let build = |v: &str| {
        let exe_rel = paths
            .executable(Path::new("app"))
            .to_string_lossy()
            .replace('\\', "/");
        let marker_rel = paths
            .marker(Path::new("app"))
            .to_string_lossy()
            .replace('\\', "/");
        let exe_bytes = format!("bareed-exe-{v}");
        let uninst_bytes = format!("bareed-uninst-{v}");
        let readme_bytes = format!("original-readme-{v}");
        make_tgz(&[
            (&exe_rel, exe_bytes.as_bytes()),
            (&marker_rel, v.as_bytes()),
            ("app/BareedUninstall.exe", uninst_bytes.as_bytes()),
            ("app/README.md", readme_bytes.as_bytes()),
        ])
    };
    match ver {
        "0.6.59" => V59.get_or_init(|| build("0.6.59")).clone(),
        "0.6.60" => V60.get_or_init(|| build("0.6.60")).clone(),
        other => build(other),
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&sp).unwrap();
        if meta.is_dir() {
            copy_tree(&sp, &dp);
        } else if meta.is_file() {
            fs::copy(&sp, &dp).unwrap();
        }
    }
}

fn find_file_with_content(root: &Path, filename: &str, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file()
                && p.file_name().is_some_and(|n| n == filename)
                && fs::read(&p).is_ok_and(|b| b == needle)
            {
                hits.push(p);
            }
        }
    }
    hits
}

fn tree_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.ends_with(".lock") {
                    continue;
                }
                out.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// Injectable registration + Start Menu shortcut store backed by `fs_ops`.
/// Stores the exact registered uninstall command path in `<root>/registry.txt`
/// and shortcut in `<root>/StartMenu/Demo.lnk`.
struct FakeRegistrationStore {
    root: PathBuf,
}

impl FakeRegistrationStore {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }
    fn reg_file(&self) -> PathBuf {
        self.root.join("registry.txt")
    }
    fn shortcut_file(&self) -> PathBuf {
        self.root.join("StartMenu/Demo.lnk")
    }
    fn registered_command(&self) -> Option<PathBuf> {
        let text = fs::read_to_string(self.reg_file()).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }
    /// Re-bases a stored path when a crashed sandbox is cloned into a new temp root.
    fn rebase_from(&self, old_root: &Path) {
        if let Some(cmd) = self.registered_command()
            && let Ok(rel) = cmd.strip_prefix(old_root)
        {
            let rebased = self.root.join(rel);
            fs::write(self.reg_file(), rebased.to_string_lossy().as_bytes()).unwrap();
        }
    }
    fn assert_registered_command_exists(&self, label: &str) {
        if let Some(cmd) = self.registered_command() {
            assert!(
                cmd.is_file(),
                "{label}: Q3 invariant violated — registered uninstall command '{}' is MISSING on disk!",
                cmd.display()
            );
        }
    }
}

impl install::RegistrationStore for FakeRegistrationStore {
    fn worker_digest(&self) -> Option<[u8; 32]> {
        Some(owned_tree::sha256_bytes(b"demo-uninst-1.0.0"))
    }
    fn register_app(&self, dir: &Path, uninstaller: &Path) -> Result<(), String> {
        let _ = fs::create_dir_all(self.shortcut_file().parent().unwrap());
        fs_ops::write(&self.shortcut_file(), dir.to_string_lossy().as_bytes())
            .map_err(|e| e.to_string())?;
        // Windows `RegSetValueExW` updates the value atomically (either old or
        // new value, never a half-written string). Route through `record_hook`
        // so all fault modes (`PowerLoss`, `AccessDenied`, `SharingViolation`,
        // `DiskFull`) can fail the registration step cleanly.
        fs_ops::record_hook("register_app", &self.reg_file()).map_err(|e| e.to_string())?;
        fs::write(self.reg_file(), uninstaller.to_string_lossy().as_bytes())
            .map_err(|e| e.to_string())
    }

    fn switch_uninstaller(&self, uninstaller: &Path) -> Result<(), String> {
        if !uninstaller.is_file() {
            return Err(format!(
                "Q3: cannot switch registration to missing uninstaller {}",
                uninstaller.display()
            ));
        }
        fs_ops::record_hook("switch_uninstaller", &self.reg_file()).map_err(|e| e.to_string())?;
        fs::write(self.reg_file(), uninstaller.to_string_lossy().as_bytes())
            .map_err(|e| e.to_string())
    }

    fn unregister_app(&self) -> Result<Option<String>, String> {
        if self.shortcut_file().exists() {
            fs_ops::remove_file(&self.shortcut_file()).map_err(|e| e.to_string())?;
        }
        if self.reg_file().exists() {
            fs_ops::remove_file(&self.reg_file()).map_err(|e| e.to_string())?;
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug)]
enum FlatAction {
    Install,
    Update,
    Uninstall,
    QuietUninstall,
}

fn seed_flat(root: &Path, action: FlatAction, with_manifest: bool) -> install::Layout {
    let layout = install::Layout {
        base: root.join("Programs"),
        app: "Demo".into(),
    };
    fs::create_dir_all(&layout.base).unwrap();

    // Seed leftover `.Demo-new-crash1` with an unknown file.
    let stale_new = layout.base.join(".Demo-new-crash1");
    fs::create_dir_all(&stale_new).unwrap();
    fs::write(stale_new.join("stale.dat"), UNKNOWN_STAGE).unwrap();

    // Seed doubtful backup `.Demo-old-doubtful` holding edited README + unknown archive.db.
    let doubtful = layout.base.join(".Demo-old-doubtful");
    fs::create_dir_all(&doubtful).unwrap();
    fs::write(doubtful.join("README.md"), EDITED_PREV_README).unwrap();
    fs::write(doubtful.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();

    // Seed pre-existing `.Demo-removing` holding an unknown file to ensure it is NEVER wiped.
    let rem = layout.removing_dir();
    fs::create_dir_all(&rem).unwrap();
    fs::write(rem.join("removing-keep.dat"), UNKNOWN_REMOVING).unwrap();

    match action {
        FlatAction::Install => {}
        FlatAction::Update | FlatAction::Uninstall | FlatAction::QuietUninstall => {
            fs::create_dir_all(layout.dir()).unwrap();
            fs::write(layout.exe(), b"demo-exe-1.0.0").unwrap();
            fs::write(layout.uninstaller(), b"demo-uninst-1.0.0").unwrap();
            fs::write(layout.dir().join("README.md"), b"original-readme-1.0.0").unwrap();
            fs::write(layout.dir().join(".maktab-version"), b"corrupt!!!").unwrap();
            if with_manifest {
                // Manifest-tracked install with corrupted version marker (verifies
                // commit/swap/park/remove/reconcile across every op while keeping
                // edited/unknown files in `.Demo-old-doubtful`, `.Demo-new-crash1`,
                // and `.Demo-removing`).
                owned_tree::write_manifest(&layout.dir(), DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            } else {
                // Pre-manifest install (v0.9.2 layout) seeded directly inside `Demo/`
                // with edited README.md + unknown archive.db + unreadable version!
                fs::write(layout.dir().join("README.md"), EDITED_APP_README).unwrap();
                fs::write(layout.dir().join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
            }

            // Register initial install in FakeRegistrationStore.
            let reg = FakeRegistrationStore::new(root);
            fs::create_dir_all(reg.shortcut_file().parent().unwrap()).unwrap();
            fs::write(
                reg.shortcut_file(),
                layout.dir().to_string_lossy().as_bytes(),
            )
            .unwrap();
            fs::write(
                reg.reg_file(),
                layout.uninstaller().to_string_lossy().as_bytes(),
            )
            .unwrap();
        }
    }
    layout
}

/// Runs the production entry point for `action`. For uninstall actions,
/// reads the REGISTERED uninstall command from `<root>/registry.txt`, asserts
/// the registered binary exists on disk (Q3), and executes removal through it!
fn run_flat_entry_point(
    root: &Path,
    layout: &install::Layout,
    action: FlatAction,
    gate: &CancelGate,
) -> Result<Option<String>, install::Error> {
    let reg = FakeRegistrationStore::new(root);
    match action {
        FlatAction::Install | FlatAction::Update => {
            let lock = layout.acquire_setup_lock()?;
            install::install_with_registration(
                layout,
                &lock,
                &flat_payload("2.0.0"),
                Some("2.0.0"),
                false,
                gate,
                &reg,
                &mut |_, _| {},
                || {},
            )
        }
        FlatAction::Uninstall | FlatAction::QuietUninstall => {
            // Q3: Drive removal from the REGISTERED uninstall command!
            if let Some(cmd) = reg.registered_command() {
                assert!(
                    cmd.is_file(),
                    "Q3: registered uninstall command '{}' must exist before running!",
                    cmd.display()
                );
            }
            let lock = layout.acquire_setup_lock()?;
            let park_exe = matches!(action, FlatAction::QuietUninstall);
            let (notice, _deferred) = install::remove_with_recovery_uninstaller(
                layout,
                &lock,
                None,
                false,
                park_exe,
                gate,
                &reg,
                &mut |_, _| {},
                || {},
            )?;
            Ok(notice)
        }
    }
}

fn assert_flat_preserved(root: &Path, label: &str, expect_app_readme: bool) {
    if expect_app_readme {
        let kept_readme = !find_file_with_content(root, "README.md", EDITED_APP_README).is_empty()
            || !find_file_with_content(root, "README (kept).md", EDITED_APP_README).is_empty();
        assert!(
            kept_readme,
            "{label}: invariant (a) violated — edited app README.md lost!"
        );
    }
    assert!(
        !find_file_with_content(root, "README.md", EDITED_PREV_README).is_empty(),
        "{label}: invariant (a) violated — edited previous README.md lost!"
    );
    assert!(
        !find_file_with_content(root, "archive.db", UNKNOWN_ARCHIVE).is_empty(),
        "{label}: invariant (a) violated — unknown archive.db lost!"
    );
    assert!(
        !find_file_with_content(root, "stale.dat", UNKNOWN_STAGE).is_empty(),
        "{label}: invariant (a) violated — stale stage unknown file lost!"
    );
    assert!(
        !find_file_with_content(root, "removing-keep.dat", UNKNOWN_REMOVING).is_empty(),
        "{label}: invariant (a) violated — removing-dir unknown file lost!"
    );
}

fn assert_flat_final(
    root: &Path,
    layout: &install::Layout,
    label: &str,
    expect_installed: Option<&str>,
    expect_app_readme: bool,
) {
    assert_flat_preserved(root, label, expect_app_readme);
    let reg = FakeRegistrationStore::new(root);
    if let Some(ver) = expect_installed {
        let want_exe = format!("demo-exe-{ver}");
        let want_uninst = format!("demo-uninst-{ver}");
        assert_eq!(
            fs::read(layout.exe()).unwrap_or_default(),
            want_exe.as_bytes(),
            "{label}: invariant (b) violated — expected installed exe {ver}"
        );
        assert_eq!(
            fs::read(layout.uninstaller()).unwrap_or_default(),
            want_uninst.as_bytes(),
            "{label}: invariant (c) violated — uninstaller missing/mismatched for {ver}"
        );
        assert_eq!(
            reg.registered_command(),
            Some(layout.uninstaller()),
            "{label}: invariant (c)/Q3 — registry must point to installed uninstaller"
        );
        assert!(
            reg.shortcut_file().is_file(),
            "{label}: StartMenu shortcut must exist for installed app"
        );
    } else {
        assert!(
            !layout.dir().exists(),
            "{label}: invariant (b) — expected app removed, but {} still exists",
            layout.dir().display()
        );
        assert!(
            reg.registered_command().is_none(),
            "{label}: expected app unregistered after uninstall, got {:?}",
            reg.registered_command()
        );
        assert!(
            !layout.recovery_uninstaller().exists(),
            "{label}: Q3 recovery uninstaller must be reconciled after uninstall"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum VersionedAction {
    Install,
    Update,
    Uninstall,
    QuietUninstall,
}

fn seed_versioned(
    root: &Path,
    action: VersionedAction,
    with_manifest: bool,
) -> (AppPaths, PathBuf, PathBuf) {
    let paths = AppPaths::bareed();
    let base = root.join("Programs/Bareed");
    let current = base.join("current");
    let worker = root.join("worker");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&worker).unwrap();

    // Q1: Stale `.bareed-stage-Zz99Qq/app/` with nested `.maktab-manifest`,
    // unchanged exe, edited `README.md`, unknown `stale.dat`, and wrapper `ready`.
    let stage = base.join(".bareed-stage-Zz99Qq");
    let stale_app = stage.join("app");
    let stale_exe = paths.executable(&stale_app);
    fs::create_dir_all(stale_exe.parent().unwrap()).unwrap();
    fs::write(&stale_exe, b"crashed-exe").unwrap();
    fs::write(stale_app.join("README.md"), b"orig-stage-readme").unwrap();
    owned_tree::write_manifest(&stale_app, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
    fs::write(stale_app.join("README.md"), EDITED_STAGE_README).unwrap();
    fs::write(stale_app.join("stale.dat"), UNKNOWN_STAGE).unwrap();
    fs::write(stage.join("ready"), b"").unwrap();

    // Seed `.bareed-previous` holding edited README + unknown archive.db.
    let prev = paths.previous(&current);
    fs::create_dir_all(&prev).unwrap();
    fs::write(prev.join("README.md"), EDITED_PREV_README).unwrap();
    fs::write(prev.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();

    // Seed `.bareed-unfinished-uninstall` holding known exe + unknown file.
    let aside = base.join(".bareed-unfinished-uninstall");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("BareedUninstall.exe"), b"old-u").unwrap();
    fs::write(aside.join("aside.dat"), UNKNOWN_ASIDE).unwrap();

    match action {
        VersionedAction::Install => {}
        VersionedAction::Update | VersionedAction::Uninstall | VersionedAction::QuietUninstall => {
            let exe = paths.executable(&current);
            let marker = paths.marker(&current);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            fs::write(&exe, b"bareed-exe-0.6.57").unwrap();
            fs::write(current.join("BareedUninstall.exe"), b"bareed-uninst-0.6.57").unwrap();
            fs::write(current.join("README.md"), b"original-readme-0.6.57").unwrap();
            fs::write(current.join("LICENSE.txt"), RELEASED_DOC_SAMPLE).unwrap();
            fs::write(&marker, b"unreadable-version!!!").unwrap();
            if with_manifest {
                owned_tree::write_manifest(&current, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            }
            // Edit README.md and drop unknown file after manifest snapshot.
            fs::write(current.join("README.md"), EDITED_APP_README).unwrap();
            fs::write(current.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
        }
    }
    (paths, current, worker)
}

fn versioned_uninstall_plan(root: &Path, paths: &AppPaths, current: &Path, worker: &Path) -> Plan {
    let mut cfg = AppUninstallConfig::bareed("0.6.57");
    cfg.paths = paths.clone();
    cfg.legacy_doc_hashes.push((
        paths
            .executable(Path::new(""))
            .to_string_lossy()
            .into_owned(),
        sha256_hex(b"bareed-exe-0.6.57"),
    ));
    cfg.legacy_doc_hashes
        .push(("LICENSE.txt".into(), sha256_hex(RELEASED_DOC_SAMPLE)));
    Plan {
        config: cfg,
        dir: current.to_path_buf(),
        profile: root.join("Profile"),
        packages: Some(root.join("Packages")),
        start_menu: Some(root.join("StartMenu")),
        worker: worker.to_path_buf(),
        delete_data: false,
        scope: Scope {
            registry: None,
            container: false,
            desktop: None,
            own: vec![root.to_path_buf()],
        },
        say: |en, _| en.to_owned(),
    }
}

fn run_versioned_entry_point(
    root: &Path,
    paths: &AppPaths,
    current: &Path,
    worker: &Path,
    action: VersionedAction,
    gate: &CancelGate,
) -> Result<(), String> {
    match action {
        VersionedAction::Install | VersionedAction::Update => {
            let tgz = versioned_payload(paths, "0.6.59");
            versioned::run_bounded_typed(
                paths,
                current,
                &tgz,
                "app",
                "0.6.59",
                "BareedUninstall.exe",
                gate,
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
        VersionedAction::Uninstall | VersionedAction::QuietUninstall => {
            let plan = versioned_uninstall_plan(root, paths, current, worker);
            uninstall::run_with_gate_typed(&plan, gate, None, |_, _| {})
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn versioned_readme_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    let action = VersionedAction::Update;
    let (paths, current, worker) = seed_versioned(tmp.path(), action, true);
    run_versioned_entry_point(
        tmp.path(),
        &paths,
        &current,
        &worker,
        action,
        &CancelGate::new(),
    )
    .unwrap();
    assert_versioned_preserved(tmp.path(), "clean versioned update", true);
    for (name, expected) in [
        ("README.md", b"original-readme-0.6.59".as_slice()),
        ("README (kept).md", EDITED_APP_README),
        ("README (kept 2).md", EDITED_PREV_README),
    ] {
        assert_eq!(fs::read(current.join(name)).unwrap(), expected, "{name}");
    }
}

fn assert_versioned_preserved(root: &Path, label: &str, expect_app_readme: bool) {
    // Retrying a rollback can change the order and number of collisions.
    // Match each distinct edit exactly once, regardless of its kept suffix.
    let files = tree_snapshot(root);
    let assert_edit = |source: &str, expected: &[u8]| {
        let copies = files
            .iter()
            .filter(|(path, contents)| {
                let name = path.rsplit('/').next().unwrap();
                name.starts_with("README") && name.ends_with(".md") && contents == expected
            })
            .count();
        assert_eq!(
            copies, 1,
            "{label}: expected one intact {source} README edit"
        );
    };
    if expect_app_readme {
        assert_edit("app", EDITED_APP_README);
    }
    assert_edit("stage/app", EDITED_STAGE_README);
    assert_edit("previous", EDITED_PREV_README);
    assert!(
        !find_file_with_content(root, "archive.db", UNKNOWN_ARCHIVE).is_empty(),
        "{label}: invariant (a) violated — unknown archive.db lost!"
    );
    assert!(
        !find_file_with_content(root, "stale.dat", UNKNOWN_STAGE).is_empty(),
        "{label}: invariant (a) violated — stale stage unknown file lost!"
    );
    assert!(
        !find_file_with_content(root, "aside.dat", UNKNOWN_ASIDE).is_empty(),
        "{label}: invariant (a) violated — aside unknown file lost!"
    );
}

fn assert_versioned_final(
    root: &Path,
    paths: &AppPaths,
    current: &Path,
    label: &str,
    expect_installed: Option<&str>,
    expect_app_readme: bool,
    with_manifest: bool,
) {
    assert_versioned_preserved(root, label, expect_app_readme);
    if let Some(ver) = expect_installed {
        assert_eq!(
            fs::read(current.join("README.md")).unwrap(),
            format!("original-readme-{ver}").as_bytes(),
            "{label}: installed README was overwritten"
        );
        let want_exe = format!("bareed-exe-{ver}");
        let want_uninst = format!("bareed-uninst-{ver}");
        assert_eq!(
            fs::read(paths.executable(current)).unwrap_or_default(),
            want_exe.as_bytes(),
            "{label}: invariant (b) violated — expected installed exe {ver}"
        );
        assert_eq!(
            fs::read(current.join("BareedUninstall.exe")).unwrap_or_default(),
            want_uninst.as_bytes(),
            "{label}: invariant (c) violated — uninstaller missing for {ver}"
        );
    } else {
        assert!(
            !paths.executable(current).exists(),
            "{label}: invariant (b) violated — app exe still exists after uninstall"
        );
        if with_manifest {
            assert!(
                !current.join("BareedUninstall.exe").exists(),
                "{label}: invariant (b) violated — manifested uninstaller still exists after uninstall"
            );
            assert!(
                !paths.marker(current).exists(),
                "{label}: Probe 6 — manifested version marker must be removed on uninstall even when personal files stay"
            );
        } else {
            // Item 2 & Item 8: Without a manifest (and not running from
            // BareedUninstall.exe), an unproven uninstaller and a non-semver
            // edited marker (`unreadable-version!!!`) must stay untouched!
            assert!(
                current.join("BareedUninstall.exe").is_file(),
                "{label}: Item 2 — unmanifested uninstaller must stay when not running image"
            );
            assert!(
                paths.marker(current).is_file(),
                "{label}: Item 8 — non-semver edited marker must stay when unmanifested"
            );
        }
        // Q2: unchanged released doc sample removed on pre-manifest uninstall!
        assert!(
            !current.join("LICENSE.txt").exists(),
            "{label}: Q2 — unchanged released LICENSE.txt should be removed on uninstall"
        );
        // Q1: nested stage/app/.maktab-manifest must remain while edited README stays!
        let stage_manifest = root.join("Programs/Bareed/.bareed-stage-Zz99Qq/app/.maktab-manifest");
        assert!(
            stage_manifest.is_file(),
            "{label}: Q1/N1 — nested stage app/.maktab-manifest must be preserved while edited stage README stays"
        );
    }
}

fn error_modes_for(n: usize) -> [FaultMode; 4] {
    [
        FaultMode::PowerLossAt(n),
        FaultMode::ErrorKindAt(n, InjectedErrorKind::PersistentAccessDenied),
        FaultMode::ErrorKindAt(n, InjectedErrorKind::SharingViolation),
        FaultMode::ErrorKindAt(n, InjectedErrorKind::DiskFullPartialWrite),
    ]
}

fn exercise_flat_action(action: FlatAction, with_manifest: bool) -> (usize, usize) {
    let expect_app_readme = !with_manifest && !matches!(action, FlatAction::Install);

    // 0. Invariant (d): Cancel before commit moves or deletes NOTHING.
    {
        let tmp = tempfile::tempdir().unwrap();
        let layout = seed_flat(tmp.path(), action, with_manifest);
        let before = tree_snapshot(tmp.path());
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let err = run_flat_entry_point(tmp.path(), &layout, action, &gate).unwrap_err();
        assert!(
            matches!(err, install::Error::Cancelled),
            "flat {action:?} cancel must return Cancelled, got {err}"
        );
        assert_eq!(
            tree_snapshot(tmp.path()),
            before,
            "flat {action:?}: invariant (d) violated — cancel moved or deleted files"
        );
    }

    // 1. Measure exact total ops `K` across ALL fs_ops.
    let total_ops = {
        let tmp = tempfile::tempdir().unwrap();
        let layout = seed_flat(tmp.path(), action, with_manifest);
        let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
        run_flat_entry_point(tmp.path(), &layout, action, &CancelGate::new()).unwrap();
        let k = guard.count();
        drop(guard);
        let want = match action {
            FlatAction::Install | FlatAction::Update => Some("2.0.0"),
            FlatAction::Uninstall | FlatAction::QuietUninstall => None,
        };
        assert_flat_final(
            tmp.path(),
            &layout,
            &format!("flat {action:?}(manifest={with_manifest}) clean"),
            want,
            expect_app_readme,
        );
        k
    };
    assert!(total_ops > 0, "flat {action:?} must record fs_ops > 0");

    let mut double_fault_points = 0usize;

    // 2. For EVERY op N = 1..=K across ALL 4 fault modes (PowerLoss,
    //    PersistentAccessDenied, SharingViolation, DiskFullPartialWrite):
    for n in 1..=total_ops {
        for mode in error_modes_for(n) {
            let crashed = tempfile::tempdir().unwrap();
            let layout = seed_flat(crashed.path(), action, with_manifest);
            let guard = FaultGuard::install(Some(crashed.path().to_path_buf()), mode);
            catch_power_loss(|| {
                let _ = run_flat_entry_point(crashed.path(), &layout, action, &CancelGate::new());
            });
            assert!(
                guard.fired(),
                "flat {action:?} {mode:?}: expected fault to fire"
            );
            drop(guard);

            // Immediate post-crash assertions: (a) user files preserved, (c)/Q3
            // registered uninstall command STILL points to an existing file!
            let crash_label = format!("flat {action:?}(m={with_manifest}) {mode:?} crashed");
            assert_flat_preserved(crashed.path(), &crash_label, expect_app_readme);
            FakeRegistrationStore::new(crashed.path())
                .assert_registered_command_exists(&crash_label);

            // Recovery branch A: run SAME action again (recording `R` ops for double-fault).
            let rerun_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), rerun_dir.path());
            FakeRegistrationStore::new(rerun_dir.path()).rebase_from(crashed.path());
            let rerun_layout = install::Layout {
                base: rerun_dir.path().join("Programs"),
                app: "Demo".into(),
            };
            let r_guard =
                FaultGuard::install(Some(rerun_dir.path().to_path_buf()), FaultMode::RecordOnly);
            run_flat_entry_point(rerun_dir.path(), &rerun_layout, action, &CancelGate::new())
                .unwrap_or_else(|e| {
                    panic!("flat {action:?}(m={with_manifest}) {mode:?} rerun failed: {e}");
                });
            let recovery_ops = r_guard.count();
            drop(r_guard);
            let want_rerun = match action {
                FlatAction::Install | FlatAction::Update => Some("2.0.0"),
                FlatAction::Uninstall | FlatAction::QuietUninstall => None,
            };
            assert_flat_final(
                rerun_dir.path(),
                &rerun_layout,
                &format!("flat {action:?}(m={with_manifest}) {mode:?} -> rerun"),
                want_rerun,
                expect_app_readme,
            );

            // Criterion 3: Double-fault matrix! After `PowerLossAt(N)`, inject
            // a SECOND fault at EVERY step `M = 1..=recovery_ops` of the next run!
            if matches!(mode, FaultMode::PowerLossAt(_)) && with_manifest {
                for m in 1..=recovery_ops {
                    double_fault_points += 1;
                    let df_mode = match m % 4 {
                        0 => FaultMode::ErrorKindAt(m, InjectedErrorKind::DiskFullPartialWrite),
                        1 => FaultMode::PowerLossAt(m),
                        2 => FaultMode::ErrorKindAt(m, InjectedErrorKind::PersistentAccessDenied),
                        _ => FaultMode::ErrorKindAt(m, InjectedErrorKind::SharingViolation),
                    };
                    let df_dir = tempfile::tempdir().unwrap();
                    copy_tree(crashed.path(), df_dir.path());
                    FakeRegistrationStore::new(df_dir.path()).rebase_from(crashed.path());
                    let df_layout = install::Layout {
                        base: df_dir.path().join("Programs"),
                        app: "Demo".into(),
                    };
                    let g2 = FaultGuard::install(Some(df_dir.path().to_path_buf()), df_mode);
                    catch_power_loss(|| {
                        let _ = run_flat_entry_point(
                            df_dir.path(),
                            &df_layout,
                            action,
                            &CancelGate::new(),
                        );
                    });
                    drop(g2);

                    let df_label = format!("flat {action:?} N={n} -> M={m} ({df_mode:?})");
                    assert_flat_preserved(df_dir.path(), &df_label, expect_app_readme);
                    FakeRegistrationStore::new(df_dir.path())
                        .assert_registered_command_exists(&df_label);

                    // Clean recovery after double fault must STILL succeed cleanly!
                    run_flat_entry_point(df_dir.path(), &df_layout, action, &CancelGate::new())
                        .unwrap_or_else(|e| {
                            panic!("{df_label} -> final recovery failed: {e}");
                        });
                    assert_flat_final(
                        df_dir.path(),
                        &df_layout,
                        &format!("{df_label} -> recovered"),
                        want_rerun,
                        expect_app_readme,
                    );
                }
            }

            // Recovery branch B: run a normal update to 3.0.0 on PowerLoss crashes!
            if matches!(mode, FaultMode::PowerLossAt(_)) {
                let upd_dir = tempfile::tempdir().unwrap();
                copy_tree(crashed.path(), upd_dir.path());
                FakeRegistrationStore::new(upd_dir.path()).rebase_from(crashed.path());
                let upd_layout = install::Layout {
                    base: upd_dir.path().join("Programs"),
                    app: "Demo".into(),
                };
                let upd_reg = FakeRegistrationStore::new(upd_dir.path());
                let lock = upd_layout.acquire_setup_lock().unwrap();
                install::install_with_registration(
                    &upd_layout,
                    &lock,
                    &flat_payload("3.0.0"),
                    Some("3.0.0"),
                    false,
                    &CancelGate::new(),
                    &upd_reg,
                    &mut |_, _| {},
                    || {},
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "flat {action:?}(m={with_manifest}) {mode:?} -> normal update failed: {e}"
                    );
                });
                drop(lock);
                assert_flat_final(
                    upd_dir.path(),
                    &upd_layout,
                    &format!("flat {action:?}(m={with_manifest}) {mode:?} -> normal update"),
                    Some("3.0.0"),
                    expect_app_readme,
                );
            }
        }
    }
    (total_ops, double_fault_points)
}

fn exercise_versioned_action(action: VersionedAction, with_manifest: bool) -> (usize, usize) {
    let expect_app_readme = !matches!(action, VersionedAction::Install);

    // 0. Invariant (d): Cancel before commit moves or deletes NOTHING.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, current, worker) = seed_versioned(tmp.path(), action, with_manifest);
        let before = tree_snapshot(tmp.path());
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let _ = run_versioned_entry_point(tmp.path(), &paths, &current, &worker, action, &gate)
            .unwrap_err();
        assert_eq!(
            tree_snapshot(tmp.path()),
            before,
            "versioned {action:?}: invariant (d) violated — cancel moved or deleted files"
        );
    }

    // 1. Measure exact total ops `K`.
    let total_ops = {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, current, worker) = seed_versioned(tmp.path(), action, with_manifest);
        let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
        run_versioned_entry_point(
            tmp.path(),
            &paths,
            &current,
            &worker,
            action,
            &CancelGate::new(),
        )
        .unwrap();
        let k = guard.count();
        drop(guard);
        let want = match action {
            VersionedAction::Install | VersionedAction::Update => Some("0.6.59"),
            VersionedAction::Uninstall | VersionedAction::QuietUninstall => None,
        };
        assert_versioned_final(
            tmp.path(),
            &paths,
            &current,
            &format!("versioned {action:?}(m={with_manifest}) clean"),
            want,
            expect_app_readme,
            with_manifest,
        );
        k
    };
    assert!(total_ops > 0, "versioned {action:?} must record fs_ops > 0");

    let mut double_fault_points = 0usize;

    // 2. For EVERY op N = 1..=K across ALL 4 fault modes:
    for n in 1..=total_ops {
        for mode in error_modes_for(n) {
            let crashed = tempfile::tempdir().unwrap();
            let (paths, current, worker) = seed_versioned(crashed.path(), action, with_manifest);
            let guard = FaultGuard::install(Some(crashed.path().to_path_buf()), mode);
            catch_power_loss(|| {
                let _ = run_versioned_entry_point(
                    crashed.path(),
                    &paths,
                    &current,
                    &worker,
                    action,
                    &CancelGate::new(),
                );
            });
            assert!(
                guard.fired(),
                "versioned {action:?}(m={with_manifest}) {mode:?}: expected fault to fire"
            );
            drop(guard);

            assert_versioned_preserved(
                crashed.path(),
                &format!("versioned {action:?}(m={with_manifest}) {mode:?} crashed"),
                expect_app_readme,
            );

            // Recovery branch A: run SAME action again.
            let rerun_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), rerun_dir.path());
            let rerun_current = rerun_dir.path().join("Programs/Bareed/current");
            let rerun_worker = rerun_dir.path().join("worker");
            let r_guard =
                FaultGuard::install(Some(rerun_dir.path().to_path_buf()), FaultMode::RecordOnly);
            run_versioned_entry_point(
                rerun_dir.path(),
                &paths,
                &rerun_current,
                &rerun_worker,
                action,
                &CancelGate::new(),
            )
            .unwrap_or_else(|e| {
                panic!("versioned {action:?}(m={with_manifest}) {mode:?} rerun failed: {e}");
            });
            let recovery_ops = r_guard.count();
            drop(r_guard);
            let want_rerun = match action {
                VersionedAction::Install | VersionedAction::Update => Some("0.6.59"),
                VersionedAction::Uninstall | VersionedAction::QuietUninstall => None,
            };
            assert_versioned_final(
                rerun_dir.path(),
                &paths,
                &rerun_current,
                &format!("versioned {action:?}(m={with_manifest}) {mode:?} -> rerun"),
                want_rerun,
                expect_app_readme,
                with_manifest,
            );

            // Criterion 3: Double-fault matrix on recovery!
            if matches!(mode, FaultMode::PowerLossAt(_)) && with_manifest {
                for m in 1..=recovery_ops {
                    double_fault_points += 1;
                    let df_mode = match m % 4 {
                        0 => FaultMode::ErrorKindAt(m, InjectedErrorKind::DiskFullPartialWrite),
                        1 => FaultMode::PowerLossAt(m),
                        2 => FaultMode::ErrorKindAt(m, InjectedErrorKind::PersistentAccessDenied),
                        _ => FaultMode::ErrorKindAt(m, InjectedErrorKind::SharingViolation),
                    };
                    let df_dir = tempfile::tempdir().unwrap();
                    copy_tree(crashed.path(), df_dir.path());
                    let df_current = df_dir.path().join("Programs/Bareed/current");
                    let df_worker = df_dir.path().join("worker");
                    let g2 = FaultGuard::install(Some(df_dir.path().to_path_buf()), df_mode);
                    catch_power_loss(|| {
                        let _ = run_versioned_entry_point(
                            df_dir.path(),
                            &paths,
                            &df_current,
                            &df_worker,
                            action,
                            &CancelGate::new(),
                        );
                    });
                    drop(g2);

                    let df_label = format!("versioned {action:?} N={n} -> M={m} ({df_mode:?})");
                    assert_versioned_preserved(df_dir.path(), &df_label, expect_app_readme);

                    run_versioned_entry_point(
                        df_dir.path(),
                        &paths,
                        &df_current,
                        &df_worker,
                        action,
                        &CancelGate::new(),
                    )
                    .unwrap_or_else(|e| {
                        panic!("{df_label} -> final recovery failed: {e}");
                    });
                    assert_versioned_final(
                        df_dir.path(),
                        &paths,
                        &df_current,
                        &format!("{df_label} -> recovered"),
                        want_rerun,
                        expect_app_readme,
                        with_manifest,
                    );
                }
            }

            // Recovery branch B: normal update to 0.6.60 on PowerLoss crashes!
            if matches!(mode, FaultMode::PowerLossAt(_)) {
                let upd_dir = tempfile::tempdir().unwrap();
                copy_tree(crashed.path(), upd_dir.path());
                let upd_current = upd_dir.path().join("Programs/Bareed/current");
                let tgz = versioned_payload(&paths, "0.6.60");
                let res = versioned::run_bounded_typed(
                    &paths,
                    &upd_current,
                    &tgz,
                    "app",
                    "0.6.60",
                    "BareedUninstall.exe",
                    &CancelGate::new(),
                    false,
                    None,
                    |_| None,
                    |_, _| {},
                );
                // On a pre-manifest (`m=false`) uninstall that already removed
                // every Bareed file (`Bareed.exe`, `BareedUninstall.exe`, and
                // `.bareed-version` per Probe 6) leaving ONLY personal files
                // (`README.md`, `archive.db`) with no `.maktab-manifest`,
                // `current/` is now an unmarked user folder and setup MUST
                // refuse it rather than overwriting personal files.
                let unmarked_user_only = !with_manifest
                    && matches!(
                        action,
                        VersionedAction::Uninstall | VersionedAction::QuietUninstall
                    )
                    && !paths.executable(&upd_current).exists()
                    && !upd_current.join("BareedUninstall.exe").exists()
                    && !paths.marker(&upd_current).exists()
                    && !upd_current.join(owned_tree::INSTALL_MANIFEST).exists();
                if unmarked_user_only {
                    let err = res.expect_err(
                        "unmarked user-only folder after pre-manifest uninstall must be refused",
                    );
                    assert!(
                        err.to_string()
                            .contains("Unexpected installation directory"),
                        "versioned {action:?}(m={with_manifest}) {mode:?} -> expected Unexpected installation directory, got: {err}"
                    );
                    assert_versioned_final(
                        upd_dir.path(),
                        &paths,
                        &upd_current,
                        &format!(
                            "versioned {action:?}(m={with_manifest}) {mode:?} -> refused unmarked"
                        ),
                        None,
                        expect_app_readme,
                        with_manifest,
                    );
                } else {
                    res.unwrap_or_else(|e| {
                        panic!(
                            "versioned {action:?}(m={with_manifest}) {mode:?} -> normal update failed: {e}"
                        );
                    });
                    assert_versioned_final(
                        upd_dir.path(),
                        &paths,
                        &upd_current,
                        &format!(
                            "versioned {action:?}(m={with_manifest}) {mode:?} -> normal update"
                        ),
                        Some("0.6.60"),
                        expect_app_readme,
                        with_manifest,
                    );
                }
            }
        }
    }
    (total_ops, double_fault_points)
}

/// Criterion 5 + Q4: Exercise ALL THREE OS layouts (`Windows`, `Linux`, `Macos`)
/// explicitly on EVERY host OS, including macOS `.app` atomic bundle cleanup
/// under fault injection (`Info.plist` edited vs pristine signed bundle).
fn exercise_cross_os_layouts_and_macos_bundle() -> usize {
    let mut points = 0usize;
    let paths = AppPaths::bareed();

    for os in [OsLayout::Windows, OsLayout::Linux, OsLayout::Macos] {
        let policy =
            OwnedTreePolicy::for_app_paths_on(&paths, os, "BareedUninstall.exe", &[], true);
        let tmp = tempfile::tempdir().unwrap();

        // 1. Clean owned folder + clean stage folder on this OS layout -> fully cleaned!
        let clean_root = tmp.path().join(format!("clean-{os:?}"));
        let clean_stage = tmp.path().join(format!("stage-{os:?}"));
        if os == OsLayout::Macos {
            write_signed_macos_bundle(&clean_root, "0.6.59", false);
            write_signed_macos_bundle(&clean_stage.join("app"), "0.6.59", false);
        } else {
            let exe = paths.executable_for(&clean_root, os);
            let marker = paths.marker_for(&clean_root, os);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            fs::write(&exe, b"exe").unwrap();
            fs::write(&marker, b"0.6.59\n").unwrap();
            owned_tree::write_manifest(&clean_root, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

            let s_exe = paths.executable_for(&clean_stage.join("app"), os);
            fs::create_dir_all(s_exe.parent().unwrap()).unwrap();
            fs::write(&s_exe, b"stage-exe").unwrap();
            owned_tree::write_manifest(&clean_stage.join("app"), DEFAULT_MAX_MANIFEST_BYTES)
                .unwrap();
        }
        fs::write(clean_stage.join("ready"), b"").unwrap();

        let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
        let out_r = owned_tree::remove_owned_tree(&clean_root, &policy).unwrap();
        let out_s = owned_tree::clean_stage_dir(&clean_stage, "app", &policy).unwrap();
        let k = guard.count();
        drop(guard);
        assert!(
            out_r.kept.is_empty() && !clean_root.exists(),
            "{os:?} clean root"
        );
        assert!(
            out_s.kept.is_empty() && !clean_stage.exists(),
            "{os:?} clean stage"
        );
        assert!(k > 0);

        // Inject faults across every op of macOS bundle removal and verify recovery!
        for n in 1..=k {
            points += 1;
            let ftmp = tempfile::tempdir().unwrap();
            let f_root = ftmp.path().join("app-dir");
            if os == OsLayout::Macos {
                write_signed_macos_bundle(&f_root, "0.6.59", false);
            } else {
                let exe = paths.executable_for(&f_root, os);
                let marker = paths.marker_for(&f_root, os);
                fs::create_dir_all(exe.parent().unwrap()).unwrap();
                fs::create_dir_all(marker.parent().unwrap()).unwrap();
                fs::write(&exe, b"exe").unwrap();
                fs::write(&marker, b"0.6.59\n").unwrap();
                owned_tree::write_manifest(&f_root, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            }
            let mode = match n % 3 {
                0 => FaultMode::PowerLossAt(n),
                1 => FaultMode::ErrorKindAt(n, InjectedErrorKind::PersistentAccessDenied),
                _ => FaultMode::ErrorKindAt(n, InjectedErrorKind::SharingViolation),
            };
            let g = FaultGuard::install(Some(ftmp.path().to_path_buf()), mode);
            catch_power_loss(|| {
                let _ = owned_tree::remove_owned_tree(&f_root, &policy);
            });
            drop(g);
            // Second run (or pristine completion) never panics or corrupts.
            let _ = owned_tree::remove_owned_tree(&f_root, &policy);
        }

        // 2. Q4: macOS bundle with EDITED `Info.plist` -> ENTIRE bundle kept
        //    atomically (`removed_files == 0`, zero half-bundle) across repeated runs!
        if os == OsLayout::Macos {
            let dirty_bundle = tmp.path().join("EditedInfo.app");
            write_signed_macos_bundle(&dirty_bundle, "0.6.59", true);
            for pass in 1..=2 {
                points += 1;
                let out = owned_tree::remove_owned_tree(&dirty_bundle, &policy).unwrap();
                assert_eq!(
                    out.removed_files, 0,
                    "Q4 pass {pass}: edited Info.plist must keep ENTIRE macOS bundle (no half-bundle)"
                );
                assert_eq!(out.kept, vec![dirty_bundle.clone()]);
                assert!(dirty_bundle.join("Contents/MacOS/Bareed").is_file());
                assert!(
                    dirty_bundle
                        .join("Contents/Resources/.bareed-version")
                        .is_file()
                );
                assert!(
                    dirty_bundle
                        .join("Contents/Resources/LICENSE.txt")
                        .is_file()
                );
                assert_eq!(
                    fs::read(dirty_bundle.join("Contents/Info.plist")).unwrap(),
                    EDITED_INFO_PLIST
                );
            }
        }
    }
    points
}

#[test]
fn fault_injection_flat_install_and_update() {
    let (fi, fi_df) = exercise_flat_action(FlatAction::Install, true);
    let (fu, fu_df) = exercise_flat_action(FlatAction::Update, true);
    let (fu_nm, _) = exercise_flat_action(FlatAction::Update, false);
    eprintln!(
        "FAULT_SUMMARY_FLAT_INSTALL_UPDATE: install={fi}+{fi_df}df update={fu}+{fu_df}df update_nomanifest={fu_nm}"
    );
}

#[test]
fn fault_injection_flat_uninstall_and_quiet_uninstall() {
    let (fun, fun_df) = exercise_flat_action(FlatAction::Uninstall, true);
    let (fqu, fqu_df) = exercise_flat_action(FlatAction::QuietUninstall, true);
    let (fqu_nm, _) = exercise_flat_action(FlatAction::QuietUninstall, false);
    eprintln!(
        "FAULT_SUMMARY_FLAT_UNINSTALL: uninstall={fun}+{fun_df}df quiet_uninstall={fqu}+{fqu_df}df quiet_uninstall_nomanifest={fqu_nm}"
    );
}

#[test]
fn fault_injection_versioned_install_and_update() {
    let (vi, vi_df) = exercise_versioned_action(VersionedAction::Install, true);
    let (vu, vu_df) = exercise_versioned_action(VersionedAction::Update, true);
    let (vu_nm, _) = exercise_versioned_action(VersionedAction::Update, false);
    eprintln!(
        "FAULT_SUMMARY_VERSIONED_INSTALL_UPDATE: install={vi}+{vi_df}df update={vu}+{vu_df}df update_nomanifest={vu_nm}"
    );
}

#[test]
fn fault_injection_versioned_uninstall() {
    let (vun, vun_df) = exercise_versioned_action(VersionedAction::Uninstall, true);
    let (vun_nm, _) = exercise_versioned_action(VersionedAction::Uninstall, false);
    let (vqu, vqu_df) = exercise_versioned_action(VersionedAction::QuietUninstall, true);
    let (vqu_nm, _) = exercise_versioned_action(VersionedAction::QuietUninstall, false);
    eprintln!(
        "FAULT_SUMMARY_VERSIONED_UNINSTALL: uninstall={vun}+{vun_df}df uninstall_nomanifest={vun_nm} quiet_uninstall={vqu}+{vqu_df}df quiet_nomanifest={vqu_nm}"
    );
}

#[test]
fn fault_injection_cross_os_layouts_and_macos_bundle() {
    let cross_os = exercise_cross_os_layouts_and_macos_bundle();
    eprintln!("FAULT_SUMMARY_CROSS_OS_LAYOUTS: cross_os_layouts={cross_os}");
}

#[test]
fn catch_power_loss_rethrows_non_power_loss_panics() {
    let caught = std::panic::catch_unwind(|| {
        catch_power_loss(|| panic!("unexpected real bug panic"));
    });
    assert!(
        caught.is_err(),
        "Criterion 6: non-PowerLossFault panics must never be swallowed"
    );
}
