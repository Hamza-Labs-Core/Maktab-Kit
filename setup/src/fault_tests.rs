// SPDX-License-Identifier: MPL-2.0
//! Exhaustive fault-injection suite for flat and versioned layouts across
//! `install`, `update`, `uninstall`, and `quiet_uninstall`.
//!
//! At EVERY filesystem operation `N = 1..=K` recorded by `maktab_kit::update::fs_ops`:
//! - Pass 1 (Power loss): trips `PowerLossFault` before op `N` (preserving the
//!   exact crashed disk state by suppressing temporary-stage Drop cleanup).
//! - Pass 2 (Error): returns an I/O error at op `N`.
//!
//! After EACH fault point, clones the exact post-fault workspace into two
//! independent sandboxes and runs:
//! 1. the SAME action again, AND
//! 2. a normal update (to v2/v3).
//!
//! Asserts after every step:
//! (a) every unknown or edited file still exists, in place or in a reported
//!     kept folder (never destroyed!);
//! (b) the app is fully the old version, fully the new version, or fully
//!     removed, or the next run gets it there;
//! (c) the registered uninstaller exists whenever the app counts as installed;
//! (d) nothing moved or was deleted if Cancel won before commit.

use crate::{install, versioned};
use flate2::{Compression, write::GzEncoder};
use maktab_kit::update::{
    closing::CancelGate,
    fs_ops::{FaultGuard, FaultMode, PowerLossFault},
    install_paths::AppPaths,
    owned_tree::{self, DEFAULT_MAX_MANIFEST_BYTES},
    uninstall::{self, AppUninstallConfig, Plan, Scope},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

const EDITED_README: &[u8] = b"user-edited-readme-must-survive";
const UNKNOWN_ARCHIVE: &[u8] = b"precious-user-archive-db";
const STALE_UNKNOWN: &[u8] = b"stale-crash-leftover-file";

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
    let exe_bytes = format!("demo-exe-{ver}");
    let uninst_bytes = format!("demo-uninst-{ver}");
    let readme_bytes = format!("original-readme-{ver}");
    make_tgz(&[
        ("Demo.exe", exe_bytes.as_bytes()),
        ("uninstall.exe", uninst_bytes.as_bytes()),
        ("README.md", readme_bytes.as_bytes()),
    ])
}

fn versioned_payload(paths: &AppPaths, ver: &str) -> Vec<u8> {
    let exe_rel = paths
        .executable(Path::new("app"))
        .to_string_lossy()
        .replace('\\', "/");
    let marker_rel = paths
        .marker(Path::new("app"))
        .to_string_lossy()
        .replace('\\', "/");
    let exe_bytes = format!("bareed-exe-{ver}");
    let uninst_bytes = format!("bareed-uninst-{ver}");
    let readme_bytes = format!("original-readme-{ver}");
    make_tgz(&[
        (&exe_rel, exe_bytes.as_bytes()),
        (&marker_rel, ver.as_bytes()),
        ("app/BareedUninstall.exe", uninst_bytes.as_bytes()),
        ("app/README.md", readme_bytes.as_bytes()),
    ])
}

/// Recursively copies a test directory tree (test-only helper to branch a
/// post-fault snapshot into two independent recovery sandboxes).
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

/// Finds every file under `root` whose exact contents equal `needle`.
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

/// Takes a deterministic snapshot of all relative file paths + contents under `root`.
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
                // Ignore permanent lock files (G3).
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

#[derive(Clone, Copy, Debug)]
enum Action {
    Install,
    Update,
    Uninstall,
    QuietUninstall,
}

