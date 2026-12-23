// SPDX-License-Identifier: MPL-2.0
//! Setup is for Windows. On other systems this stands in for `windows.rs`
//! so the crate builds and its tests run everywhere; macOS and Linux
//! releases ship archives instead.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(target_os = "linux")]
use maktab_kit::update::{
    fs_ops,
    install_paths::{AppPaths, plain},
    owned_tree,
    uninstall::BAREED_RELEASED_PROGRAM_HASHES,
};

pub fn programs() -> Result<PathBuf, String> {
    Err("This setup program is for Windows.".into())
}

fn working_dir_from(candidates: &[PathBuf], managed_dirs: &[&Path]) -> Option<PathBuf> {
    for candidate in candidates {
        if !candidate.is_absolute() || !candidate.is_dir() {
            continue;
        }
        if managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(candidate, managed))
        {
            continue;
        }
        return Some(candidate.clone());
    }
    None
}

fn working_dir_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(4);
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(home.join("Documents"));
        candidates.push(home);
    }
    candidates.push(std::env::temp_dir());
    candidates.push(PathBuf::from("/"));
    candidates
}

fn safe_launch_working_dir_from(
    candidates: &[PathBuf],
    managed_dirs: &[&Path],
    inherited_cwd: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = working_dir_from(candidates, managed_dirs) {
        return Ok(Some(dir));
    }
    if let Some(cwd) = inherited_cwd
        && cwd.is_absolute()
        && cwd.is_dir()
        && !managed_dirs
            .iter()
            .any(|managed| crate::install::path_is_inside_dir(cwd, managed))
    {
        return Ok(None);
    }
    Err("no safe working directory outside the managed installation folder is available".into())
}

pub fn safe_launch_working_dir(install_dir: &Path) -> Result<Option<PathBuf>, String> {
    let candidates = working_dir_candidates();
    let inherited = std::env::current_dir().ok();
    safe_launch_working_dir_from(&candidates, &[install_dir], inherited.as_deref())
}

/// The launcher entry for an install at `dir`, and every entry an official
/// setup may have left there. Each is compared whole, never parsed, so an entry
/// with any other content is the user's.
#[cfg(target_os = "linux")]
struct LauncherEntries {
    current: String,
    /// Written by an earlier release: replaced.
    outdated: Vec<String>,
    /// Written by Maktab Setup, which also lists file types: left in place.
    equivalent: Vec<String>,
}

#[cfg(target_os = "linux")]
fn launcher_entries(
    paths: &AppPaths,
    dir: &Path,
    logical: &Path,
) -> Result<LauncherEntries, String> {
    let app = &paths.app_name;
    let bareed = paths.stem == "bareed";
    let categories = if bareed { "Network;Email;" } else { "Office;" };
    let render = |dir: &Path, exec: &str| -> Result<String, String> {
        let path = dir.to_str().ok_or("Invalid installation path")?;
        if path.contains(['\n', '\r', '"', '\x60', '$', '\\', '%']) {
            return Err("Unsupported desktop entry path".into());
        }
        Ok(format!(
            "[Desktop Entry]\nName={app}\nType=Application\nExec={exec}\nIcon={path}/logo.png\nCategories={categories}\nTerminal=false\n"
        ))
    };
    // Bareed 0.6.35 and later, and this Kit.
    let recovering = |dir: &Path| {
        render(
            dir,
            &format!("\"{}\" --launch", paths.recover_launcher(dir).display()),
        )
    };
    // Older setups wrote the home folder as configured, others its real path.
    let current = recovering(logical)?;
    let mut outdated = vec![recovering(dir)?];
    let mut equivalent = Vec::new();
    if bareed {
        for dir in [dir, logical] {
            let exe = paths.executable(dir);
            // Bareed 0.6.0 to 0.6.34 started the program directly.
            outdated.push(render(dir, &format!("\"{}\"", exe.display()))?);
            equivalent.push(format!(
                "[Desktop Entry]\nType=Application\nName=Bareed\nName[ar]=بريد\nExec=\"{}\"\nIcon=dev.hamzalabs.bareed\nTerminal=false\nCategories=Office;\nMimeType=message/rfc822;\n",
                exe.display()
            ));
        }
    }
    Ok(LauncherEntries {
        current,
        outdated,
        equivalent,
    })
}

