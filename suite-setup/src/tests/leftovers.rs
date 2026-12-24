// SPDX-License-Identifier: MPL-2.0
//! What a closed window or a crash leaves in the temp folder is removed at the
//! next start when it is provably ours, on every system, and only then.
//!
//! Items are marked `cfg(test)` so the Kit's file-change guard sees test code.

use super::*;
use crate::stage::{NOTE_FILE, Note, download_paths, open_plain};
use maktab_kit::update::{owned_tree::sha256_bytes, verify::encode_hex};

const WHOLE: &[u8] = b"the whole download";
const HALF: &[u8] = b"the whole";

struct Left {
    temp: tempfile::TempDir,
    stage: PathBuf,
    file: PathBuf,
    record: PathBuf,
}

/// A folder as a killed Maktab Setup leaves it, with `bytes` downloaded.
fn left_behind(target: &str, bytes: &[u8]) -> Left {
    let temp = tempfile::tempdir().unwrap();
    let stage = temp.path().join("maktab-suite-stage-0123456789abcdef");
    let app_stage = stage.join("nosos");
    fs::create_dir_all(&app_stage).unwrap();
    fs::write(stage.join(platform::STAGE_LOCK_FILE), b"").unwrap();
    fs::write(
        stage.join(platform::STAGE_MARKER_FILE),
        platform::STAGE_MARKER_CONTENT,
    )
    .unwrap();
    let (file, record) = download_paths(&app_stage, "Nosos", target);
    let sha256 = encode_hex(&sha256_bytes(WHOLE));
    let mut note = Note::start(
        &stage,
        "Nosos",
        target,
        "1.0.0",
        &sha256,
        WHOLE.len() as u64,
    );
    fs::write(&file, bytes).unwrap();
    note.add_file(&open_plain(&file).unwrap());
    fs::write(
        &record,
        format!(r#"{{"version":"1.0.0","sha256":"{sha256}","tag":null,"used":1}}"#),
    )
    .unwrap();
    Left {
        temp,
        stage,
        file,
        record,
    }
}

#[cfg(test)]
impl Left {
    fn next_start(&self) -> usize {
        platform::cleanup_stale_staging_dirs(self.temp.path(), &AtomicBool::new(false))
    }
    /// Puts another file where the download was.
    fn replace(&self, bytes: &[u8]) {
        let other = self.temp.path().join("other");
        fs::write(&other, bytes).unwrap();
        fs::remove_file(&self.file).unwrap();
        fs::rename(&other, &self.file).unwrap();
    }
}

#[cfg(test)]
#[test]
fn finished_and_unfinished_downloads_are_removed_on_every_system() {
    for target in ["windows-x64", "linux-x64", "macos-arm64"] {
        for bytes in [WHOLE, HALF, b""] {
            let left = left_behind(target, bytes);
            assert_eq!(left.next_start(), 1, "{target} {}", bytes.len());
            assert!(!left.stage.exists());
        }
    }
}

#[cfg(test)]
#[test]
fn a_file_that_took_the_place_of_the_download_stays() {
    // Even the same bytes: only the digest of the whole download is proof.
    for bytes in [HALF, b"somebody's notes"] {
        let left = left_behind("linux-x64", HALF);
        left.replace(bytes);
        assert_eq!(left.next_start(), 0);
        assert_eq!(fs::read(&left.file).unwrap(), bytes);
        assert!(left.record.exists());
    }
}

#[cfg(test)]
#[test]
fn without_a_complete_note_an_unfinished_download_stays() {
    let left = left_behind("windows-x64", HALF);
    let note = left.stage.join(NOTE_FILE);
    let text = fs::read_to_string(&note).unwrap();
    // The identity line was cut short by the crash.
    fs::write(&note, &text[..text.len() - 5]).unwrap();
    assert_eq!(left.next_start(), 0);
    assert!(left.file.exists());

    let left = left_behind("windows-x64", HALF);
    fs::remove_file(left.stage.join(NOTE_FILE)).unwrap();
    assert_eq!(left.next_start(), 0);
    assert!(left.file.exists());
}

#[cfg(test)]
#[test]
fn an_unknown_file_and_a_foreign_record_stay() {
    let left = left_behind("linux-x64", WHOLE);
    let mine = left.stage.join("nosos/user-notes.txt");
    fs::write(&mine, b"keep").unwrap();
    fs::write(&left.record, br#"{"version":"2.0.0","sha256":"ab"}"#).unwrap();
    assert_eq!(left.next_start(), 0);
    assert!(!left.file.exists());
    assert!(mine.exists() && left.record.exists());
}

#[cfg(test)]
#[test]
fn a_folder_another_copy_uses_is_not_touched() {
    let left = left_behind("windows-x64", WHOLE);
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(left.stage.join(platform::STAGE_LOCK_FILE))
        .unwrap();
    lock.try_lock().unwrap();
    assert_eq!(left.next_start(), 0);
    assert!(left.file.exists() && left.record.exists());
    drop(lock);
    assert_eq!(left.next_start(), 1);
}

#[cfg(test)]
#[test]
fn links_are_never_followed() {
    // The app folder itself is swapped for a link to somebody's folder that
    // holds a file with the right name and the right bytes.
    let left = left_behind("windows-x64", WHOLE);
    let outside = left.temp.path().join("outside");
    fs::rename(left.stage.join("nosos"), &outside).unwrap();
    let link = left.stage.join("nosos");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(made.status.success());
    }
    assert_eq!(left.next_start(), 0);
    assert_eq!(
        fs::read(outside.join(left.file.file_name().unwrap())).unwrap(),
        WHOLE
    );

    #[cfg(unix)]
    {
        let left = left_behind("linux-x64", WHOLE);
        let outside = left.temp.path().join("outside");
        fs::rename(&left.file, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &left.file).unwrap();
        assert_eq!(left.next_start(), 0);
        assert_eq!(fs::read(&outside).unwrap(), WHOLE);
    }
}

#[cfg(test)]
#[test]
fn cleaning_runs_beside_the_app_and_stops_between_folders() {
    let left = left_behind("windows-x64", WHOLE);
    let stopped = AtomicBool::new(true);
    assert_eq!(
        platform::cleanup_stale_staging_dirs(left.temp.path(), &stopped),
        0
    );
    assert!(left.file.exists());

    let cleanup = platform::BackgroundCleanup::start(vec![left.temp.path().to_owned()]);
    let start = std::time::Instant::now();
    while left.stage.exists() {
        assert!(start.elapsed().as_secs() < 10);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    drop(cleanup);
}

/// Prints what six leftovers of real size cost a start.
/// `cargo test -p maktab-suite-setup -- --ignored --nocapture leftovers_cost`
#[cfg(test)]
#[test]
#[ignore = "a measurement; run on its own"]
fn leftovers_cost_a_start_nothing() {
    use std::time::{Duration, Instant};
    let sizes = [57, 35, 39, 38, 37, 38].map(|mb| mb * 1024 * 1024);
    for half in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let make = || {
            for (i, size) in sizes.into_iter().enumerate() {
                let stage = temp.path().join(format!("maktab-suite-stage-{i:016x}"));
                fs::create_dir_all(stage.join("nosos")).unwrap();
                fs::write(stage.join(platform::STAGE_LOCK_FILE), b"").unwrap();
                fs::write(
                    stage.join(platform::STAGE_MARKER_FILE),
                    platform::STAGE_MARKER_CONTENT,
                )
                .unwrap();
                let whole = vec![i as u8; size];
                let sha256 = encode_hex(&sha256_bytes(&whole));
                let (file, _) = download_paths(&stage.join("nosos"), "Nosos", "windows-x64");
                let mut note = Note::start(
                    &stage,
                    "Nosos",
                    "windows-x64",
                    "1.0.0",
                    &sha256,
                    size as u64,
                );
                fs::write(&file, &whole[..if half { size / 2 } else { size }]).unwrap();
                note.add_file(&open_plain(&file).unwrap());
            }
        };
        make();
        let start = Instant::now();
        let removed = platform::cleanup_stale_staging_dirs(temp.path(), &AtomicBool::new(false));
        let inline = start.elapsed();
        assert_eq!(removed, 6);
        make();
        let start = Instant::now();
        let cleanup = platform::BackgroundCleanup::start(vec![temp.path().to_owned()]);
        let begun = start.elapsed();
        std::thread::sleep(Duration::from_millis(20));
        let start = Instant::now();
        drop(cleanup);
        println!(
            "half={half}: cleaning {inline:?}, start waits {begun:?}, exit waits {:?}",
            start.elapsed()
        );
    }
}
