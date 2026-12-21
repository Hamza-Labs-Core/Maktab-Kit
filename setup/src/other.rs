// SPDX-License-Identifier: MPL-2.0
//! Setup is for Windows. On other systems this stands in for `windows.rs`
//! so the crate builds and its tests run everywhere; macOS and Linux
//! releases ship archives instead.
use std::{
    path::{Path, PathBuf},
    process::Command,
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

pub fn working_dir(install_dir: &Path) -> Option<PathBuf> {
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
    working_dir_from(&candidates, &[install_dir])
}

pub fn arabic() -> bool {
    std::env::var("LANG").is_ok_and(|l| l.starts_with("ar"))
}

pub fn dark() -> bool {
    true
}

#[allow(dead_code)]
pub struct Entry<'a> {
    pub app: &'a str,
    pub arabic: &'a str,
    pub version: &'a str,
    pub url: &'a str,
    pub dir: &'a Path,
    pub exe: &'a Path,
    pub icon: &'a Path,
    pub uninstaller: &'a Path,
    pub size_kib: u64,
}

pub fn register(_entry: &Entry) -> Result<(), String> {
    Ok(())
}

pub fn unregister(_app: &str) -> Result<(), String> {
    Ok(())
}

pub fn wait_for(_pid: u32, _seconds: u32) {}

pub fn worker_copy(app: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{app}-uninstall-{}", std::process::id()))
}

pub fn spawn_detached(command: &mut Command) -> std::io::Result<()> {
    command.spawn().map(|_| ())
}

pub fn delete_self_later(exe: &Path) {
    let _ = std::fs::remove_file(exe);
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
}