/// Whether the launcher with this digest is a second name for the program of
/// an earlier release. A backup that is still there proves it, by its manifest
/// or by holding the same bytes, so new releases need no entry in the list.
/// A program the user changed is not lost: setup keeps that one and says so.
#[cfg(target_os = "linux")]
fn is_earlier_program(paths: &AppPaths, dir: &Path, digest: [u8; 32]) -> bool {
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let exe = paths.executable(Path::new(""));
    (paths.stem == "bareed" && BAREED_RELEASED_PROGRAM_HASHES.contains(&("bareed", &hex)))
        || paths.pending_backups(dir).iter().any(|old| {
            exe.to_str()
                .and_then(|exe| owned_tree::manifest_expected_digest(old, exe))
                == Some(digest)
                || paths.is_managed_folder(old).is_ok()
                    && owned_tree::sha256_regular_file(&paths.executable(old)).ok() == Some(digest)
        })
}

#[cfg(target_os = "linux")]
fn launcher_digest(recover: &Path) -> Option<[u8; 32]> {
    plain(recover, false)
        .then(|| owned_tree::sha256_regular_file(recover).ok())
        .flatten()
}

/// Whether the launcher is the installed program.
#[cfg(target_os = "linux")]
pub(crate) fn launcher_is_current(paths: &AppPaths, dir: &Path) -> bool {
    launcher_digest(&paths.recover_launcher(dir)).is_some_and(|digest| {
        owned_tree::sha256_regular_file(&paths.executable(dir)).ok() == Some(digest)
    })
}

/// Replaces an existing launcher that is provably an earlier release's
/// program, and leaves any other for registration to report. Setup calls this
/// before it retires the backups, which are the proof. A launcher that could
/// not be removed is set aside and its new path added to `kept`.
#[cfg(target_os = "linux")]
pub(crate) fn refresh_recover_launcher(
    paths: &AppPaths,
    dir: &Path,
    kept: &mut Vec<PathBuf>,
) -> Result<(), String> {
    match launcher_digest(&paths.recover_launcher(dir)) {
        Some(digest)
            if !launcher_is_current(paths, dir) && is_earlier_program(paths, dir, digest) =>
        {
            swap_launcher(paths, dir, Some(digest), kept)
        }
        _ => Ok(()),
    }
}

/// Puts the stable launcher in place and retires the previous one if it is an
/// earlier release's program. Returns the path of a kept file.
#[cfg(target_os = "linux")]
pub(crate) fn publish_recover_launcher(
    paths: &AppPaths,
    dir: &Path,
) -> Result<Option<PathBuf>, String> {
    if launcher_is_current(paths, dir) {
        return Ok(None);
    }
    let owned = launcher_digest(&paths.recover_launcher(dir))
        .filter(|digest| is_earlier_program(paths, dir, *digest));
    let mut kept = Vec::new();
    let result = swap_launcher(paths, dir, owned, &mut kept);
    let kept = kept.pop();
    match (result, kept) {
        (Ok(()), kept) => Ok(kept),
        (Err(e), Some(aside)) => Err(format!("Kept: {}. {e}", aside.display())),
        (Err(e), None) => Err(e),
    }
}

/// Replaces the launcher. The old one is removed only if it still has the
/// `owned` digest; otherwise it is set aside and added to `kept`.
#[cfg(target_os = "linux")]
fn swap_launcher(
    paths: &AppPaths,
    dir: &Path,
    owned: Option<[u8; 32]>,
    kept: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let base = dir.parent().ok_or("Missing install parent directory")?;
    let exe = paths.executable(dir);
    let recover = paths.recover_launcher(dir);
    // Have the new one ready first: the menu entry starts the old one until
    // then, even if the disk is full.
    let scratch = tempfile::tempdir_in(base).map_err(|e| e.to_string())?;
    let launcher = scratch.path().join("launcher");
    if std::fs::hard_link(&exe, &launcher).is_err() {
        std::fs::copy(&exe, &launcher).map_err(|e| e.to_string())?;
    }
    if std::fs::symlink_metadata(&recover).is_ok()
        && owned.is_none_or(|digest| fs_ops::remove_verified(&recover, digest).is_err())
    {
        let aside = owned_tree::collision_free_path(&recover);
        fs_ops::rename(&recover, &aside).map_err(|e| e.to_string())?;
        kept.push(aside);
    }
    fs_ops::rename(&launcher, &recover).map_err(|e| e.to_string())
}

