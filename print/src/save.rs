// SPDX-License-Identifier: MPL-2.0
//! Writes the PDF to the file the user chose.
use crate::{Cancel, Error, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The names of files that are being written: this, six letters, and `.tmp`.
const PREFIX: &str = ".maktab-pdf-";
const SUFFIX: &str = ".tmp";
/// Nothing takes this long to write.
const OLD: Duration = Duration::from_secs(24 * 60 * 60);

/// Writes next to the file and then takes its place, so that a full disk
/// never leaves half a PDF, or destroys the one that was there. A link stays
/// and what it leads to is written; who may read a file that was there does
/// not change.
pub fn save(path: &Path, pdf: &[u8]) -> Result<()> {
    save_unless(path, pdf, &Cancel::default())
}

/// The same, but once `cancel` says so the file stays as it was.
pub(crate) fn save_unless(path: &Path, pdf: &[u8], cancel: &Cancel) -> Result<()> {
    cancel.check()?;
    let failed = |e: std::io::Error| Error::File(e.to_string());
    let path = behind_links(path);
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(PREFIX).suffix(SUFFIX);
    #[cfg(unix)]
    let rights = {
        use std::os::unix::fs::PermissionsExt;
        let there = std::fs::metadata(&path).ok().filter(|m| m.is_file());
        if there.is_none() {
            // As any new file; the umask of the user takes its part away.
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        // Until it is whole, only the user reads the new version of a file.
        there.map(|m| m.permissions())
    };
    let mut file = builder.tempfile_in(folder).map_err(failed)?;
    // Tells `sweep` in another window that this one is in use.
    let _ = file.as_file().try_lock();
    file.write_all(pdf).map_err(failed)?;
    #[cfg(unix)]
    if let Some(rights) = rights {
        // Some network folders refuse it. The file is then only stricter.
        let _ = file.as_file().set_permissions(rights);
    }
    file.as_file().sync_all().map_err(failed)?;
    cancel.check()?;
    file.persist(&path).map_err(|e| failed(e.error))?;
    sweep(folder, OLD);
    Ok(())
}

/// The file at the end of the links, also when it is not there yet.
fn behind_links(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // As many as Linux follows.
    for _ in 0..40 {
        let Ok(next) = std::fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("")).join(next);
    }
    path
}

/// Deletes what a crash or a power cut left of this in the folder: only files
/// with our name, that hold a PDF or nothing, that nobody has touched for
/// `age` and nobody is writing now.
fn sweep(folder: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    // A folder with more is not worth the time.
    for entry in entries.take(10_000).flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX))
            .is_some_and(|id| id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric()));
        if ours && left_behind(&entry, age).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn left_behind(entry: &std::fs::DirEntry, age: Duration) -> std::io::Result<bool> {
    // Of the entry itself, not of what a link leads to.
    let about = entry.metadata()?;
    let old = about.modified()?.elapsed().is_ok_and(|since| since >= age);
    if !about.is_file() || !old {
        return Ok(false);
    }
    let mut file = File::open(entry.path())?;
    if file.try_lock().is_err() {
        return Ok(false);
    }
    let mut start = Vec::new();
    Read::by_ref(&mut file).take(5).read_to_end(&mut start)?;
    Ok(start.is_empty() || start == b"%PDF-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_ours_is_swept() {
        let folder = tempfile::tempdir().unwrap();
        let at = |name: &str| folder.path().join(name);
        let ours = [".maktab-pdf-aB3dE6.tmp", ".maktab-pdf-000000.tmp"];
        std::fs::write(at(ours[0]), b"%PDF-1.7 half").unwrap();
        std::fs::write(at(ours[1]), b"").unwrap();
        let others = [
            ".maktab-pdf-aB3dE7.tmp",
            ".maktab-pdf-report.pdf.tmp",
            ".maktab-aB3dE6.tmp",
            "report.pdf",
        ];
        std::fs::write(at(others[0]), b"something else").unwrap();
        for name in &others[1..] {
            std::fs::write(at(name), b"%PDF-1.7").unwrap();
        }
        let used = at(".maktab-pdf-inUse0.tmp");
        let writing = File::create(&used).unwrap();
        writing.lock().unwrap();

        sweep(folder.path(), OLD);
        assert!(ours.iter().all(|name| at(name).exists()), "not old yet");
        sweep(folder.path(), Duration::ZERO);
        assert!(!ours.iter().any(|name| at(name).exists()));
        assert!(others.iter().all(|name| at(name).exists()));
        assert!(used.exists(), "someone is writing it");
    }

    #[test]
    fn one_that_is_stopped_leaves_the_file_as_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.pdf");
        std::fs::write(&path, "old").unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        let result = save_unless(&path, b"%PDF-new", &cancel);
        assert_eq!(result, Err(Error::Cancelled));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_stays_private_and_a_link_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let folder = tempfile::tempdir().unwrap();
        let (file, link) = (folder.path().join("a.pdf"), folder.path().join("b.pdf"));
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink("a.pdf", &link).unwrap();
        save(&link, b"%PDF-new").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&file).unwrap(), b"%PDF-new");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        // A link to a file that is not there yet makes it.
        let (new, ahead) = (folder.path().join("c.pdf"), folder.path().join("d.pdf"));
        symlink(&new, &ahead).unwrap();
        save(&ahead, b"%PDF-new").unwrap();
        assert!(ahead.is_symlink() && new.is_file());
        assert_ne!(mode(&new) & 0o400, 0);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 4);
    }
}