fn seed_flat(root: &Path, action: Action) -> install::Layout {
    let layout = install::Layout {
        base: root.join("Programs"),
        app: "Demo".into(),
    };
    fs::create_dir_all(&layout.base).unwrap();

    // Crash leftover: stale `.Demo-new-crash1` containing an unknown file that
    // MUST survive every run!
    let stale_new = layout.base.join(".Demo-new-crash1");
    fs::create_dir_all(&stale_new).unwrap();
    fs::write(stale_new.join("stale.dat"), STALE_UNKNOWN).unwrap();

    // Crash leftover: clean verified `.Demo-old-clean1` backup (may be tidied).
    let clean_old = layout.base.join(".Demo-old-clean1");
    fs::create_dir_all(&clean_old).unwrap();
    fs::write(clean_old.join("Demo.exe"), b"demo-exe-0.9.0").unwrap();
    fs::write(clean_old.join("uninstall.exe"), b"demo-uninst-0.9.0").unwrap();
    owned_tree::write_manifest(&clean_old, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

    match action {
        Action::Install => {
            // Seed doubtful backup holding edited known file + unknown file (no manifest).
            let doubtful = layout.base.join(".Demo-old-doubtful");
            fs::create_dir_all(&doubtful).unwrap();
            fs::write(doubtful.join("README.md"), EDITED_README).unwrap();
            fs::write(doubtful.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
        }
        Action::Update | Action::Uninstall | Action::QuietUninstall => {
            // Pre-manifest flat install (like released v0.9.2) seeded with:
            // - edited known file (README.md)
            // - unknown file (archive.db)
            // - unreadable version (.maktab-version = "corrupt!!!")
            fs::create_dir_all(layout.dir()).unwrap();
            fs::write(layout.exe(), b"demo-exe-1.0.0").unwrap();
            fs::write(layout.uninstaller(), b"demo-uninst-1.0.0").unwrap();
            fs::write(layout.dir().join("README.md"), EDITED_README).unwrap();
            fs::write(layout.dir().join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
            fs::write(layout.dir().join(".maktab-version"), b"corrupt!!!").unwrap();
        }
    }
    layout
}

fn run_flat_action(
    layout: &install::Layout,
    action: Action,
    gate: &CancelGate,
) -> Result<Option<String>, install::Error> {
    let lock = layout.acquire_setup_lock()?;
    match action {
        Action::Install => install::install_with_notice_closing(
            layout,
            &lock,
            &flat_payload("2.0.0"),
            Some("2.0.0"),
            false,
            gate,
            &mut |_, _| {},
            || {},
        ),
        Action::Update => install::install_with_notice_closing(
            layout,
            &lock,
            &flat_payload("2.0.0"),
            Some("2.0.0"),
            false,
            gate,
            &mut |_, _| {},
            || {},
        ),
        Action::Uninstall => install::remove_with_notice_closing(
            layout,
            &lock,
            None,
            false,
            gate,
            &mut |_, _| {},
            || {},
        ),
        Action::QuietUninstall => {
            let parked_dest = layout
                .base
                .parent()
                .unwrap()
                .join(format!("parked-uninst-{}.exe", std::process::id()));
            let (notice, parked) = install::remove_with_parked_exe_closing(
                layout,
                &lock,
                false,
                parked_dest,
                gate,
                &mut |_, _| {},
                || {},
            )?;
            if let Some(p) = parked {
                let _ = fs::remove_file(p);
            }
            Ok(notice)
        }
    }
}

fn assert_flat_invariants(
    root: &Path,
    layout: &install::Layout,
    label: &str,
    expect_installed: Option<&str>,
) {
    // (a) Every unknown or edited file still exists somewhere under `root`!
    assert!(
        !find_file_with_content(root, "README.md", EDITED_README).is_empty(),
        "{label}: invariant (a) violated — edited README.md lost!"
    );
    assert!(
        !find_file_with_content(root, "archive.db", UNKNOWN_ARCHIVE).is_empty(),
        "{label}: invariant (a) violated — unknown archive.db lost!"
    );
    assert!(
        !find_file_with_content(root, "stale.dat", STALE_UNKNOWN).is_empty(),
        "{label}: invariant (a) violated — stale crash unknown file lost!"
    );

    // (b) & (c): App is fully installed with matching uninstaller, OR fully removed.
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
            "{label}: invariant (c) violated — registered uninstaller missing/mismatched for {ver}"
        );
    } else {
        assert!(
            !layout.dir().exists(),
            "{label}: invariant (b) violated — expected app fully removed, but {} still exists",
            layout.dir().display()
        );
    }
}

fn seed_versioned(root: &Path, action: Action) -> (AppPaths, PathBuf, PathBuf) {
    let paths = AppPaths::bareed();
    let base = root.join("Programs/Bareed");
    let current = base.join("current");
    let worker = root.join("worker");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&worker).unwrap();

    // Crash leftover: stale `.bareed-stage-Zz99Qq/app/` containing an unknown file
    // AND a manifest so N2 cleans owned files while preserving unknown `stale.dat`!
    let stale_app = base.join(".bareed-stage-Zz99Qq/app");
    let stale_exe = paths.executable(&stale_app);
    fs::create_dir_all(stale_exe.parent().unwrap()).unwrap();
    fs::write(&stale_exe, b"crashed-exe").unwrap();
    owned_tree::write_manifest(&stale_app, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
    fs::write(stale_app.join("stale.dat"), STALE_UNKNOWN).unwrap();

    match action {
        Action::Install => {
            // Seed a doubtful `.bareed-previous` holding edited README + unknown archive.db.
            let prev = paths.previous(&current);
            fs::create_dir_all(&prev).unwrap();
            fs::write(prev.join("README.md"), EDITED_README).unwrap();
            fs::write(prev.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
        }
        Action::Update | Action::Uninstall | Action::QuietUninstall => {
            let exe = paths.executable(&current);
            let marker = paths.marker(&current);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            fs::write(&exe, b"bareed-exe-0.6.57").unwrap();
            fs::write(current.join("BareedUninstall.exe"), b"bareed-uninst-0.6.57").unwrap();
            fs::write(current.join("README.md"), b"original-readme-0.6.57").unwrap();
            fs::write(&marker, b"0.6.57").unwrap();
            owned_tree::write_manifest(&current, DEFAULT_MAX_MANIFEST_BYTES).unwrap();

            // Seed: edited known file, unknown file, unreadable version!
            fs::write(current.join("README.md"), EDITED_README).unwrap();
            fs::write(current.join("archive.db"), UNKNOWN_ARCHIVE).unwrap();
            fs::write(&marker, b"unreadable-version!!!").unwrap();
        }
    }
    (paths, current, worker)
}

fn versioned_uninstall_plan(root: &Path, paths: &AppPaths, current: &Path, worker: &Path) -> Plan {
    let mut cfg = AppUninstallConfig::bareed("0.6.57");
    cfg.paths = paths.clone();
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

fn run_versioned_action(
    root: &Path,
    paths: &AppPaths,
    current: &Path,
    worker: &Path,
    action: Action,
    gate: &CancelGate,
) -> Result<(), String> {
    match action {
        Action::Install | Action::Update => {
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
        Action::Uninstall | Action::QuietUninstall => {
            let plan = versioned_uninstall_plan(root, paths, current, worker);
            uninstall::run_with_gate(&plan, gate, None, |_, _| {}).map(|_| ())
        }
    }
}

fn assert_versioned_invariants(
    root: &Path,
    paths: &AppPaths,
    current: &Path,
    label: &str,
    expect_installed: Option<&str>,
) {
    // (a) Every unknown or edited file still exists somewhere under `root`!
    assert!(
        !find_file_with_content(root, "README.md", EDITED_README).is_empty(),
        "{label}: invariant (a) violated — edited README.md lost!"
    );
    assert!(
        !find_file_with_content(root, "archive.db", UNKNOWN_ARCHIVE).is_empty(),
        "{label}: invariant (a) violated — unknown archive.db lost!"
    );
    assert!(
        !find_file_with_content(root, "stale.dat", STALE_UNKNOWN).is_empty(),
        "{label}: invariant (a) violated — stale crash unknown file lost!"
    );

    // (b) & (c)
    if let Some(ver) = expect_installed {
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
            "{label}: invariant (c) violated — registered uninstaller missing for {ver}"
        );
    } else {
        // After uninstall, app exe & uninstaller must be gone (unknown/edited
        // files may remain inside `current` or kept folders, which is expected!).
        assert!(
            !paths.executable(current).exists(),
            "{label}: invariant (b) violated — app exe still exists after uninstall"
        );
        assert!(
            !current.join("BareedUninstall.exe").exists(),
            "{label}: invariant (b) violated — uninstaller still exists after uninstall"
        );
    }
}

fn exercise_flat_action(action: Action) -> usize {
    // 0. Invariant (d): Cancel before commit moves or deletes NOTHING.
    {
        let tmp = tempfile::tempdir().unwrap();
        let layout = seed_flat(tmp.path(), action);
        let before = tree_snapshot(tmp.path());
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let err = run_flat_action(&layout, action, &gate).unwrap_err();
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

    // 1. Measure exact total filesystem ops `K` for this action.
    let total_ops = {
        let tmp = tempfile::tempdir().unwrap();
        let layout = seed_flat(tmp.path(), action);
        let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
        run_flat_action(&layout, action, &CancelGate::new()).unwrap();
        let k = guard.count();
        drop(guard);
        let want = match action {
            Action::Install | Action::Update => Some("2.0.0"),
            Action::Uninstall | Action::QuietUninstall => None,
        };
        assert_flat_invariants(tmp.path(), &layout, &format!("flat {action:?} clean"), want);
        k
    };
    assert!(total_ops > 0, "flat {action:?} must record fs_ops > 0");

    // 2. For EVERY op N = 1..=K, test BOTH PowerLossAt(N) and ErrorAt(N).
    for n in 1..=total_ops {
        for mode in [FaultMode::PowerLossAt(n), FaultMode::ErrorAt(n)] {
            let crashed = tempfile::tempdir().unwrap();
            let layout = seed_flat(crashed.path(), action);
            let guard = FaultGuard::install(Some(crashed.path().to_path_buf()), mode);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = run_flat_action(&layout, action, &CancelGate::new());
            }));
            assert!(
                guard.fired(),
                "flat {action:?} {mode:?}: expected fault to fire"
            );
            drop(guard);

            // Check invariant (a) immediately on crashed disk state too!
            assert!(
                !find_file_with_content(crashed.path(), "README.md", EDITED_README).is_empty(),
                "flat {action:?} {mode:?} crashed: README.md lost"
            );
            assert!(
                !find_file_with_content(crashed.path(), "archive.db", UNKNOWN_ARCHIVE).is_empty(),
                "flat {action:?} {mode:?} crashed: archive.db lost"
            );
            assert!(
                !find_file_with_content(crashed.path(), "stale.dat", STALE_UNKNOWN).is_empty(),
                "flat {action:?} {mode:?} crashed: stale.dat lost"
            );

            // Recovery branch A: run the SAME action again!
            let rerun_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), rerun_dir.path());
            let rerun_layout = install::Layout {
                base: rerun_dir.path().join("Programs"),
                app: "Demo".into(),
            };
            run_flat_action(&rerun_layout, action, &CancelGate::new()).unwrap_or_else(|e| {
                panic!("flat {action:?} {mode:?} rerun failed: {e}");
            });
            let want_rerun = match action {
                Action::Install | Action::Update => Some("2.0.0"),
                Action::Uninstall | Action::QuietUninstall => None,
            };
            assert_flat_invariants(
                rerun_dir.path(),
                &rerun_layout,
                &format!("flat {action:?} {mode:?} -> rerun"),
                want_rerun,
            );

            // Recovery branch B: run a normal update to 3.0.0!
            let upd_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), upd_dir.path());
            let upd_layout = install::Layout {
                base: upd_dir.path().join("Programs"),
                app: "Demo".into(),
            };
            let lock = upd_layout.acquire_setup_lock().unwrap();
            install::install_with_notice_closing(
                &upd_layout,
                &lock,
                &flat_payload("3.0.0"),
                Some("3.0.0"),
                false,
                &CancelGate::new(),
                &mut |_, _| {},
                || {},
            )
            .unwrap_or_else(|e| {
                panic!("flat {action:?} {mode:?} -> normal update failed: {e}");
            });
            drop(lock);
            assert_flat_invariants(
                upd_dir.path(),
                &upd_layout,
                &format!("flat {action:?} {mode:?} -> normal update"),
                Some("3.0.0"),
            );
        }
    }
    total_ops
}