/// Writes the menu entry. An entry an official setup wrote is replaced; any
/// other is the user's own, so it stays and the error names it.
#[cfg(target_os = "linux")]
fn publish_launcher_entry(entries: &LauncherEntries, desktop: &Path) -> Result<(), String> {
    use std::io::Write;
    let kept = || format!("Kept existing desktop entry {}", desktop.display());
    let folder = desktop.parent().ok_or("Missing applications folder")?;
    let is =
        |digest: [u8; 32], entry: &String| owned_tree::sha256_bytes(entry.as_bytes()) == digest;
    let old = if std::fs::symlink_metadata(desktop).is_ok() {
        if !plain(desktop, false) {
            return Err(kept());
        }
        let digest = owned_tree::sha256_regular_file(desktop).map_err(|e| e.to_string())?;
        if is(digest, &entries.current) || entries.equivalent.iter().any(|e| is(digest, e)) {
            return Ok(());
        }
        if !entries.outdated.iter().any(|e| is(digest, e)) {
            return Err(kept());
        }
        Some(digest)
    } else {
        None
    };
    fs_ops::pin_parents(desktop).map_err(|_| {
        format!(
            "Unable to add the menu entry: {} is a link",
            folder.display()
        )
    })?;
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
    file.write_all(entries.current.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(digest) = old {
        // Fails if the entry changed since it was read.
        fs_ops::remove_verified(desktop, digest).map_err(|_| kept())?;
    }
    file.persist_noclobber(desktop).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn register_linux_desktop(
    paths: &AppPaths,
    dir: &Path,
    desktop_id: &str,
) -> Result<(), String> {
    let folder = AppPaths::base("XDG_DATA_HOME")
        .or_else(|_| AppPaths::base("HOME").map(|h| h.join(".local/share")))
        .map_err(|e| e.to_string())?;
    let folder = fs_ops::resolve_user_path(&folder).join("applications");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    // Keep the entry valid when a linked home folder moves.
    let logical = paths
        .logical_destination()
        .ok()
        .filter(|logical| fs_ops::resolve_user_path(logical) == dir)
        .unwrap_or_else(|| dir.to_path_buf());
    let entries = launcher_entries(paths, dir, &logical)?;
    let kept = publish_recover_launcher(paths, dir)?;
    let entry = publish_launcher_entry(&entries, &folder.join(format!("{desktop_id}.desktop")));
    let mut notes: Vec<String> = kept
        .map(|path| format!("Kept: {}.", path.display()))
        .into_iter()
        .collect();
    notes.extend(entry.err());
    if notes.is_empty() {
        Ok(())
    } else {
        Err(notes.join("\n"))
    }
}

pub fn wait_for(_pid: u32, _seconds: u32) {}

pub fn worker_copy(app: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{app}-uninstall-{}", std::process::id()))
}

pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    command.spawn().map(|_| ())
}

pub fn delete_self_later(exe: &Path) {
    if !maktab_kit::update::install_paths::plain(exe, false) {
        return;
    }
    let Some(parent) = exe.parent() else {
        return;
    };
    if let (Ok(parent), Ok(temp)) = (parent.canonicalize(), std::env::temp_dir().canonicalize())
        && parent == temp
    {
        use maktab_kit::update::{fs_ops, owned_tree};
        if std::env::current_exe().is_ok_and(|me| me == exe)
            && let Ok(digest) = owned_tree::sha256_regular_file(exe)
        {
            let _ = fs_ops::remove_verified(exe, digest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_dir_from_rejects_all_candidates_inside_managed_dir() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let docs = managed.join("Demo").join("Documents");
        let profile = managed.join("Demo").join("Profile");
        let redirected_temp = managed.join("Temp");
        let safe_outside = temp.path().join("OutsideDocs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(&redirected_temp).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();

        let all_bad = vec![docs, profile, redirected_temp, managed.clone()];
        assert_eq!(working_dir_from(&all_bad, &[managed.as_path()]), None);

        let mut with_safe = all_bad;
        with_safe.push(safe_outside.clone());
        assert_eq!(
            working_dir_from(&with_safe, &[managed.as_path()]),
            Some(safe_outside)
        );
    }

    #[test]
    fn safe_launch_working_dir_checks_inherited_cwd_when_candidates_unsafe() {
        let temp = tempfile::tempdir().unwrap();
        let managed = temp.path().join("Programs");
        let app_dir = managed.join("Demo");
        let safe_outside = temp.path().join("OutsideCwd");
        let explicit_safe = temp.path().join("ExplicitDocs");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&safe_outside).unwrap();
        std::fs::create_dir_all(&explicit_safe).unwrap();

        let bad_candidates = vec![app_dir.clone(), managed.clone()];

        // All explicit candidates unsafe AND inherited CWD inside managed dir -> Err.
        assert!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(app_dir.as_path())
            )
            .is_err()
        );
        // Inherited CWD unavailable (None) -> Err.
        assert!(safe_launch_working_dir_from(&bad_candidates, &[managed.as_path()], None).is_err());

        // Explicit candidates unsafe BUT inherited CWD safely outside -> Ok(None) (inherit).
        assert_eq!(
            safe_launch_working_dir_from(
                &bad_candidates,
                &[managed.as_path()],
                Some(safe_outside.as_path())
            ),
            Ok(None)
        );

        // Explicit safe candidate present -> Ok(Some(explicit_safe)).
        let mut with_safe = bad_candidates;
        with_safe.push(explicit_safe.clone());
        assert_eq!(
            safe_launch_working_dir_from(&with_safe, &[managed.as_path()], Some(app_dir.as_path())),
            Ok(Some(explicit_safe))
        );

        let live = safe_launch_working_dir(&app_dir).expect("live system has a safe launch cwd");
        if let Some(dir) = live {
            assert!(!crate::install::path_is_inside_dir(&dir, &app_dir));
        }
    }

    #[cfg(target_os = "linux")]
    fn linux_install(version: &str) -> (tempfile::TempDir, AppPaths, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let paths = AppPaths::bareed();
        let dir = temp.path().join("Bareed/current");
        let applications = temp.path().join("applications");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::write(paths.executable(&dir), version).unwrap();
        (
            temp,
            paths,
            dir,
            applications.join("dev.hamzalabs.bareed.desktop"),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn released_launcher_entries_are_replaced_silently_and_custom_ones_reported() {
        let (temp, paths, dir, desktop) = linux_install("new");
        let base = dir.parent().unwrap().display().to_string();
        let shown = dir.display();
        let logical = temp.path().join("linked/Bareed/current");
        let entries = launcher_entries(&paths, &dir, &dir).unwrap();
        // Spelled out as the released setups wrote them, not rendered here.
        let first = format!(
            "[Desktop Entry]\nName=Bareed\nType=Application\nExec=\"{shown}/Bareed\"\nIcon={shown}/logo.png\nCategories=Network;Email;\nTerminal=false\n"
        );
        let later = format!(
            "[Desktop Entry]\nName=Bareed\nType=Application\nExec=\"{base}/.bareed-recover\" --launch\nIcon={shown}/logo.png\nCategories=Network;Email;\nTerminal=false\n"
        );
        assert_eq!(entries.current, later);
        for old in [None, Some(&first), Some(&later)] {
            let _ = std::fs::remove_file(&desktop);
            if let Some(old) = old {
                std::fs::write(&desktop, old).unwrap();
            }
            publish_launcher_entry(&entries, &desktop).unwrap();
            assert_eq!(std::fs::read_to_string(&desktop).unwrap(), later);
        }
        // A home folder that is a link: both spellings are ours.
        let linked = launcher_entries(&paths, &dir, &logical).unwrap();
        publish_launcher_entry(&linked, &desktop).unwrap();
        let text = std::fs::read_to_string(&desktop).unwrap();
        assert!(text.contains("linked/Bareed/.bareed-recover"), "{text}");
        // Maktab Setup's entry also lists file types. It stays as it is.
        let suite = &entries.equivalent[0];
        std::fs::write(&desktop, suite).unwrap();
        publish_launcher_entry(&entries, &desktop).unwrap();
        assert_eq!(&std::fs::read_to_string(&desktop).unwrap(), suite);
        // One changed character makes any of them the user's.
        for custom in [
            first.replace("Name=Bareed", "Name=Mail"),
            format!("{later}NoDisplay=true\n"),
            String::new(),
        ] {
            std::fs::write(&desktop, &custom).unwrap();
            let note = publish_launcher_entry(&entries, &desktop).unwrap_err();
            assert!(note.starts_with("Kept existing desktop entry "), "{note}");
            assert_eq!(std::fs::read_to_string(&desktop).unwrap(), custom);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linked_launcher_entries_and_folders_are_never_followed() {
        use std::os::unix::fs::symlink;
        let (temp, paths, dir, desktop) = linux_install("new");
        let entries = launcher_entries(&paths, &dir, &dir).unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, &entries.outdated[1]).unwrap();
        symlink(&outside, &desktop).unwrap();
        assert!(publish_launcher_entry(&entries, &desktop).is_err());
        assert!(desktop.is_symlink());
        let folder = temp.path().join("linked-folder");
        symlink(desktop.parent().unwrap(), &folder).unwrap();
        std::fs::remove_file(&desktop).unwrap();
        std::fs::write(&desktop, &entries.outdated[1]).unwrap();
        assert!(
            publish_launcher_entry(&entries, &folder.join(desktop.file_name().unwrap())).is_err()
        );
        for file in [&outside, &desktop] {
            assert_eq!(std::fs::read_to_string(file).unwrap(), entries.outdated[1]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stable_launcher_is_retired_only_with_proof() {
        let (_temp, paths, dir, _) = linux_install("one");
        let recover = paths.recover_launcher(&dir);
        let aside = owned_tree::collision_free_path(&recover);
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        // The next release: the retained backup's manifest proves the old one.
        owned_tree::write_manifest(&dir, 1 << 20).unwrap();
        std::fs::rename(&dir, paths.previous(&dir)).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(paths.executable(&dir), "two").unwrap();
        assert_eq!(publish_recover_launcher(&paths, &dir).unwrap(), None);
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
        assert!(!aside.exists());
        // No proof: kept beside the new one and reported.
        std::fs::remove_file(&recover).unwrap();
        std::fs::write(&recover, "mine").unwrap();
        assert_eq!(
            publish_recover_launcher(&paths, &dir).unwrap().as_ref(),
            Some(&aside)
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"mine");
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
    }

    /// An install of "two" whose backup holds "one" with its file record.
    #[cfg(target_os = "linux")]
    fn updated_install() -> (tempfile::TempDir, AppPaths, PathBuf, PathBuf) {
        let (temp, paths, dir, _) = linux_install("one");
        owned_tree::write_manifest(&dir, 1 << 20).unwrap();
        std::fs::rename(&dir, paths.previous(&dir)).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(paths.executable(&dir), "two").unwrap();
        let recover = paths.recover_launcher(&dir);
        (temp, paths, dir, recover)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_with_a_damaged_or_wrong_record_needs_another_proof() {
        for damaged in [true, false] {
            for (launcher, ours) in [("one", true), ("other", false)] {
                let (_temp, paths, dir, recover) = updated_install();
                let old = paths.previous(&dir);
                if damaged {
                    // The backup's program itself still proves "one".
                    std::fs::write(old.join(owned_tree::INSTALL_MANIFEST), "damaged").unwrap();
                } else {
                    // The record still proves "one", not the changed program.
                    std::fs::write(paths.executable(&old), "my build").unwrap();
                }
                std::fs::write(&recover, launcher).unwrap();
                let aside = owned_tree::collision_free_path(&recover);
                refresh_recover_launcher(&paths, &dir, &mut Vec::new()).unwrap();
                let early = std::fs::read_to_string(&recover).unwrap();
                assert_eq!(early, if ours { "two" } else { launcher });
                let kept = publish_recover_launcher(&paths, &dir).unwrap();
                assert_eq!(kept, (!ours).then(|| aside.clone()), "{damaged} {launcher}");
                assert_eq!(std::fs::read(&recover).unwrap(), b"two");
                if !ours {
                    assert_eq!(std::fs::read_to_string(&aside).unwrap(), launcher);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linked_launcher_is_set_aside_and_its_target_untouched() {
        let (temp, paths, dir, recover) = updated_install();
        let target = temp.path().join("target");
        std::fs::write(&target, "one").unwrap();
        std::os::unix::fs::symlink(&target, &recover).unwrap();
        let aside = owned_tree::collision_free_path(&recover);
        refresh_recover_launcher(&paths, &dir, &mut Vec::new()).unwrap();
        assert!(recover.is_symlink());
        assert_eq!(
            publish_recover_launcher(&paths, &dir).unwrap().as_ref(),
            Some(&aside)
        );
        assert_eq!(std::fs::read_link(&aside).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
        assert!(plain(&recover, false));
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_launcher_that_changes_after_the_check_is_kept_and_reported() {
        let (_temp, paths, dir, recover) = updated_install();
        std::fs::write(&recover, "one").unwrap();
        let checked = launcher_digest(&recover);
        assert!(checked.is_some_and(|digest| is_earlier_program(&paths, &dir, digest)));
        std::fs::write(&recover, "mine").unwrap();
        let aside = owned_tree::collision_free_path(&recover);
        let mut kept = Vec::new();
        swap_launcher(&paths, &dir, checked, &mut kept).unwrap();
        assert_eq!(kept, std::slice::from_ref(&aside));
        assert_eq!(std::fs::read(&aside).unwrap(), b"mine");
        assert_eq!(std::fs::read(&recover).unwrap(), b"two");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_old_launcher_stays_until_the_new_one_is_ready() {
        let (_temp, paths, dir, recover) = updated_install();
        std::fs::write(&recover, "one").unwrap();
        std::fs::remove_file(paths.executable(&dir)).unwrap();
        let mut kept = Vec::new();
        assert!(swap_launcher(&paths, &dir, launcher_digest(&recover), &mut kept).is_err());
        assert!(kept.is_empty());
        assert_eq!(std::fs::read(&recover).unwrap(), b"one");
    }

    /// Runs the menu entry's own command. The stand-in program hands
    /// `--launch` to the Kit as Bareed does. Runs in CI only.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_menu_entry_starts_the_new_version_after_an_update() {
        use std::os::unix::fs::PermissionsExt;
        const STEP: &str = "MAKTAB_TEST_LAUNCHER_STEP";
        const RUNNER: &str = "MAKTAB_TEST_LAUNCHER_RUNNER";
        const NAME: &str = "platform::tests::the_menu_entry_starts_the_new_version_after_an_update";
        const ID: &str = "dev.hamzalabs.bareed";
        let paths = AppPaths::bareed();
        if let Some(step) = std::env::var_os(STEP) {
            let dir = paths.destination().unwrap();
            if step == "register" {
                register_linux_desktop(&paths, &dir, ID).unwrap();
            } else {
                paths.launch_managed(&dir).unwrap();
            }
            return;
        }
        if std::env::var_os("CI").is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let data = home.join(".local/share");
        let runner = std::env::current_exe().unwrap();
        let run = |mut command: Command, step: &str| {
            let status = command
                .env("HOME", &home)
                .env("XDG_DATA_HOME", &data)
                .env(RUNNER, &runner)
                .env(STEP, step)
                .status()
                .unwrap();
            assert!(status.success(), "{step}: {status}");
        };
        let register = || {
            let mut command = maktab_kit::update::command_without_console(&runner);
            command.args(["--exact", NAME]);
            run(command, "register");
        };
        let dir = home.join(".local/opt/Bareed/current");
        let install = |version: &str| {
            let exe = paths.executable(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                &exe,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --launch ]; then exec \"${RUNNER}\" --exact {NAME}; fi\necho {version} > \"$HOME/part\" && mv \"$HOME/part\" \"$HOME/opened\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(paths.marker(&dir), version).unwrap();
            owned_tree::write_manifest(&dir, 1 << 20).unwrap();
        };
        install("1.0.0");
        register();
        std::fs::rename(&dir, paths.previous(&dir)).unwrap();
        install("1.1.0");
        register();
        assert_eq!(
            std::fs::read(paths.recover_launcher(&dir)).unwrap(),
            std::fs::read(paths.executable(&dir)).unwrap()
        );
        let entry =
            std::fs::read_to_string(data.join(format!("applications/{ID}.desktop"))).unwrap();
        let exec = entry
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        assert!(exec.contains(".bareed-recover") && exec.ends_with(" --launch"));
        let mut command = maktab_kit::update::command_without_console("sh");
        command.args(["-c", exec]);
        run(command, "launch");
        let opened = home.join("opened");
        let start = std::time::Instant::now();
        while !opened.exists() && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(std::fs::read_to_string(&opened).unwrap().trim(), "1.1.0");
    }
}
