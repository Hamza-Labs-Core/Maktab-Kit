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

pub fn working_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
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