fn exercise_versioned_action(action: Action) -> usize {
    // 0. Invariant (d): Cancel before commit moves or deletes NOTHING.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, current, worker) = seed_versioned(tmp.path(), action);
        let before = tree_snapshot(tmp.path());
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let _ =
            run_versioned_action(tmp.path(), &paths, &current, &worker, action, &gate).unwrap_err();
        assert_eq!(
            tree_snapshot(tmp.path()),
            before,
            "versioned {action:?}: invariant (d) violated — cancel moved or deleted files"
        );
    }

    // 1. Measure exact total ops `K`.
    let total_ops = {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, current, worker) = seed_versioned(tmp.path(), action);
        let guard = FaultGuard::install(Some(tmp.path().to_path_buf()), FaultMode::RecordOnly);
        run_versioned_action(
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
            Action::Install | Action::Update => Some("0.6.59"),
            Action::Uninstall | Action::QuietUninstall => None,
        };
        assert_versioned_invariants(
            tmp.path(),
            &paths,
            &current,
            &format!("versioned {action:?} clean"),
            want,
        );
        k
    };
    assert!(total_ops > 0, "versioned {action:?} must record fs_ops > 0");

    // 2. For EVERY op N = 1..=K, test BOTH PowerLossAt(N) and ErrorAt(N).
    for n in 1..=total_ops {
        for mode in [FaultMode::PowerLossAt(n), FaultMode::ErrorAt(n)] {
            let crashed = tempfile::tempdir().unwrap();
            let (paths, current, worker) = seed_versioned(crashed.path(), action);
            let guard = FaultGuard::install(Some(crashed.path().to_path_buf()), mode);
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = run_versioned_action(
                    crashed.path(),
                    &paths,
                    &current,
                    &worker,
                    action,
                    &CancelGate::new(),
                );
            }));
            if let Err(payload) = res
                && !payload.is::<PowerLossFault>()
            {
                std::panic::resume_unwind(payload);
            }
            assert!(
                guard.fired(),
                "versioned {action:?} {mode:?}: expected fault to fire"
            );
            drop(guard);

            // Check invariant (a) immediately on crashed state!
            assert!(
                !find_file_with_content(crashed.path(), "README.md", EDITED_README).is_empty(),
                "versioned {action:?} {mode:?} crashed: README.md lost"
            );
            assert!(
                !find_file_with_content(crashed.path(), "archive.db", UNKNOWN_ARCHIVE).is_empty(),
                "versioned {action:?} {mode:?} crashed: archive.db lost"
            );
            assert!(
                !find_file_with_content(crashed.path(), "stale.dat", STALE_UNKNOWN).is_empty(),
                "versioned {action:?} {mode:?} crashed: stale.dat lost"
            );

            // Recovery branch A: run the SAME action again!
            let rerun_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), rerun_dir.path());
            let rerun_current = rerun_dir.path().join("Programs/Bareed/current");
            let rerun_worker = rerun_dir.path().join("worker");
            run_versioned_action(
                rerun_dir.path(),
                &paths,
                &rerun_current,
                &rerun_worker,
                action,
                &CancelGate::new(),
            )
            .unwrap_or_else(|e| {
                panic!("versioned {action:?} {mode:?} rerun failed: {e}");
            });
            let want_rerun = match action {
                Action::Install | Action::Update => Some("0.6.59"),
                Action::Uninstall | Action::QuietUninstall => None,
            };
            assert_versioned_invariants(
                rerun_dir.path(),
                &paths,
                &rerun_current,
                &format!("versioned {action:?} {mode:?} -> rerun"),
                want_rerun,
            );

            // Recovery branch B: run a normal update to 0.6.60!
            let upd_dir = tempfile::tempdir().unwrap();
            copy_tree(crashed.path(), upd_dir.path());
            let upd_current = upd_dir.path().join("Programs/Bareed/current");
            let tgz = versioned_payload(&paths, "0.6.60");
            versioned::run_bounded_typed(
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
            )
            .unwrap_or_else(|e| {
                panic!("versioned {action:?} {mode:?} -> normal update failed: {e}");
            });
            assert_versioned_invariants(
                upd_dir.path(),
                &paths,
                &upd_current,
                &format!("versioned {action:?} {mode:?} -> normal update"),
                Some("0.6.60"),
            );
        }
    }
    total_ops
}

#[test]
fn fault_injection_exhaustive_flat_and_versioned_all_actions() {
    let f_inst = exercise_flat_action(Action::Install);
    let f_upd = exercise_flat_action(Action::Update);
    let f_un = exercise_flat_action(Action::Uninstall);
    let f_qun = exercise_flat_action(Action::QuietUninstall);

    let v_inst = exercise_versioned_action(Action::Install);
    let v_upd = exercise_versioned_action(Action::Update);
    let v_un = exercise_versioned_action(Action::Uninstall);
    let v_qun = exercise_versioned_action(Action::QuietUninstall);

    eprintln!(
        "FAULT_INJECTION_SUMMARY: flat(install={f_inst}, update={f_upd}, uninstall={f_un}, quiet_uninstall={f_qun}) versioned(install={v_inst}, update={v_upd}, uninstall={v_un}, quiet_uninstall={v_qun})"
    );
}
