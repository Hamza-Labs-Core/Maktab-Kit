// SPDX-License-Identifier: MPL-2.0
//! Putting the app's folder in place and taking it away, under
//! `<base>\<App>` (on Windows `%LOCALAPPDATA%\Programs\<App>`). Only files:
//! the Start menu shortcut and the Installed apps entry are in `platform`.
//!
//! An install unpacks into a fresh `.<App>-new-*` folder beside the target,
//! records an integrity manifest (`.maktab-manifest`) of all unpacked regular
//! files, scans the previous installation fail-closed before replacing it,
//! swaps the new version in with renames (rolling back on failure), and cleans
//! up the previous folder via non-recursive verified file unlinking plus
//! bottom-up `fs::remove_dir` (never `fs::remove_dir_all`). Leftover
//! `.<App>-new-*` and `.<App>-old-*` folders from an interrupted run are also
//! scanned fail-closed and cleaned non-recursively on the next run.
use flate2::read::GzDecoder;
use maktab_kit::update::{
    closing::{self, CancelGate, CloseError},
    fs_ops,
    install_paths::{AppPaths, FLAT_VERSION_FILE, FileLock, InstallLayout, OsLayout},
    owned_tree::{self, OwnedTreeError, OwnedTreeOutcome, OwnedTreePolicy, remove_owned_tree},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    env,
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_SCAN_DEPTH: usize = 16;
const MAX_SCAN_ENTRIES: usize = 8192;
const MAX_SYMLINK_HOPS: usize = 32;

const INSTALL_MANIFEST: &str = owned_tree::INSTALL_MANIFEST;
const INSTALL_MANIFEST_HEADER: &str = "maktab-manifest-v1";
const INSTALL_VERSION_FILE: &str = FLAT_VERSION_FILE;
const MAX_INSTALL_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Minimal pure-Rust FIPS 180-4 SHA-256 implementation so `maktab-setup` gains
/// zero extra Cargo dependencies.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let val = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (val(chunk[0])? << 4) | val(chunk[1])?;
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallDirSafety {
    Clean,
    ContainsUserFiles(Vec<PathBuf>),
    Incomplete(String),
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn has_non_utf8_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.to_str().is_none())
}

fn normalize_root_path(dir: &Path) -> PathBuf {
    let mut comps: Vec<Component<'_>> = dir.components().collect();
    while comps.len() > 1 && matches!(comps.last(), Some(Component::CurDir)) {
        comps.pop();
    }
    let normalized: PathBuf = comps.into_iter().collect();
    if normalized.as_os_str().is_empty() {
        dir.to_path_buf()
    } else {
        normalized
    }
}

fn manifest_rel_display(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str()?;
                if s.is_empty()
                    || s == "."
                    || s == ".."
                    || s.contains('/')
                    || s.contains('\\')
                    || s.contains('\n')
                    || s.contains('\r')
                    || s.contains('\0')
                {
                    return None;
                }
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn manifest_lookup_key(rel_display: &str) -> String {
    #[cfg(windows)]
    {
        rel_display.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        rel_display.to_owned()
    }
}

fn validate_manifest_rel_str(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.contains('\r')
        || raw.contains('\n')
    {
        return None;
    }
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
    }
    Some(manifest_lookup_key(raw))
}

fn sha256_regular_file(path: &Path) -> Result<[u8; 32], String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if is_symlink_or_reparse(&meta) {
        return Err(format!(
            "symlink found in install directory: {}",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let mut file =
        fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

#[derive(Clone, Copy, Debug)]
struct ScanLimits {
    max_depth: usize,
    max_entries: usize,
    max_manifest_bytes: u64,
}

impl ScanLimits {
    const DEFAULT: Self = Self {
        max_depth: MAX_SCAN_DEPTH,
        max_entries: MAX_SCAN_ENTRIES,
        max_manifest_bytes: MAX_INSTALL_MANIFEST_BYTES,
    };
}

fn load_install_manifest(
    dir: &Path,
    limits: ScanLimits,
) -> Result<Option<BTreeMap<String, [u8; 32]>>, InstallDirSafety> {
    let manifest_path = dir.join(INSTALL_MANIFEST);
    let meta = match fs::symlink_metadata(&manifest_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(InstallDirSafety::Incomplete(format!(
                "cannot inspect install manifest {}: {e}",
                manifest_path.display()
            )));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&meta) {
        return Err(InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            manifest_path.display()
        )));
    }
    if !meta.is_file() {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest is not a regular file: {}",
            manifest_path.display()
        )));
    }
    if meta.len() > limits.max_manifest_bytes {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest exceeds maximum size: {}",
            manifest_path.display()
        )));
    }
    let file = fs::File::open(&manifest_path).map_err(|e| {
        InstallDirSafety::Incomplete(format!(
            "cannot read install manifest {}: {e}",
            manifest_path.display()
        ))
    })?;
    let mut raw = Vec::new();
    file.take(limits.max_manifest_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| {
            InstallDirSafety::Incomplete(format!(
                "cannot read install manifest {}: {e}",
                manifest_path.display()
            ))
        })?;
    if raw.len() as u64 > limits.max_manifest_bytes {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest exceeds maximum size: {}",
            manifest_path.display()
        )));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        InstallDirSafety::Incomplete(format!(
            "malformed non-UTF-8 install manifest: {}",
            manifest_path.display()
        ))
    })?;
    let mut lines = text.lines();
    if lines.next() != Some(INSTALL_MANIFEST_HEADER) {
        return Err(InstallDirSafety::Incomplete(format!(
            "malformed install manifest header: {}",
            manifest_path.display()
        )));
    }
    let mut entries = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if entries.len() >= limits.max_entries {
            return Err(InstallDirSafety::Incomplete(format!(
                "install manifest exceeds maximum entry limit: {}",
                manifest_path.display()
            )));
        }
        let bytes = line.as_bytes();
        if bytes.len() < 66 || bytes[64] != b' ' {
            return Err(InstallDirSafety::Incomplete(format!(
                "malformed install manifest entry in {}",
                manifest_path.display()
            )));
        }
        let digest = decode_hex_32(&line[..64]).ok_or_else(|| {
            InstallDirSafety::Incomplete(format!(
                "malformed SHA-256 in install manifest {}",
                manifest_path.display()
            ))
        })?;
        let key = validate_manifest_rel_str(&line[65..]).ok_or_else(|| {
            InstallDirSafety::Incomplete(format!(
                "invalid relative path in install manifest {}",
                manifest_path.display()
            ))
        })?;
        if entries.insert(key, digest).is_some() {
            return Err(InstallDirSafety::Incomplete(format!(
                "duplicate entry in install manifest {}",
                manifest_path.display()
            )));
        }
    }
    Ok(Some(entries))
}

#[cfg(test)]
fn write_install_manifest(root: &Path) -> Result<(), Error> {
    write_install_manifest_with_limits(root, ScanLimits::DEFAULT)
}

fn write_install_manifest_with_limits(root: &Path, limits: ScanLimits) -> Result<(), Error> {
    let norm_root = normalize_root_path(root);
    let manifest_path = norm_root.join(INSTALL_MANIFEST);
    match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_file() {
                return Err(format!(
                    "refusing to overwrite non-regular manifest path {}",
                    manifest_path.display()
                )
                .into());
            }
            let digest = sha256_regular_file(&manifest_path)
                .map_err(|_| Error::Other("Kept unknown manifest".into()))?;
            if !matches!(load_install_manifest(&norm_root, limits), Ok(Some(_))) {
                return Err(Error::Other("Kept unknown manifest".into()));
            }
            fs_ops::remove_verified(&manifest_path, digest)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // Reserve one entry slot for `.maktab-manifest` itself so the staged
    // directory stays within `limits.max_entries` after writing the manifest.
    let mut visited_entries: usize = 1;
    if visited_entries > limits.max_entries {
        return Err(format!(
            "staged update exceeds maximum entry limit ({}): {}",
            limits.max_entries,
            norm_root.display()
        )
        .into());
    }

    let mut stack: Vec<(PathBuf, usize)> = vec![(norm_root.clone(), 0)];
    let mut records: Vec<(String, String)> = Vec::new();
    while let Some((current, depth)) = stack.pop() {
        for entry_res in fs::read_dir(&current)? {
            let entry = entry_res?;
            let path = entry.path();
            let rel = path
                .strip_prefix(&norm_root)
                .map_err(|e| Error::Other(e.to_string()))?;
            if rel == Path::new(INSTALL_MANIFEST) {
                continue;
            }
            visited_entries += 1;
            if visited_entries > limits.max_entries {
                return Err(format!(
                    "staged update exceeds maximum entry limit ({}): {}",
                    limits.max_entries,
                    norm_root.display()
                )
                .into());
            }
            let meta = fs::symlink_metadata(&path)?;
            if is_symlink_or_reparse(&meta) {
                return Err(format!("symlink found in staged update: {}", path.display()).into());
            }
            if meta.is_dir() {
                let next_depth = depth + 1;
                if next_depth > limits.max_depth {
                    return Err(format!(
                        "staged update exceeds maximum scan depth ({}): {}",
                        limits.max_depth,
                        path.display()
                    )
                    .into());
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if has_non_utf8_extension(&path) {
                    return Err(format!(
                        "file with non-UTF-8 extension in staged update: {}",
                        path.display()
                    )
                    .into());
                }
                let rel_display = manifest_rel_display(rel).ok_or_else(|| {
                    Error::Other(format!(
                        "invalid relative path in staged update: {}",
                        path.display()
                    ))
                })?;
                let digest = sha256_regular_file(&path).map_err(Error::Other)?;
                records.push((rel_display, encode_hex(&digest)));
            } else {
                return Err(format!(
                    "unexpected non-regular entry in staged update: {}",
                    path.display()
                )
                .into());
            }
        }
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));

    let mut content = String::from(INSTALL_MANIFEST_HEADER);
    content.push('\n');
    if content.len() as u64 > limits.max_manifest_bytes {
        return Err(format!(
            "staged install manifest exceeds maximum size ({} bytes): {}",
            limits.max_manifest_bytes,
            manifest_path.display()
        )
        .into());
    }
    for (rel, hex) in records {
        let line_bytes = (hex.len() + 1 + rel.len() + 1) as u64;
        if (content.len() as u64).saturating_add(line_bytes) > limits.max_manifest_bytes {
            return Err(format!(
                "staged install manifest exceeds maximum size ({} bytes): {}",
                limits.max_manifest_bytes,
                manifest_path.display()
            )
            .into());
        }
        content.push_str(&hex);
        content.push(' ');
        content.push_str(&rel);
        content.push('\n');
    }
    fs_ops::write_streamed(&manifest_path, &mut content.as_bytes())?;
    Ok(())
}

#[derive(Debug)]
struct VerifiedFile {
    path: PathBuf,
    manifest_sha256: Option<[u8; 32]>,
}

#[cfg(test)]
fn scan_install_dir_safety(dir: &Path) -> InstallDirSafety {
    scan_install_dir_safety_for_limits(dir, ScanLimits::DEFAULT)
}

fn scan_install_dir_safety_for_limits(dir: &Path, limits: ScanLimits) -> InstallDirSafety {
    match scan_install_dir_snapshot(dir, limits, false) {
        Ok(()) => InstallDirSafety::Clean,
        Err(unsafe_state) => unsafe_state,
    }
}

fn scan_install_dir_snapshot(
    dir: &Path,
    limits: ScanLimits,
    require_complete: bool,
) -> Result<(), InstallDirSafety> {
    let max_depth = limits.max_depth;
    let max_entries = limits.max_entries;
    let norm_dir = normalize_root_path(dir);
    let root_meta = match fs::symlink_metadata(&norm_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if require_complete {
                return Err(InstallDirSafety::Incomplete(format!(
                    "install directory missing: {}",
                    norm_dir.display()
                )));
            }
            return Ok(());
        }
        Err(e) => {
            return Err(InstallDirSafety::Incomplete(format!(
                "cannot inspect {}: {e}",
                norm_dir.display()
            )));
        }
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&root_meta) {
        return Err(InstallDirSafety::Incomplete(format!(
            "symlink found in install directory: {}",
            norm_dir.display()
        )));
    }
    if !root_meta.is_dir() {
        return Err(InstallDirSafety::Incomplete(format!(
            "install path is not a directory: {}",
            norm_dir.display()
        )));
    }

    let manifest = load_install_manifest(&norm_dir, limits)?;
    let manifest_path = norm_dir.join(INSTALL_MANIFEST);
    if require_complete && manifest.is_none() {
        return Err(InstallDirSafety::Incomplete(format!(
            "install manifest missing: {}",
            manifest_path.display()
        )));
    }

    let mut stack: Vec<(PathBuf, usize)> = vec![(norm_dir.clone(), 0)];
    let mut visited_entries: usize = 0;
    let mut user_files: Vec<PathBuf> = Vec::new();
    let mut seen_manifest_keys: BTreeSet<String> = BTreeSet::new();

    while let Some((current, depth)) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) => {
                return Err(InstallDirSafety::Incomplete(format!(
                    "cannot read directory {}: {e}",
                    current.display()
                )));
            }
        };
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "error reading entry in {}: {e}",
                        current.display()
                    )));
                }
            };
            visited_entries += 1;
            if visited_entries > max_entries {
                return Err(InstallDirSafety::Incomplete(format!(
                    "install directory exceeds maximum entry limit ({max_entries}): {}",
                    norm_dir.display()
                )));
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) => {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "cannot inspect {}: {e}",
                        path.display()
                    )));
                }
            };
            if is_symlink_or_reparse(&meta) {
                return Err(InstallDirSafety::Incomplete(format!(
                    "symlink found in install directory: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                let is_manifest_file = manifest.as_ref().is_some_and(|map| {
                    let Some(rel) = path.strip_prefix(&norm_dir).ok() else {
                        return false;
                    };
                    let Some(display) = manifest_rel_display(rel) else {
                        return false;
                    };
                    map.contains_key(&manifest_lookup_key(&display))
                });
                if is_manifest_file {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "manifest-listed file replaced by directory: {}",
                        path.display()
                    )));
                }
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "install directory exceeds maximum scan depth ({max_depth}): {}",
                        path.display()
                    )));
                }
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if path == manifest_path {
                    continue;
                }
                // N5: `.maktab-version` is setup's own version metadata file; an
                // unreadable/corrupt `.maktab-version` must never block an update
                // or uninstall when scanning `aside`.
                if !require_complete
                    && current == norm_dir
                    && path
                        .file_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case(INSTALL_VERSION_FILE))
                {
                    continue;
                }
                if has_non_utf8_extension(&path) {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "file with non-UTF-8 extension in install directory: {}",
                        path.display()
                    )));
                }
                let matched_entry = manifest.as_ref().and_then(|map| {
                    let rel = path.strip_prefix(&norm_dir).ok()?;
                    let display = manifest_rel_display(rel)?;
                    let key = manifest_lookup_key(&display);
                    map.get(&key).copied().map(|digest| (key, digest))
                });
                if let Some((key, expected)) = matched_entry {
                    let actual =
                        sha256_regular_file(&path).map_err(InstallDirSafety::Incomplete)?;
                    if actual == expected {
                        seen_manifest_keys.insert(key);
                    } else {
                        user_files.push(path);
                    }
                } else {
                    // X2: Any file not listed in `.maktab-manifest` (including
                    // non-document files like `archive.db` or any file in a
                    // directory with no manifest) is never ours to delete.
                    user_files.push(path);
                }
            } else {
                return Err(InstallDirSafety::Incomplete(format!(
                    "unexpected non-regular entry in install directory: {}",
                    path.display()
                )));
            }
        }
    }

    if !user_files.is_empty() {
        user_files.sort();
        return Err(InstallDirSafety::ContainsUserFiles(user_files));
    }

    // X1: For complete backup verification, every file listed in the manifest
    // must still exist on disk with its recorded hash.
    if require_complete && let Some(ref map) = manifest {
        for key in map.keys() {
            if !seen_manifest_keys.contains(key) {
                return Err(InstallDirSafety::Incomplete(format!(
                    "manifest-listed file missing: {key}"
                )));
            }
        }
    }

    Ok(())
}

fn verify_file_for_unlink(vf: &VerifiedFile) -> bool {
    let Ok(meta) = fs::symlink_metadata(&vf.path) else {
        return false;
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() || has_non_utf8_extension(&vf.path) {
        return false;
    }
    let Some(expected) = vf.manifest_sha256 else {
        return false;
    };
    sha256_regular_file(&vf.path).is_ok_and(|actual| actual == expected)
}

fn absolutize(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(env::current_dir().ok()?.join(path))
    }
}

#[derive(Clone, Debug)]
enum OwnedComp {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

fn to_owned_components(path: &Path) -> Vec<OwnedComp> {
    path.components()
        .map(|comp| match comp {
            Component::Prefix(p) => OwnedComp::Prefix(p.as_os_str().to_os_string()),
            Component::RootDir => OwnedComp::RootDir,
            Component::CurDir => OwnedComp::CurDir,
            Component::ParentDir => OwnedComp::ParentDir,
            Component::Normal(part) => OwnedComp::Normal(part.to_os_string()),
        })
        .collect()
}

fn build_path(prefix: Option<&OsStr>, has_root: bool, segments: &[OsString]) -> PathBuf {
    let mut out = PathBuf::new();
    if let Some(pre) = prefix {
        let mut root = pre.to_os_string();
        if has_root {
            root.push(std::path::MAIN_SEPARATOR_STR);
        }
        out.push(root);
    } else if has_root {
        out.push(std::path::MAIN_SEPARATOR_STR);
    }
    for seg in segments {
        out.push(seg);
    }
    out
}

fn canonicalize_resolved_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut comps: Vec<Component<'_>> = path.components().collect();
    let mut tail: Vec<OsString> = Vec::new();
    while let Some(last) = comps.pop() {
        match last {
            Component::Normal(part) => tail.push(part.to_os_string()),
            _ => break,
        }
        if comps.is_empty() {
            break;
        }
        let prefix: PathBuf = comps.iter().collect();
        if let Ok(mut resolved) = fs::canonicalize(&prefix) {
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }
    path.to_path_buf()
}

fn resolve_path_following_symlinks(path: &Path) -> Option<PathBuf> {
    let abs = absolutize(path)?;
    let mut queue: VecDeque<OwnedComp> = to_owned_components(&abs).into();
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut segments: Vec<OsString> = Vec::new();
    let mut hops: usize = 0;

    while let Some(comp) = queue.pop_front() {
        match comp {
            OwnedComp::Prefix(pre) => {
                prefix = Some(pre);
                has_root = false;
                segments.clear();
            }
            OwnedComp::RootDir => {
                has_root = true;
                segments.clear();
            }
            OwnedComp::CurDir => {}
            OwnedComp::ParentDir => {
                segments.pop();
            }
            OwnedComp::Normal(part) => {
                let mut candidate = build_path(prefix.as_deref(), has_root, &segments);
                candidate.push(&part);
                if fs::symlink_metadata(&candidate).is_ok_and(|m| is_symlink_or_reparse(&m))
                    && let Ok(target) = fs::read_link(&candidate)
                {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return None;
                    }
                    let target_comps = to_owned_components(&target);
                    for tc in target_comps.into_iter().rev() {
                        queue.push_front(tc);
                    }
                    continue;
                }
                segments.push(part);
            }
        }
    }

    let resolved = build_path(prefix.as_deref(), has_root, &segments);
    if resolved.as_os_str().is_empty() {
        return None;
    }
    Some(canonicalize_resolved_prefix(&resolved))
}

#[cfg(windows)]
fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
    #[derive(PartialEq, Eq)]
    enum NormComp {
        Disk(u8),
        Unc(String, String),
        Verbatim(String),
        Device(String),
        Root,
        Normal(String),
        Parent,
    }
    fn normalize(path: &Path) -> Vec<NormComp> {
        use std::path::Prefix;
        let mut out = Vec::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(p) => match p.kind() {
                    Prefix::VerbatimDisk(d) | Prefix::Disk(d) => {
                        out.push(NormComp::Disk(d.to_ascii_lowercase()));
                    }
                    Prefix::VerbatimUNC(srv, shr) | Prefix::UNC(srv, shr) => {
                        out.push(NormComp::Unc(
                            srv.to_string_lossy().to_lowercase(),
                            shr.to_string_lossy().to_lowercase(),
                        ));
                    }
                    Prefix::Verbatim(v) => {
                        out.push(NormComp::Verbatim(v.to_string_lossy().to_lowercase()));
                    }
                    Prefix::DeviceNS(v) => {
                        out.push(NormComp::Device(v.to_string_lossy().to_lowercase()));
                    }
                },
                Component::RootDir => out.push(NormComp::Root),
                Component::CurDir => {}
                Component::ParentDir => out.push(NormComp::Parent),
                Component::Normal(part) => {
                    out.push(NormComp::Normal(part.to_string_lossy().to_lowercase()));
                }
            }
        }
        out
    }
    let cand = normalize(candidate);
    let base = normalize(base);
    !base.is_empty() && cand.len() >= base.len() && cand[..base.len()] == base[..]
}

#[cfg(not(windows))]
fn normalized_starts_with(candidate: &Path, base: &Path) -> bool {
    candidate.starts_with(base)
}

#[cfg(windows)]
fn lexical_collapse_win32(path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;
    let mut has_parent = false;
    let mut out: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                if matches!(
                    p.kind(),
                    Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)
                ) {
                    return None;
                }
                out.push(comp);
            }
            Component::RootDir => out.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                has_parent = true;
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            Component::Normal(_) => out.push(comp),
        }
    }
    if !has_parent || out.is_empty() {
        return None;
    }
    Some(out.into_iter().collect())
}

/// Returns `true` when `path` lies inside (or equals) `dir`, accounting for
/// chained symlinks/junctions, nonexistent targets, parent resolution, and
/// Windows case-insensitive / `\\?\` / Win32 lexical `..` normalization.
pub(crate) fn path_is_inside_dir(path: &Path, dir: &Path) -> bool {
    let Some(canon_dir) = resolve_path_following_symlinks(dir) else {
        return false;
    };
    let Some(abs_path) = absolutize(path) else {
        return false;
    };

    if let Ok(canon_target) = fs::canonicalize(&abs_path)
        && normalized_starts_with(&canon_target, &canon_dir)
    {
        return true;
    }

    if let Some(resolved) = resolve_path_following_symlinks(&abs_path)
        && normalized_starts_with(&resolved, &canon_dir)
    {
        return true;
    }

    let mut comps: Vec<Component<'_>> = abs_path.components().collect();
    while comps.len() > 1 && matches!(comps.last(), Some(Component::CurDir)) {
        comps.pop();
    }
    if matches!(comps.last(), Some(Component::Normal(_))) {
        comps.pop();
        if !comps.is_empty() {
            let parent: PathBuf = comps.iter().collect();
            if let Some(canon_parent) = resolve_path_following_symlinks(&parent)
                && normalized_starts_with(&canon_parent, &canon_dir)
            {
                return true;
            }
        }
    }

    #[cfg(windows)]
    {
        if let Some(collapsed) = lexical_collapse_win32(&abs_path) {
            if let Some(resolved) = resolve_path_following_symlinks(&collapsed)
                && normalized_starts_with(&resolved, &canon_dir)
            {
                return true;
            }
            if let Some(parent) = collapsed.parent()
                && let Some(canon_parent) = resolve_path_following_symlinks(parent)
                && normalized_starts_with(&canon_parent, &canon_dir)
            {
                return true;
            }
        }
    }

    false
}

fn describe_unsafety(safety: &InstallDirSafety) -> String {
    match safety {
        InstallDirSafety::Clean => "clean".to_owned(),
        InstallDirSafety::ContainsUserFiles(files) => {
            if let Some(first) = files.first() {
                if files.len() == 1 {
                    format!("contains user or modified file {}", first.display())
                } else {
                    format!(
                        "contains {} user or modified files (including {})",
                        files.len(),
                        first.display()
                    )
                }
            } else {
                "contains user or modified files".to_owned()
            }
        }
        InstallDirSafety::Incomplete(reason) => reason.clone(),
    }
}

fn dir_entry_exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Why an install or removal stopped.
#[derive(Debug)]
pub enum Error {
    /// The app is running from the install folder.
    AppOpen,
    #[cfg_attr(not(windows), allow(dead_code))]
    FileInUse(PathBuf),
    /// The app is running a version that does not participate in cooperative
    /// closing and must be closed manually by the user (X6).
    MustCloseManually,
    /// The user cancelled before the irreversible commit boundary (X5).
    Cancelled,
    /// Attempted to install an older version over a newer installed version (X8).
    Downgrade { installed: String, incoming: String },
    /// Anything else, in the system's words.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::FileInUse(path) => write!(f, "{} is in use. Close the file and try again.", path.display()),
            Error::AppOpen => f.write_str("The app is open. Close it, then try again."),
            Error::MustCloseManually => {
                f.write_str("The running app cannot be closed automatically. Close it manually, then try again.")
            }
            Error::Cancelled => f.write_str(maktab_kit::update::closing::CANCELLED),
            Error::Downgrade {
                installed,
                incoming,
            } => write!(
                f,
                "Version {installed} is already installed; cannot downgrade to {incoming}."
            ),
            Error::Other(message) => f.write_str(message),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<CloseError> for Error {
    fn from(e: CloseError) -> Self {
        match e {
            CloseError::AppOpen(_) => Error::AppOpen,
            CloseError::MustCloseManually(_) => Error::MustCloseManually,
            CloseError::Cancelled => Error::Cancelled,
            CloseError::TimedOut(m) | CloseError::Other(m) => Error::Other(m),
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Other(message)
    }
}

/// Where one app lives: `<base>\<app>\<app>.exe`.
#[derive(Clone, Debug)]
pub struct Layout {
    pub base: PathBuf,
    pub app: String,
}

impl Layout {
    /// Single shared `AppPaths` descriptor backing every flat layout path.
    pub fn app_paths(&self) -> AppPaths {
        AppPaths::new(&self.app, InstallLayout::Flat)
    }

    pub fn dir(&self) -> PathBuf {
        self.base.join(&self.app)
    }

    pub fn exe(&self) -> PathBuf {
        self.app_paths()
            .executable_for(&self.dir(), OsLayout::Windows)
    }

    #[allow(dead_code)]
    pub fn marker(&self) -> PathBuf {
        self.app_paths().marker_for(&self.dir(), OsLayout::Windows)
    }

    #[allow(dead_code)]
    pub fn manifest(&self) -> PathBuf {
        self.app_paths()
            .manifest_for(&self.dir(), OsLayout::Windows)
    }

    #[allow(dead_code)]
    pub fn icon(&self) -> PathBuf {
        self.dir().join(format!("{}.ico", self.app))
    }

    pub fn uninstaller(&self) -> PathBuf {
        self.dir().join("uninstall.exe")
    }

    #[allow(dead_code)]
    pub fn installed(&self) -> bool {
        self.exe().is_file()
    }

    fn scratch(&self, kind: &str) -> String {
        self.app_paths().scratch_prefix(kind)
    }

    /// N4: Explicit interrupted-removal folder beside `<base>\<App>`.
    /// Once unlinking starts, a half-deleted folder stays here instead of
    /// being renamed back into `<base>\<App>` as a broken install.
    pub fn removing_dir(&self) -> PathBuf {
        self.app_paths().removing_dir(&self.dir())
    }

    /// Q3: Fixed, discoverable recovery uninstaller beside `<base>\<App>`.
    pub fn recovery_uninstaller(&self) -> PathBuf {
        self.app_paths().recovery_uninstaller(&self.dir())
    }

    /// Q3: Fixed parking location for `<dir>\uninstall.exe` after registration
    /// has already been switched to [`Self::recovery_uninstaller`].
    pub fn parked_uninstaller(&self) -> PathBuf {
        self.app_paths().parked_uninstaller(&self.dir())
    }

    /// Parks a non-empty folder containing preserved unknown/edited files
    /// under `.<App>-kept-*` so `<base>\<App>` and `.<App>-removing` stay clear.
    fn park_kept_dir(&self, ops: &impl Ops, source: &Path) -> io::Result<PathBuf> {
        let parked = fs_ops::temp_dir_in(&self.base, &self.scratch("kept"))?;
        fs_ops::remove_dir(&parked)?;
        settle(ops, || ops.rename(source, &parked))?;
        Ok(parked)
    }

    pub fn setup_lock_path(&self) -> PathBuf {
        self.app_paths().setup_lock_path(&self.dir())
    }

    /// Acquires an exclusive per-app setup lock so two setups or uninstallers
    /// for the same app cannot race on `<base>\<App>` or `.<App>-old-*`.
    ///
    /// X4: The lock file stays in place after drop (never unlinked while other
    /// processes may open or lock it) to prevent the A-release / B-lock /
    /// A-unlink / C-create-new-inode race.
    #[allow(dead_code)]
    pub fn acquire_setup_lock(&self) -> Result<SetupLock, Error> {
        self.wait_for_setup_lock(Duration::ZERO, &CancelGate::new(), &mut |_, _| {})
    }

    /// The same, but an uninstall that is about to end gets up to `limit` first.
    pub fn wait_for_setup_lock(
        &self,
        limit: Duration,
        gate: &CancelGate,
        notify: &mut dyn FnMut(&str, bool),
    ) -> Result<SetupLock, Error> {
        fs_ops::create_dir_all(&self.base)?;
        let path = self.setup_lock_path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && is_symlink_or_reparse(&meta)
        {
            return Err(Error::Other(format!(
                "Refusing to lock {}: lock path is a symlink.",
                path.display()
            )));
        }
        let file = fs_ops::open_lock(&path)?;
        let begin = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(SetupLock {
                        file,
                        recovery: Default::default(),
                    });
                }
                Err(fs::TryLockError::WouldBlock) if gate.is_cancelled() => {
                    return Err(Error::Cancelled);
                }
                Err(fs::TryLockError::WouldBlock) if begin.elapsed() < limit => {
                    notify(
                        &format!("Waiting for another {} setup to finish...", self.app),
                        true,
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(Error::Other(closing::already_running(&self.app)));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// Collects plain (non-symlink/non-reparse) `.<App>-old-*` backup folders
    /// beside `<base>\<App>`.
    fn old_backups(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(&self.base) else {
            return Vec::new();
        };
        let old_prefix = self.scratch("old");
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with(old_prefix.as_str()) {
                continue;
            }
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir()) {
                found.push(path);
            }
        }
        found.sort();
        found
    }

    /// X1/G1: Returns `true` iff `candidate` passes the complete manifest check
    /// via `owned_tree::verify_complete_manifest` (requiring `<App>.exe`,
    /// valid `.maktab-manifest`, every listed file present with exact SHA-256,
    /// and no unknown/modified files or links).
    fn backup_is_verified(&self, candidate: &Path, limits: ScanLimits) -> bool {
        let exe_name = format!("{}.exe", self.app);
        owned_tree::verify_complete_manifest(
            candidate,
            &[exe_name.as_str()],
            limits.max_depth,
            limits.max_entries,
            limits.max_manifest_bytes,
        )
    }

    /// G1: Builds the `OwnedTreePolicy` for removing a flat app or freshly-made
    /// `aside` backup folder through `owned_tree::remove_owned_tree`.
    /// Note: `uninstall.exe` and documentation files are intentionally omitted
    /// from `legacy_known_files` (missing manifest is no proof), and
    /// `.maktab-version` is handled via `version_marker_paths` so an edited
    /// marker is kept and reported.
    fn owned_tree_policy(&self, limits: ScanLimits, require_manifest: bool) -> OwnedTreePolicy {
        OwnedTreePolicy {
            legacy_known_files: vec![format!("{}.exe", self.app), format!("{}.ico", self.app)],
            version_marker_paths: vec![PathBuf::from(INSTALL_VERSION_FILE)],
            require_manifest,
            remove_root_if_empty: true,
            max_depth: limits.max_depth,
            max_entries: limits.max_entries,
            max_manifest_bytes: limits.max_manifest_bytes,
            ..OwnedTreePolicy::default()
        }
    }

    /// Returns the single verified backup if `<base>\<App>` is missing and
    /// needs recovery before unpacking.
    fn recoverable_single_backup(&self, limits: ScanLimits) -> Option<PathBuf> {
        let backups = self.old_backups();
        if let [only] = backups.as_slice()
            && self.backup_is_verified(only, limits)
        {
            Some(only.clone())
        } else {
            None
        }
    }

    /// X2/G1/N7: After a verified working app is in place (or clean removal finishes),
    /// clean up scratch folders beside the app strictly through G1
    /// (`owned_tree::remove_owned_tree`):
    /// - `.<App>-new-*` folders are cleaned via `remove_owned_tree` (requiring
    ///   a manifest so unknown files are kept & reported).
    /// - `.<App>-old-*` backups are removed ONLY if they pass the full X1 check
    ///   (`backup_is_verified`); any doubtful backup (missing manifest, missing
    ///   files, modified files, unknown `archive.db`, symlinks, etc.) is kept
    ///   untouched and returned so the caller can tell the user where it is.
    /// - Any leftover `.<App>-removing` interrupted-removal folder is finished
    ///   via `remove_owned_tree` (keeping & parking unknown/edited files).
    /// - Every `read_dir` error or cleanup error is returned in `sweep_errors`.
    fn tidy_verified(&self, ops: &impl Ops, limits: ScanLimits) -> (Vec<PathBuf>, Vec<String>) {
        let mut kept = Vec::new();
        let mut sweep_errors = Vec::new();
        let entries = match fs::read_dir(&self.base) {
            Ok(entries) => entries,
            Err(e) => {
                sweep_errors.push(format!(
                    "Could not scan {} for leftover folders: {e}",
                    self.base.display()
                ));
                return (kept, sweep_errors);
            }
        };
        let new_prefix = self.scratch("new");
        let old_prefix = self.scratch("old");
        let removing_name = format!(".{}-removing", self.app);
        for entry_res in entries {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    sweep_errors.push(format!(
                        "Could not read entry in {}: {e}",
                        self.base.display()
                    ));
                    continue;
                }
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_new = name.starts_with(new_prefix.as_str());
            let is_old = name.starts_with(old_prefix.as_str());
            let is_removing = name == removing_name;
            if !(is_new || is_old || is_removing) {
                continue;
            }
            let path = entry.path();
            // Real folders only: never follow a link or junction out of here,
            // and never call recursive `remove_dir_all`.
            let plain =
                fs::symlink_metadata(&path).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir());
            if !plain {
                kept.push(path);
                continue;
            }
            if is_old {
                if self.backup_is_verified(&path, limits) {
                    let policy = self.owned_tree_policy(limits, true);
                    match ops.remove_owned_tree(&path, &policy) {
                        Ok(out) if out.kept.is_empty() && !path.exists() => {}
                        Ok(_) => kept.push(path),
                        Err(e) => {
                            kept.push(path);
                            sweep_errors.push(format!("Could not clean backup: {e}"));
                        }
                    }
                } else {
                    kept.push(path);
                }
            } else if is_removing {
                let has_manifest = path.join(INSTALL_MANIFEST).is_file();
                let policy = self.owned_tree_policy(limits, has_manifest);
                match ops.remove_owned_tree(&path, &policy) {
                    Ok(out) if out.kept.is_empty() && !path.exists() => {}
                    Ok(_) => {
                        let reported = self.park_kept_dir(ops, &path).unwrap_or(path);
                        kept.push(reported);
                    }
                    Err(e) => {
                        kept.push(path);
                        sweep_errors.push(format!("Could not finish interrupted removal: {e}"));
                    }
                }
            } else {
                // `.<App>-new-*` staging leftover: clean via G1 (empty dirs or
                // verified manifest files); keep & report anything unknown.
                let policy = self.owned_tree_policy(limits, true);
                match ops.remove_owned_tree(&path, &policy) {
                    Ok(out) if out.kept.is_empty() && !path.exists() => {}
                    Ok(_) => kept.push(path),
                    Err(e) => {
                        kept.push(path);
                        sweep_errors.push(format!("Could not clean staging folder: {e}"));
                    }
                }
            }
        }
        kept.sort();
        kept.dedup();
        (kept, sweep_errors)
    }

    /// Rename the install folder out of the way, waiting a little for
    /// Windows (or a virus scan) to let go of it.
    fn set_aside(&self, ops: &impl Ops) -> Result<PathBuf, Error> {
        let aside = fs_ops::temp_dir_in(&self.base, &self.scratch("old"))?;
        fs_ops::remove_dir(&aside)?;
        settle(ops, || ops.rename(&self.dir(), &aside)).map_err(in_use)?;
        Ok(aside)
    }
}

/// Q3: Injectable registration & shortcut layer shared between production
/// Windows registry/Start-menu registration (`windows.rs`) and fault-injection
/// tests so the registered uninstall command is verified and executed directly
/// after every simulated crash.
pub trait RegistrationStore {
    /// Only the running uninstaller (or a simulated worker in tests) can
    /// vouch for a copy after the original install directory has gone.
    fn worker_digest(&self) -> Option<[u8; 32]> {
        None
    }
    fn owns_install_dir(&self, _dir: &Path) -> bool {
        false
    }
    fn register_app(&self, dir: &Path, uninstaller: &Path) -> Result<(), String>;
    fn switch_uninstaller(&self, uninstaller: &Path) -> Result<(), String>;
    /// Snapshots shortcut digests and registry ownership BEFORE removal deletes
    /// the installation directory and executables so 8.3/long path comparisons
    /// resolve live file IDs while files still exist on disk.
    fn prepare_unregister(&self) {}
    fn unregister_app(&self) -> Result<Option<String>, String>;
}

fn proven_uninstaller(layout: &Layout, worker: Option<[u8; 32]>) -> Option<[u8; 32]> {
    let path = layout.uninstaller();
    let _pins = fs_ops::pin_parents(&path).ok()?;
    let digest = sha256_regular_file(&path).ok()?;
    match owned_tree::read_manifest(&layout.dir(), owned_tree::DEFAULT_MAX_MANIFEST_BYTES) {
        Ok(Some(files)) => (files.get("uninstall.exe") == Some(&digest)).then_some(digest),
        Err(_) => None,
        Ok(None) if worker == Some(digest) => Some(digest),
        Ok(None) => owned_tree::signed_legacy_executable(&path, &layout.app),
    }
}

fn stage_recovery_copy(from: &Path, to: &Path, digest: [u8; 32]) -> io::Result<()> {
    let parent = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let staging = tempfile::Builder::new()
        .prefix(".maktab-recovery-")
        .tempdir_in(parent)?
        .keep();
    let copy = staging.join("worker");
    // A short write must never become an executable at the registered path.
    let result = fs_ops::copy(from, &copy).and_then(|_| fs_ops::rename_verified(&copy, to, digest));
    let _ = fs_ops::remove_dir(&staging);
    result
}

fn vacant_recovery_path(path: PathBuf) -> PathBuf {
    if fs::symlink_metadata(&path).is_ok() {
        owned_tree::collision_free_path(&path)
    } else {
        path
    }
}

fn reconcile_recovery_uninstaller(lock: &SetupLock) -> Vec<PathBuf> {
    let mut kept = Vec::new();
    for (path, digest) in lock.recovery.borrow_mut().drain(..) {
        if let Err(e) = fs_ops::remove_verified(&path, digest)
            && e.kind() != io::ErrorKind::NotFound
        {
            kept.push(path);
        }
    }
    kept
}

fn finish_recovery(
    layout: &Layout,
    lock: &SetupLock,
    reg: &dyn RegistrationStore,
    mut notice: Option<String>,
) -> Option<String> {
    let mut kept = reconcile_recovery_uninstaller(lock);
    for path in [layout.recovery_uninstaller(), layout.parked_uninstaller()] {
        if fs::symlink_metadata(&path).is_err() || kept.contains(&path) {
            continue;
        }
        if let Some(digest) = reg.worker_digest()
            && fs_ops::remove_verified(&path, digest).is_ok()
        {
            continue;
        }
        kept.push(path);
    }
    for path in kept {
        let item = format!("Kept {}", path.display());
        notice = Some(match notice {
            Some(prev) => format!("{prev}\n{item}"),
            None => item,
        });
    }
    notice
}

/// Held for the duration of an install or removal (including registration /
/// unregistration), preventing two setups for the same app from racing on
/// `<base>\<App>`.
///
/// X4: Intentionally leaves the lock file on disk when dropped so releasing
/// the OS lock can never unlink a file another process has just locked.
/// Explicitly unlocks in `Drop` before closing so a duplicate descriptor
/// (e.g. a concurrently forked child before `exec`) cannot keep the lock alive.
pub struct SetupLock {
    recovery: std::cell::RefCell<Vec<(PathBuf, [u8; 32])>>,
    file: fs::File,
}

impl Drop for SetupLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn format_kept_and_sweep_notice(kept: &[PathBuf], sweep_errors: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    if !kept.is_empty() {
        let list: Vec<String> = kept.iter().map(|p| p.display().to_string()).collect();
        if list.len() == 1 {
            parts.push(format!(
                "Kept unverified backup folder untouched: {}.",
                list[0]
            ));
        } else {
            parts.push(format!(
                "Kept {} unverified backup folders untouched: {}.",
                list.len(),
                list.join(", ")
            ));
        }
    }
    for err in sweep_errors {
        parts.push(err.clone());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// M2/X8: Reads the installed version for a flat layout through the ONE shared
/// kit reader (`AppPaths::read_disk_version_for` with `OsLayout::Windows`,
/// matching `Layout::exe()` on every OS): `.maktab-version` marker first,
/// then PE `VS_FIXEDFILEINFO` embedded in `<App>.exe`.
pub fn installed_version(layout: &Layout) -> Option<semver::Version> {
    layout
        .app_paths()
        .read_disk_version_for(&layout.dir(), OsLayout::Windows)
}

/// The file system steps that Windows (or a virus scan) can hold up for a
/// moment. Tests put failures in here.
trait Ops: Sized {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs_ops::rename(from, to)
    }

    fn remove_owned_tree(
        &self,
        dir: &Path,
        policy: &OwnedTreePolicy,
    ) -> Result<OwnedTreeOutcome, OwnedTreeError> {
        remove_owned_tree(dir, policy)
    }

    fn remove_file(&self, path: &Path, digest: [u8; 32]) -> io::Result<()> {
        fs_ops::remove_verified(path, digest)
    }

    fn remove_dir(&self, dir: &Path) -> io::Result<()> {
        fs_ops::remove_dir(dir)
    }

    /// The wait between two tries.
    fn pause(&self) {
        fs_ops::sleep_retry(Duration::from_millis(250));
    }
}

/// The real file system.
struct Real;

impl Ops for Real {}

/// G4/W10: Routes every flat app close check through the single shared
/// `maktab_kit::update::closing::close_app` routine.
pub fn close_flat_app(
    layout: &Layout,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
) -> Result<FileLock, Error> {
    let paths = AppPaths::new(&layout.app, InstallLayout::Flat);
    closing::close_app(
        &paths,
        &layout.dir(),
        gate,
        allow_close,
        Some(Duration::from_secs(60)),
        notify,
    )
    .map_err(Error::from)
}

fn busy(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Retry a step that fails while a file is still in use, for up to 5 s
/// (20 pauses). The last error comes back.
fn settle(ops: &impl Ops, mut step: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if busy(&e) && tries < 20 => {
                tries += 1;
                ops.pause();
            }
            other => return other,
        }
    }
}

/// A step on the app's own folder that stays held: the app is most likely
/// open.
fn in_use(e: io::Error) -> Error {
    if busy(&e) { Error::AppOpen } else { e.into() }
}

/// Refuse a folder at the app's place that does not hold the app, so that
/// install and remove never move or delete someone else's files.
fn check_holds_app(layout: &Layout, action: &str) -> Result<(), Error> {
    let dir = normalize_root_path(&layout.dir());
    let meta = fs::symlink_metadata(&dir)?;
    if is_symlink_or_reparse(&meta)
        || !meta.is_dir()
        || !(maktab_kit::update::install_paths::plain(&layout.exe(), false)
            || maktab_kit::update::install_paths::plain(&layout.uninstaller(), false)
            || owned_tree::read_manifest(&dir, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).is_ok_and(
                |m| {
                    m.is_some_and(|m| {
                        m.contains_key(&format!("{}.exe", layout.app.to_ascii_lowercase()))
                    })
                },
            ))
    {
        return Err(format!(
            "{} does not hold {}; nothing was {action}.",
            dir.display(),
            layout.app
        )
        .into());
    }
    Ok(())
}

/// The app's folder was found to hold the app, before the caller changed
/// it (the quiet uninstaller moves itself out of the folder it removes).
pub struct Checked(());

/// Check that the app's folder holds the app, ahead of `remove`.
#[cfg(test)]
pub fn check(layout: &Layout) -> Result<Checked, Error> {
    check_holds_app(layout, "removed").map(|()| Checked(()))
}

/// Ownership guard for staging directories that immediately disarms
/// `tempfile::TempDir`'s implicit `fs::remove_dir_all` via `TempDir::keep()`
/// and cleans up via `ops.remove_verified_dir` (or exact recorded extracted
/// files if dropped before `.maktab-manifest` was written) unless disarmed by
/// `into_path`.
struct VerifiedTempDir<'a, O: Ops> {
    path: Option<PathBuf>,
    extracted_files: Vec<VerifiedFile>,
    extracted_dirs: Vec<PathBuf>,
    ops: &'a O,
}

impl<'a, O: Ops> VerifiedTempDir<'a, O> {
    fn new_in(parent: &Path, prefix: &str, ops: &'a O) -> io::Result<Self> {
        let path = fs_ops::temp_dir_in(parent, prefix)?;
        Ok(Self {
            path: Some(path),
            extracted_files: Vec::new(),
            extracted_dirs: Vec::new(),
            ops,
        })
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("VerifiedTempDir path accessed after into_path")
    }

    fn record_file(&mut self, path: PathBuf, sha256: [u8; 32]) {
        self.extracted_files.push(VerifiedFile {
            path,
            manifest_sha256: Some(sha256),
        });
    }

    fn record_dir(&mut self, dir: PathBuf) {
        if !self.extracted_dirs.contains(&dir) {
            self.extracted_dirs.push(dir);
        }
    }

    fn into_path(mut self) -> PathBuf {
        self.path
            .take()
            .expect("VerifiedTempDir::into_path called twice")
    }
}

impl<O: Ops> Drop for VerifiedTempDir<'_, O> {
    fn drop(&mut self) {
        if fs_ops::is_power_loss_active() {
            return;
        }
        if let Some(path) = self.path.take() {
            if path.join(INSTALL_MANIFEST).is_file() {
                let policy = OwnedTreePolicy {
                    require_manifest: true,
                    remove_root_if_empty: true,
                    ..OwnedTreePolicy::default()
                };
                let _ = self.ops.remove_owned_tree(&path, &policy);
                return;
            }
            // Before `.maktab-manifest` is written (e.g. broken archive or
            // mid-unpack cancellation), remove ONLY the exact files we
            // unpacked (re-verifying SHA-256) and empty directories bottom-up.
            for vf in &self.extracted_files {
                if let Some(digest) = vf.manifest_sha256
                    && verify_file_for_unlink(vf)
                {
                    let _ = self.ops.remove_file(&vf.path, digest);
                }
            }
            let mut dirs = std::mem::take(&mut self.extracted_dirs);
            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for dir in dirs {
                if fs::symlink_metadata(&dir)
                    .is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir())
                {
                    let _ = self.ops.remove_dir(&dir);
                }
            }
            let _ = self.ops.remove_dir(&path);
        }
    }
}

/// Unpacks a `.tgz` archive into `stage` entry-by-entry, checking `gate` for
/// cancellation before each entry and refusing symlinks, hardlinks, or path
/// traversal. Records every unpacked regular file + SHA-256 in `stage`.
fn unpack_tar_with_cancel<O: Ops>(
    stage: &mut VerifiedTempDir<'_, O>,
    payload: &[u8],
    gate: &CancelGate,
    limits: ScanLimits,
) -> Result<(), Error> {
    let root = stage.path().to_path_buf();
    let mut archive = tar::Archive::new(GzDecoder::new(payload));
    let entries = archive
        .entries()
        .map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?;
    let mut count = 0usize;
    for entry_res in entries {
        if gate.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut entry =
            entry_res.map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?;
        let raw_path = entry
            .path()
            .map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?
            .into_owned();
        let mut rel = PathBuf::new();
        for comp in raw_path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => rel.push(part),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::Other(format!(
                        "Unable to unpack the app: unsafe archive path {}",
                        raw_path.display()
                    )));
                }
            }
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        count += 1;
        if count > limits.max_entries {
            return Err(Error::Other(format!(
                "Staged update exceeds maximum entry limit ({}).",
                limits.max_entries
            )));
        }
        let dest = root.join(&rel);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            create_stage_dirs(stage, &root, &rel)?;
        } else if entry_type.is_file() {
            if let Some(parent) = rel.parent()
                && !parent.as_os_str().is_empty()
            {
                create_stage_dirs(stage, &root, parent)?;
            }
            if gate.is_cancelled() {
                return Err(Error::Cancelled);
            }
            fs_ops::write_streamed(&dest, &mut entry)
                .map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?;
            let digest = sha256_regular_file(&dest)
                .map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?;
            stage.record_file(dest, digest);
            if gate.is_cancelled() {
                return Err(Error::Cancelled);
            }
        } else {
            return Err(format!(
                "Unable to unpack the app: unsupported archive entry {}",
                raw_path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn create_stage_dirs<O: Ops>(
    stage: &mut VerifiedTempDir<'_, O>,
    root: &Path,
    rel: &Path,
) -> Result<(), Error> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(part) = comp {
            cur.push(part);
            if !cur.exists() {
                fs_ops::create_dir(&cur)
                    .map_err(|e| Error::Other(format!("Unable to unpack the app: {e}")))?;
            }
            stage.record_dir(cur.clone());
        }
    }
    Ok(())
}

/// Install or update: unpack `payload` (a .tgz of the app folder, with
/// `<App>.exe` at its root) and swap it in.
#[allow(dead_code)]
pub fn install(layout: &Layout, payload: &[u8]) -> Result<(), Error> {
    let lock = layout.acquire_setup_lock()?;
    let gate = CancelGate::new();
    install_locked(
        layout,
        &lock,
        payload,
        None,
        false,
        &gate,
        &mut |_, _| {},
        &Real,
        ScanLimits::DEFAULT,
        || {},
        || {},
    )
    .map(|_| ())
}

/// Install or update under a caller-held [`SetupLock`] (X4), closing any
/// running copy through G4 (`closing::close_app`), enforcing downgrade checks
/// (X8), `CancelGate` cancellation before commit (G2/X5), and G1 owned-tree
/// cleanup of backups (W9/X2).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn install_with_notice_closing(
    layout: &Layout,
    lock: &SetupLock,
    payload: &[u8],
    incoming_version: Option<&str>,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    install_locked(
        layout,
        lock,
        payload,
        incoming_version,
        allow_close,
        gate,
        notify,
        &Real,
        ScanLimits::DEFAULT,
        || {},
        on_committing,
    )
}

#[cfg(test)]
pub fn install_with_notice(
    layout: &Layout,
    lock: &SetupLock,
    payload: &[u8],
    incoming_version: Option<&str>,
    gate: &CancelGate,
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    install_with_notice_closing(
        layout,
        lock,
        payload,
        incoming_version,
        false,
        gate,
        &mut |_, _| {},
        on_committing,
    )
}

#[cfg(test)]
fn install_with(layout: &Layout, payload: &[u8], ops: &impl Ops) -> Result<(), Error> {
    let lock = layout.acquire_setup_lock()?;
    let gate = CancelGate::new();
    install_locked(
        layout,
        &lock,
        payload,
        None,
        false,
        &gate,
        &mut |_, _| {},
        ops,
        ScanLimits::DEFAULT,
        || {},
        || {},
    )
    .map(|_| ())
}

#[cfg(test)]
fn install_with_limits(
    layout: &Layout,
    payload: &[u8],
    ops: &impl Ops,
    limits: ScanLimits,
) -> Result<Option<String>, Error> {
    let lock = layout.acquire_setup_lock()?;
    let gate = CancelGate::new();
    install_locked(
        layout,
        &lock,
        payload,
        None,
        false,
        &gate,
        &mut |_, _| {},
        ops,
        limits,
        || {},
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn install_locked(
    layout: &Layout,
    lock: &SetupLock,
    payload: &[u8],
    incoming_version: Option<&str>,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    ops: &impl Ops,
    limits: ScanLimits,
    before_commit_hook: impl FnOnce(),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    install_locked_inner(
        layout,
        lock,
        payload,
        incoming_version,
        allow_close,
        None,
        gate,
        notify,
        ops,
        limits,
        before_commit_hook,
        on_committing,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_locked_inner(
    layout: &Layout,
    _lock: &SetupLock,
    payload: &[u8],
    incoming_version: Option<&str>,
    allow_close: bool,
    reg: Option<&dyn RegistrationStore>,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    ops: &impl Ops,
    limits: ScanLimits,
    before_commit_hook: impl FnOnce(),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    fs_ops::create_dir_all(&layout.base)?;
    if gate.is_cancelled() {
        return Err(Error::Cancelled);
    }
    closing::wait_until_gone(&layout.dir(), closing::FOLDER_WAIT, gate, notify)?;
    let mut before_commit_hook = Some(before_commit_hook);
    let mut on_committing = Some(on_committing);
    let mut committed = false;

    // N6/U1: If an earlier update stopped after `set_aside` and before the final
    // rename (`dir` is missing and a single verified `.<App>-old-*` backup exists),
    // commit the CancelGate FIRST so NO move ever happens before commit; then
    // restore the backup so a broken payload still leaves the old app working.
    if !dir_entry_exists(&layout.dir())?
        && let Some(backup) = layout.recoverable_single_backup(limits)
    {
        if let Some(hook) = before_commit_hook.take() {
            hook();
        }
        if !gate.begin_commit() {
            return Err(Error::Cancelled);
        }
        committed = true;
        notify("Finishing installation...", false);
        if let Some(cb) = on_committing.take() {
            cb();
        }
        settle(ops, || ops.rename(&backup, &layout.dir())).map_err(in_use)?;
    }

    if dir_entry_exists(&layout.dir())? {
        let dir = layout.dir();
        if !(maktab_kit::update::install_paths::plain(&dir, true)
            && reg.is_some_and(|r| r.owns_install_dir(&dir)))
        {
            check_holds_app(layout, "installed")?;
        }
        // X8: Refuse downgrades when the installed version is known (from
        // `.maktab-version` or PE file version) and newer than `incoming_version`.
        if let Some(inc_str) = incoming_version
            && let Ok(inc_ver) = semver::Version::parse(inc_str.trim().trim_start_matches('v'))
            && let Some(cur_ver) = installed_version(layout)
            && inc_ver < cur_ver
        {
            return Err(Error::Downgrade {
                installed: cur_ver.to_string(),
                incoming: inc_ver.to_string(),
            });
        }
    }
    let mut stage = VerifiedTempDir::new_in(&layout.base, &layout.scratch("new"), ops)?;
    unpack_tar_with_cancel(&mut stage, payload, gate, limits)?;
    if !committed && gate.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let exe = format!("{}.exe", layout.app);
    if !stage.path().join(&exe).is_file() {
        return Err(format!("This setup has no {exe}.").into());
    }
    // X8: Record the installed version inside the app folder (before generating
    // `.maktab-manifest`, so it is integrity-tracked by the manifest).
    if let Some(ver) = incoming_version
        && !ver.trim().is_empty()
    {
        let ver_path = stage.path().join(INSTALL_VERSION_FILE);
        let content = format!("{}\n", ver.trim());
        fs_ops::write(&ver_path, content.as_bytes())?;
        let mut h = Sha256::new();
        h.update(content.as_bytes());
        stage.record_file(ver_path, h.finalize());
    }
    write_install_manifest_with_limits(stage.path(), limits)?;
    if !committed && gate.is_cancelled() {
        return Err(Error::Cancelled);
    }
    // Validate the staged payload fail-closed BEFORE moving `dir` aside so an
    // oversized or un-scannable payload fails cleanly without touching the
    // existing installation.
    match scan_install_dir_safety_for_limits(stage.path(), limits) {
        InstallDirSafety::Clean => {}
        unsafe_state => {
            let reason = describe_unsafety(&unsafe_state);
            return Err(Error::Other(format!(
                "Staged update failed safety verification: {reason}."
            )));
        }
    }
    let dir = layout.dir();
    let _close_lock = if dir_entry_exists(&dir)? {
        Some(close_flat_app(layout, allow_close, gate, notify)?)
    } else {
        None
    };

    #[cfg(windows)]
    if dir_entry_exists(&dir)? {
        // Probe DELETE access without changing anything. A sharing violation
        // here would otherwise look like the app itself was still running.
        use std::os::windows::fs::OpenOptionsExt;
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_file()
                && let Err(e) = fs::File::options()
                    .access_mode(0x10000)
                    .custom_flags(0x0020_0000)
                    .open(&path)
                && matches!(e.raw_os_error(), Some(32 | 33))
            {
                return Err(Error::FileInUse(path));
            }
        }
    }
    // X5/G2/N6: Atomic commit boundary (`Preparing -> Committing`). Checked right
    // before the first step that moves `dir` or puts the new version in place.
    if !committed {
        if let Some(hook) = before_commit_hook.take() {
            hook();
        }
        if !gate.begin_commit() {
            return Err(Error::Cancelled);
        }
        notify("Finishing installation...", false);
        if let Some(cb) = on_committing.take() {
            cb();
        }
    }

    // Q3: If replacing an existing install under a RegistrationStore, switch
    // the registered uninstall command to the fixed discoverable recovery
    // uninstaller BEFORE `set_aside` moves `<dir>` away! That guarantees the
    // registered uninstall command ALWAYS points to an existing executable on
    // disk even if power is lost between `set_aside` and `rename(stage, dir)`.
    let uninstaller_path = layout.uninstaller();
    let recovery_path = vacant_recovery_path(layout.recovery_uninstaller());
    let mut switched_to_recovery = false;
    let mut verified_worker = None;
    if let Some(store) = reg
        && dir_entry_exists(&dir)?
        && let Some(digest) = proven_uninstaller(layout, reg.and_then(|r| r.worker_digest()))
    {
        stage_recovery_copy(&uninstaller_path, &recovery_path, digest).map_err(|e| {
            Error::Other(format!(
                "Unable to stage recovery uninstaller {}: {e}",
                recovery_path.display()
            ))
        })?;
        if sha256_regular_file(&recovery_path).map_err(Error::Other)? != digest {
            return Err(Error::Other("Recovery copy changed".into()));
        }
        _lock
            .recovery
            .borrow_mut()
            .push((recovery_path.clone(), digest));
        store
            .switch_uninstaller(&recovery_path)
            .map_err(Error::Other)?;
        verified_worker = Some(digest);
        switched_to_recovery = true;
    }

    let restore_reg_after_rollback = |switched: bool| {
        if switched
            && uninstaller_path.is_file()
            && let Some(store) = reg
            && store.switch_uninstaller(&uninstaller_path).is_ok()
        {
            let _ = reconcile_recovery_uninstaller(_lock);
        }
    };

    let aside = if dir_entry_exists(&dir)? {
        match layout.set_aside(ops) {
            Ok(a) => Some(a),
            Err(e) => {
                restore_reg_after_rollback(switched_to_recovery);
                return Err(e);
            }
        }
    } else {
        None
    };
    let stage_path = stage.path().to_path_buf();
    // The new folder is setup's own: if it stays held, the app is not why.
    if let Err(e) = settle(ops, || ops.rename(&stage_path, &dir)) {
        let mut message = format!("Unable to put the new version in {}: {e}", dir.display());
        // Put the previous version back.
        if let Some(aside) = &aside {
            if let Err(back) = settle(ops, || ops.rename(aside, &dir)) {
                message += &format!(
                    " The previous version could not be put back either ({back}); it is in {}.",
                    aside.display()
                );
            } else {
                restore_reg_after_rollback(switched_to_recovery);
            }
        }
        drop(stage);
        return Err(Error::Other(message));
    }
    let _ = stage.into_path();
    let mut kept_backups = Vec::new();
    let mut sweep_errors = Vec::new();
    // G1/W9/N7: Clean ONLY provably-owned unchanged files from `aside` via
    // `owned_tree::remove_owned_tree`. Every remaining file/folder that wasn't
    // provably ours is carried over into `dir` at the same relative path via
    // `owned_tree::carry_over_unowned_entries` (rename, never overwrite, clear
    // `(kept)` suffix on collision; if moving fails, keep it and `aside` and
    // report them).
    if let Some(aside) = aside {
        let has_manifest = aside.join(INSTALL_MANIFEST).exists();
        let mut policy = layout.owned_tree_policy(limits, has_manifest);
        policy.remove_root_if_empty = false;
        if !has_manifest && let Some(digest) = verified_worker {
            policy
                .legacy_known_hashes
                .push(("uninstall.exe".into(), digest));
        }
        match ops.remove_owned_tree(&aside, &policy) {
            Ok(out) if out.kept.is_empty() => {
                if let Err(err) = settle(ops, || ops.remove_dir(&aside)) {
                    sweep_errors.push(format!(
                        "Could not remove empty backup folder {}: {err}",
                        aside.display()
                    ));
                    kept_backups.push(aside);
                }
            }
            Ok(out) => {
                let whole_dir_unreadable =
                    out.kept.len() == 1 && out.kept[0] == owned_tree::normalize_root_path(&aside);
                if whole_dir_unreadable {
                    kept_backups.push(aside);
                } else {
                    let carry = owned_tree::carry_over_unowned_entries(&aside, &dir);
                    sweep_errors.extend(carry.errors);
                    for path in carry.renamed_collisions {
                        sweep_errors.push(format!("Kept: {}", path.display()));
                    }
                    if !carry.left_in_old.is_empty() || aside.exists() {
                        kept_backups.push(aside);
                    }
                }
            }
            Err(err) => {
                sweep_errors.push(format!("Could not clean backup {}: {err}", aside.display()));
                kept_backups.push(aside);
            }
        }
    }
    // X2/G1/N7: Only now that a verified working app is in place at `dir`, clean up
    // verified leftovers (and any leftover `.{App}-removing`); keep any doubtful
    // backup untouched and report where it is, along with any sweep errors.
    let (tidied_kept, tidied_errors) = layout.tidy_verified(ops, limits);
    for path in tidied_kept {
        if !kept_backups.contains(&path) {
            kept_backups.push(path);
        }
    }
    sweep_errors.extend(tidied_errors);
    kept_backups.sort();
    Ok(format_kept_and_sweep_notice(&kept_backups, &sweep_errors))
}

/// Remove the app's folder. Only a folder that holds the app is removed:
/// `checked` says it was found to hold it before the caller changed it,
/// otherwise it is checked here.
#[allow(dead_code)]
pub fn remove(layout: &Layout, checked: Option<Checked>) -> Result<(), Error> {
    if !layout.base.exists() {
        return Ok(());
    }
    let lock = layout.acquire_setup_lock()?;
    let gate = CancelGate::new();
    remove_locked(
        layout,
        &lock,
        checked,
        false,
        &gate,
        &mut |_, _| {},
        &Real,
        ScanLimits::DEFAULT,
        || {},
        || {},
    )
    .map(|_| ())
}

/// Remove under a caller-held [`SetupLock`] (X4), closing any running copy
/// through G4 (`closing::close_app`), supporting `CancelGate` cancellation
/// before the first irreversible step (G2/X5), and returning a notice if
/// doubtful backup folders or sweep errors were reported (G1/X2/N7).
#[cfg(test)]
pub fn remove_with_notice_closing(
    layout: &Layout,
    lock: &SetupLock,
    checked: Option<Checked>,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    remove_locked_inner(
        layout,
        lock,
        checked,
        allow_close,
        None,
        None,
        gate,
        notify,
        &Real,
        ScanLimits::DEFAULT,
        || {},
        on_committing,
    )
    .map(|(notice, _)| notice)
}

/// N3: Quiet flat uninstall running from a temporary worker copy: acquires the
/// locks, checks the folder, closes the app, commits `CancelGate`, and ONLY
/// AFTER COMMIT parks `layout.uninstaller()` to `park_dest` (keeping a
/// recoverable copy until removal succeeds, restoring it if removal rolls back
/// intact). Returns `(notice, Option<parked_path>)` so the caller schedules
/// `delete_self_later` on success.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn remove_with_parked_exe_closing(
    layout: &Layout,
    lock: &SetupLock,
    allow_close: bool,
    park_dest: PathBuf,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<(Option<String>, Option<PathBuf>), Error> {
    remove_locked_inner(
        layout,
        lock,
        None,
        allow_close,
        Some(park_dest),
        None,
        gate,
        notify,
        &Real,
        ScanLimits::DEFAULT,
        || {},
        on_committing,
    )
}

/// Q3: Full flat install/update + registration + recovery-uninstaller
/// reconciliation under `lock`. Reconciles any leftover recovery/parked
/// uninstaller ONLY AFTER `reg.register_app` points back to `<dir>\uninstall.exe`.
#[allow(clippy::too_many_arguments)]
pub fn install_with_registration(
    layout: &Layout,
    lock: &SetupLock,
    payload: &[u8],
    incoming_version: Option<&str>,
    allow_close: bool,
    gate: &CancelGate,
    reg: &dyn RegistrationStore,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    let kept_notice = install_locked_inner(
        layout,
        lock,
        payload,
        incoming_version,
        allow_close,
        Some(reg),
        gate,
        notify,
        &Real,
        ScanLimits::DEFAULT,
        || {},
        on_committing,
    )?;
    let reg_err = reg.register_app(&layout.dir(), &layout.uninstaller()).err();
    let kept_notice = if reg_err.is_none() {
        finish_recovery(layout, lock, reg, kept_notice)
    } else {
        kept_notice
    };
    let combined = match (kept_notice, reg_err) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    Ok(combined)
}

/// Q3/N3/N4: Full flat uninstall with crash-safe recovery uninstaller protocol
/// under `lock`.
#[allow(clippy::too_many_arguments)]
pub fn remove_with_recovery_uninstaller(
    layout: &Layout,
    lock: &SetupLock,
    checked: Option<Checked>,
    allow_close: bool,
    park_exe: bool,
    gate: &CancelGate,
    reg: &dyn RegistrationStore,
    notify: &mut dyn FnMut(&str, bool),
    on_committing: impl FnOnce(),
) -> Result<(Option<String>, Vec<PathBuf>), Error> {
    reg.prepare_unregister();
    let (notice, _) = remove_locked_inner(
        layout,
        lock,
        checked,
        allow_close,
        park_exe.then(|| vacant_recovery_path(layout.parked_uninstaller())),
        Some(reg),
        gate,
        notify,
        &Real,
        ScanLimits::DEFAULT,
        || {},
        on_committing,
    )?;
    let notice = match (notice, reg.unregister_app().map_err(Error::Other)?) {
        (Some(first), Some(second)) => Some(format!("{first}\n{second}")),
        (first, second) => first.or(second),
    };
    let notice = finish_recovery(layout, lock, reg, notice);
    Ok((notice, Vec::new()))
}

#[cfg(test)]
pub fn remove_with_notice(
    layout: &Layout,
    lock: &SetupLock,
    checked: Option<Checked>,
    gate: &CancelGate,
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    remove_with_notice_closing(
        layout,
        lock,
        checked,
        false,
        gate,
        &mut |_, _| {},
        on_committing,
    )
}

#[cfg(test)]
fn remove_with(
    layout: &Layout,
    checked: Option<Checked>,
    ops: &impl Ops,
) -> Result<Option<String>, Error> {
    if !layout.base.exists() {
        return Ok(None);
    }
    let lock = layout.acquire_setup_lock()?;
    let gate = CancelGate::new();
    remove_locked(
        layout,
        &lock,
        checked,
        false,
        &gate,
        &mut |_, _| {},
        ops,
        ScanLimits::DEFAULT,
        || {},
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn remove_locked(
    layout: &Layout,
    lock: &SetupLock,
    checked: Option<Checked>,
    allow_close: bool,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    ops: &impl Ops,
    limits: ScanLimits,
    before_commit_hook: impl FnOnce(),
    on_committing: impl FnOnce(),
) -> Result<Option<String>, Error> {
    remove_locked_inner(
        layout,
        lock,
        checked,
        allow_close,
        None,
        None,
        gate,
        notify,
        ops,
        limits,
        before_commit_hook,
        on_committing,
    )
    .map(|(notice, _)| notice)
}

#[allow(clippy::too_many_arguments)]
fn remove_locked_inner(
    layout: &Layout,
    _lock: &SetupLock,
    checked: Option<Checked>,
    allow_close: bool,
    park_dest: Option<PathBuf>,
    reg: Option<&dyn RegistrationStore>,
    gate: &CancelGate,
    notify: &mut dyn FnMut(&str, bool),
    ops: &impl Ops,
    limits: ScanLimits,
    before_commit_hook: impl FnOnce(),
    on_committing: impl FnOnce(),
) -> Result<(Option<String>, Option<PathBuf>), Error> {
    let dir = layout.dir();
    if !layout.base.exists() {
        return Ok((None, None));
    }
    if gate.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let removing = layout.removing_dir();
    if !dir_entry_exists(&dir)? {
        // X5/G2/N4: Atomic commit boundary before finishing an interrupted
        // removal (`.{App}-removing`) or tidying verified backups when the
        // app folder is already missing.
        before_commit_hook();
        if !gate.begin_commit() {
            return Err(Error::Cancelled);
        }
        notify(&format!("Removing {}...", layout.app), false);
        on_committing();
        let mut kept = Vec::new();
        let mut sweep_errors = Vec::new();
        if dir_entry_exists(&removing)? {
            let has_manifest = removing.join(INSTALL_MANIFEST).is_file();
            let policy = layout.owned_tree_policy(limits, has_manifest);
            match ops.remove_owned_tree(&removing, &policy) {
                Ok(out) if out.kept.is_empty() && !removing.exists() => {}
                Ok(_) => {
                    let reported = layout.park_kept_dir(ops, &removing).unwrap_or(removing);
                    kept.push(reported);
                }
                Err(e) => {
                    return Err(Error::Other(format!(
                        "Unable to finish removing {}: {e}",
                        removing.display()
                    )));
                }
            }
        }
        // X2/N7: Explicit removal with the app folder missing: fully verified
        // backups (X1) may go; doubtful backups stay and are reported.
        let (tidied_kept, tidied_errors) = layout.tidy_verified(ops, limits);
        kept.extend(tidied_kept);
        sweep_errors.extend(tidied_errors);
        kept.sort();
        kept.dedup();
        return Ok((format_kept_and_sweep_notice(&kept, &sweep_errors), None));
    }
    if checked.is_none() {
        check_holds_app(layout, "removed")?;
    }
    let _close_lock = close_flat_app(layout, allow_close, gate, notify)?;

    // X5/G2/N3: Atomic commit boundary (`Preparing -> Committing`) right before
    // parking the installed uninstaller or moving `dir` aside. Cancel before
    // this point means ZERO moves or deletions on disk!
    before_commit_hook();
    if !gate.begin_commit() {
        return Err(Error::Cancelled);
    }
    notify(&format!("Removing {}...", layout.app), false);
    on_committing();

    // Q3/N3: Only AFTER commit:
    // 1. Copy `<dir>\uninstall.exe` to fixed discoverable `.<App>-uninstall-recovery.exe`.
    // 2. Switch registration to `recovery` FIRST so the registered uninstall
    //    command ALWAYS points to an existing executable even on power loss!
    // 3. Only THEN park `<dir>\uninstall.exe` if requested.
    let uninstaller_path = layout.uninstaller();
    let recovery_path = vacant_recovery_path(layout.recovery_uninstaller());
    let mut switched_to_recovery = false;
    if reg.is_some()
        && let Some(digest) = proven_uninstaller(layout, reg.and_then(|r| r.worker_digest()))
    {
        stage_recovery_copy(&uninstaller_path, &recovery_path, digest).map_err(|e| {
            Error::Other(format!(
                "Unable to stage recovery uninstaller {}: {e}",
                recovery_path.display()
            ))
        })?;
        if sha256_regular_file(&recovery_path).map_err(Error::Other)? != digest {
            return Err(Error::Other("Recovery copy changed".into()));
        }
        _lock
            .recovery
            .borrow_mut()
            .push((recovery_path.clone(), digest));
        if let Some(store) = reg {
            store
                .switch_uninstaller(&recovery_path)
                .map_err(Error::Other)?;
            switched_to_recovery = true;
        }
    }
    let parked_exe = if let Some(ref dest) = park_dest
        && (reg.is_none() || switched_to_recovery)
        && uninstaller_path.is_file()
    {
        if let Err(e) = settle(ops, || ops.rename(&uninstaller_path, dest)) {
            if switched_to_recovery && let Some(store) = reg {
                let _ = store.switch_uninstaller(&uninstaller_path);
                let _ = reconcile_recovery_uninstaller(_lock);
            }
            return Err(Error::Other(format!(
                "Unable to park {}: {e}",
                uninstaller_path.display()
            )));
        }
        let staged = _lock.recovery.borrow().last().cloned();
        if let Some((_, digest)) = staged {
            _lock.recovery.borrow_mut().push((dest.clone(), digest));
        }
        Some(dest.clone())
    } else {
        None
    };

    let restore_parked_and_reg_if_intact = |parked: &Option<PathBuf>| {
        if let Some(dest) = parked
            && dir.is_dir()
            && dest.is_file()
            && !uninstaller_path.exists()
        {
            let _ = settle(ops, || ops.rename(dest, &uninstaller_path));
        }
        if switched_to_recovery
            && uninstaller_path.is_file()
            && let Some(store) = reg
            && store.switch_uninstaller(&uninstaller_path).is_ok()
        {
            let _ = reconcile_recovery_uninstaller(_lock);
        }
    };

    let aside = match layout.set_aside(ops) {
        Ok(aside) => aside,
        Err(e) => {
            restore_parked_and_reg_if_intact(&parked_exe);
            return Err(e);
        }
    };
    // Refuse if the moved folder itself is a symlink/junction; never block
    // uninstall on unlisted/modified user files inside `aside` — `remove_owned_tree`
    // below removes our own verified files while keeping every unlisted/modified
    // file, symlink, and unrelated empty folder intact and reporting them!
    if fs::symlink_metadata(&aside).is_ok_and(|m| is_symlink_or_reparse(&m) || !m.is_dir()) {
        let mut message = format!(
            "Refusing to remove {}: symlink found in install directory.",
            dir.display()
        );
        if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
            message += &format!(" What is left is in {} ({back}).", aside.display());
        } else {
            restore_parked_and_reg_if_intact(&parked_exe);
        }
        return Err(Error::Other(message));
    }

    // N4 (strict): NEVER unlink any file unless the move into `.<App>-removing`
    // succeeded! If `.<App>-removing` already exists from a prior interrupted
    // run, clear/park it first; if moving `aside -> removing` fails, roll back
    // `aside -> dir` untouched with zero files unlinked.
    let mut pre_kept = Vec::new();
    if dir_entry_exists(&removing)? {
        let prev_has_manifest = removing.join(INSTALL_MANIFEST).is_file();
        let prev_policy = layout.owned_tree_policy(limits, prev_has_manifest);
        match ops.remove_owned_tree(&removing, &prev_policy) {
            Ok(out) if out.kept.is_empty() && !removing.exists() => {}
            Ok(_) => {
                if let Ok(parked) = layout.park_kept_dir(ops, &removing) {
                    pre_kept.push(parked);
                }
            }
            Err(_) => {}
        }
    }
    if dir_entry_exists(&removing)? {
        let mut message = format!(
            "Unable to prepare removal folder {}: previous interrupted removal could not be cleared.",
            removing.display()
        );
        if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
            message += &format!(" What is left is in {} ({back}).", aside.display());
        } else {
            restore_parked_and_reg_if_intact(&parked_exe);
        }
        return Err(Error::Other(message));
    }
    if let Err(e) = settle(ops, || ops.rename(&aside, &removing)) {
        let mut message = format!(
            "Unable to move {} into {}: {e}",
            aside.display(),
            removing.display()
        );
        if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
            message += &format!(" What is left is in {} ({back}).", aside.display());
        } else {
            restore_parked_and_reg_if_intact(&parked_exe);
        }
        return Err(Error::Other(message));
    }
    let remove_target = removing.clone();

    // G1/N4: Delete ONLY from `.<App>-removing` through `owned_tree::remove_owned_tree`
    // (manifest SHA-256 verified via `park_verify_and_finalize`, keeping any
    // unlisted/modified file of ANY type, any symlink, any unrelated empty
    // folder, and `.maktab-manifest` per N1).
    let has_manifest = remove_target.join(INSTALL_MANIFEST).is_file();
    let policy = layout.owned_tree_policy(limits, has_manifest);
    match ops.remove_owned_tree(&remove_target, &policy) {
        Ok(out) => {
            let mut kept = pre_kept;
            let mut sweep_errors = Vec::new();
            // If caller (`checked`) or this run (`parked_exe`) already moved the
            // only owned file (`uninstall.exe`) out of an otherwise empty folder,
            // remove the now-empty `.<App>-removing` directory cleanly.
            if out.kept.is_empty()
                && remove_target.exists()
                && (checked.is_some() || parked_exe.is_some())
            {
                let _ = settle(ops, || ops.remove_dir(&remove_target));
            }
            if !out.kept.is_empty() || remove_target.exists() {
                // Unknown or user-modified files stayed untouched (and manifest
                // stays per N1). Park out of `.{App}-removing` to `.{App}-kept-*`
                // and list every kept path in the report — NEVER put a broken
                // folder back in `dir`!
                let reported_dir = layout
                    .park_kept_dir(ops, &remove_target)
                    .unwrap_or_else(|_| remove_target.clone());
                if out.kept.is_empty() {
                    kept.push(reported_dir);
                } else {
                    for item in out.kept {
                        let rebased = item
                            .strip_prefix(&remove_target)
                            .map(|rel| reported_dir.join(rel))
                            .unwrap_or(item);
                        kept.push(rebased);
                    }
                }
            }
            let (tidied_kept, tidied_errors) = layout.tidy_verified(ops, limits);
            kept.extend(tidied_kept);
            sweep_errors.extend(tidied_errors);
            kept.sort();
            kept.dedup();
            Ok((
                format_kept_and_sweep_notice(&kept, &sweep_errors),
                parked_exe,
            ))
        }
        Err(OwnedTreeError::UnsafeRoot(p)) => {
            let mut message = format!(
                "Refusing to remove {}: path {} is a link or not a directory.",
                dir.display(),
                p.display()
            );
            if let Err(back) = settle(ops, || ops.rename(&remove_target, &dir)) {
                message += &format!(" What is left is in {} ({back}).", remove_target.display());
            } else {
                restore_parked_and_reg_if_intact(&parked_exe);
            }
            Err(Error::Other(message))
        }
        Err(OwnedTreeError::Io {
            source: e,
            removed_files,
            ..
        }) => {
            let mut message = format!("Unable to remove {}: {e}", dir.display());
            // N4: ONLY roll back to `dir` if ZERO files were deleted AND `<App>.exe`
            // is still intact! If ANY file was already deleted (`removed_files > 0`
            // or `<App>.exe` is gone), NEVER present a half-deleted folder as
            // installed — leave it in `.{App}-removing` so the next run finishes it!
            let exe_intact = remove_target.join(format!("{}.exe", layout.app)).is_file();
            if removed_files == 0 && exe_intact {
                if let Err(back) = settle(ops, || ops.rename(&remove_target, &dir)) {
                    message +=
                        &format!(" What is left is in {} ({back}).", remove_target.display());
                } else {
                    restore_parked_and_reg_if_intact(&parked_exe);
                }
            } else {
                message += &format!(
                    " Interrupted removal remains in {}; run uninstall again to finish removing it.",
                    remove_target.display()
                );
            }
            Err(Error::Other(message))
        }
    }
}

/// The size of the installed folder in KiB, for Installed apps.
#[allow(dead_code)]
pub fn size_kib(dir: &Path) -> u64 {
    fn walk(dir: &Path) -> u64 {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => walk(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => 0,
            })
            .sum()
    }
    walk(dir).div_ceil(1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn payload(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn layout(base: &Path) -> Layout {
        Layout {
            base: base.join("Programs"),
            app: "Demo".into(),
        }
    }

    #[test]
    fn installs_updates_and_removes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"one"),
                ("uninstall.exe", b"u"),
                ("old.dat", b"x"),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(layout.installed());

        // An update replaces the whole folder: files the new version lacks go.
        install(
            &layout,
            &payload(&[("./Demo.exe", b"two"), ("./uninstall.exe", b"u")]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert!(!layout.dir().join("old.dat").exists());
        // Nothing left beside it (other than the persistent setup lock file).
        assert_eq!(names(&layout.base), ["Demo"]);

        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(names(&layout.base), Vec::<String>::new());
        // Removing again is fine.
        remove(&layout, None).unwrap();
    }

    #[test]
    fn a_payload_without_the_app_changes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let error = install(&layout, &payload(&[("Other.exe", b"x")])).unwrap_err();
        assert!(error.to_string().contains("Demo.exe"), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn leftovers_of_an_interrupted_run_are_tidied() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let new_stage = layout.base.join(".Demo-new-abc123");
        fs::create_dir_all(new_stage.join("sub")).unwrap();
        fs::write(new_stage.join("sub/tmp.bin"), b"staged").unwrap();
        write_install_manifest(&new_stage).unwrap();
        let old = layout.base.join(".Demo-old-def456");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("Demo.exe"), b"old").unwrap();
        write_install_manifest(&old).unwrap();
        // Empty unmanifested folder has no proof and must stay!
        fs::create_dir_all(layout.base.join(".Demo-new-unmanifested")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        assert_eq!(
            names(&layout.base),
            [".Demo-new-unmanifested", "Demo", "Other"]
        );
    }

    #[test]
    fn refuses_to_remove_a_folder_that_is_not_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.dir().join("notes.txt"), b"mine").unwrap();
        assert!(remove(&layout, None).is_err());
        assert!(layout.dir().join("notes.txt").exists());
    }

    #[test]
    fn refuses_to_install_over_a_folder_that_is_not_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.dir().join("notes.txt"), b"mine").unwrap();
        let error = install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap_err();
        assert!(error.to_string().contains("does not hold Demo"), "{error}");
        assert!(layout.dir().join("notes.txt").exists());
        assert!(!layout.exe().exists());
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn an_unreadable_payload_fails_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        assert!(install(&layout, b"not a tgz").is_err());
        assert!(!layout.dir().exists());
        assert_eq!(names(&layout.base), Vec::<String>::new());
    }

    #[test]
    fn size_counts_every_file() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("a")).unwrap();
        fs::write(temp.path().join("a/b"), vec![0; 1500]).unwrap();
        fs::write(temp.path().join("c"), vec![0; 600]).unwrap();
        assert_eq!(size_kib(temp.path()), 3);
    }

    /// The real file system, except for the steps `fault` fails. It is
    /// asked with the step ("rename", "remove", or "remove_dir") and the folder it acts on.
    struct Faulty<F>(F);

    impl<F: Fn(&str, &Path) -> Option<io::Error>> Ops for Faulty<F> {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            match (self.0)("rename", from) {
                Some(e) => Err(e),
                None => fs::rename(from, to),
            }
        }

        fn remove_owned_tree(
            &self,
            dir: &Path,
            policy: &OwnedTreePolicy,
        ) -> Result<OwnedTreeOutcome, OwnedTreeError> {
            match (self.0)("remove", dir) {
                Some(e) => Err(OwnedTreeError::Io {
                    path: dir.to_path_buf(),
                    source: e,
                    removed_files: 0,
                }),
                None => remove_owned_tree(dir, policy),
            }
        }

        fn remove_dir(&self, dir: &Path) -> io::Result<()> {
            match (self.0)("remove_dir", dir) {
                Some(e) => Err(e),
                None => fs::remove_dir(dir),
            }
        }

        fn pause(&self) {}
    }

    /// The folder is one of setup's scratch folders of this kind.
    fn scratch(path: &Path, kind: &str) -> bool {
        let name = path.file_name().unwrap().to_string_lossy();
        name.starts_with(&format!(".Demo-{kind}-")) || (kind == "old" && name == ".Demo-removing")
    }

    fn broken() -> io::Error {
        io::Error::other("injected failure")
    }

    /// ERROR_SHARING_VIOLATION, as a virus scan holding a file gives.
    #[cfg(windows)]
    fn held() -> io::Error {
        io::Error::from_raw_os_error(32)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != ".Demo-setup.lock" && n != ".demo-install.lock")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_failed_swap_puts_the_previous_version_back() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "new")).then(broken));
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(matches!(error, Error::Other(_)), "{error}");
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert!(!error.to_string().contains("put back"), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn a_failed_rollback_is_reported_and_tidied_later() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops = Faulty(|step: &str, dir: &Path| {
            (step == "rename" && (scratch(dir, "new") || scratch(dir, "old"))).then(broken)
        });
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(
            error.to_string().contains("could not be put back"),
            "{error}"
        );
        assert!(!layout.dir().exists());
        // The previous version is where the message says.
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".Demo-old-"), "{left:?}");
        assert!(error.to_string().contains(&left[0]), "{error}");
        // The next install tidies it.
        install(&layout, &payload(&[("Demo.exe", b"two")])).unwrap();
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn a_failed_removal_puts_the_app_back() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "remove" && scratch(dir, "old")).then(broken));
        let error = remove_with(&layout, None, &ops).unwrap_err();
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert!(layout.installed());
        assert!(layout.uninstaller().is_file());
        assert_eq!(names(&layout.base), ["Demo"]);
        // Removing again works.
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), Vec::<String>::new());
    }

    #[test]
    fn a_failed_removal_that_cannot_go_back_says_where_it_is() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops = Faulty(|step: &str, dir: &Path| {
            (scratch(dir, "old") && (step == "remove" || step == "rename")).then(broken)
        });
        let error = remove_with(&layout, None, &ops).unwrap_err();
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(error.to_string().contains(&left[0]), "{error}");
        // The next removal tidies it.
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), Vec::<String>::new());
    }

    #[test]
    fn removal_tidies_leftovers_even_without_the_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let old = layout.base.join(".Demo-old-abc123");
        fs::create_dir_all(old.join("sub")).unwrap();
        fs::write(old.join("Demo.exe"), b"old").unwrap();
        fs::write(old.join("sub").join("helper.dat"), b"h").unwrap();
        write_install_manifest(&old).unwrap();
        let new_verified = layout.base.join(".Demo-new-def456");
        fs::create_dir_all(&new_verified).unwrap();
        fs::write(new_verified.join("Demo.exe"), b"new").unwrap();
        write_install_manifest(&new_verified).unwrap();
        // An empty unmanifested `.Demo-new-empty` folder has no proof and must stay!
        fs::create_dir_all(layout.base.join(".Demo-new-empty")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), [".Demo-new-empty", "Other"]);
    }

    #[test]
    fn a_checked_folder_with_only_the_uninstaller_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        // A partial install: only the uninstaller made it.
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.uninstaller(), b"u").unwrap();
        let checked = check(&layout).unwrap();
        // The quiet uninstaller then moves itself out of the folder.
        fs::rename(layout.uninstaller(), temp.path().join("parked.exe")).unwrap();
        remove(&layout, Some(checked)).unwrap();
        assert!(!layout.dir().exists());
        // Unchecked, the same empty folder is refused.
        fs::create_dir_all(layout.dir()).unwrap();
        assert!(remove(&layout, None).is_err());
        assert!(check(&layout).is_err());
        assert!(layout.dir().exists());
    }

    #[cfg(windows)]
    #[test]
    fn held_steps_are_retried() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        // Each step is held three times, then lets go.
        let tries = Cell::new(0);
        let ops = Faulty(|step: &str, dir: &Path| {
            let held_step = (step == "rename" && (scratch(dir, "new") || dir == layout.dir()))
                || (step == "remove_dir" && scratch(dir, "old"));
            if held_step && tries.get() % 4 < 3 {
                tries.set(tries.get() + 1);
                return Some(held());
            }
            if held_step {
                tries.set(tries.get() + 1);
            }
            None
        });
        // Update: set aside, swap in, remove the old folder.
        install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert_eq!(names(&layout.base), ["Demo"]);
        assert_eq!(tries.get(), 12);
        // Remove: set aside, rename to `.Demo-removing`, remove via owned_tree.
        remove_with(&layout, None, &ops).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(names(&layout.base), Vec::<String>::new());
        assert!(tries.get() >= 16);
    }

    #[cfg(windows)]
    #[test]
    fn a_new_folder_that_stays_held_is_not_reported_as_the_open_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "new")).then(held));
        let error = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        assert!(matches!(error, Error::Other(_)), "{error}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[cfg(windows)]
    #[test]
    fn an_app_folder_that_stays_held_is_reported_as_the_open_app() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && dir == layout.dir()).then(held));
        let error = remove_with(&layout, None, &ops).unwrap_err();
        assert!(matches!(error, Error::AppOpen), "{error}");
        assert!(layout.installed());
    }

    #[test]
    fn install_and_remove_roll_back_and_preserve_user_files() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();
        fs::create_dir_all(layout.dir().join("sub")).unwrap();
        let report = layout.dir().join("sub").join("report.docx");
        fs::write(&report, b"important user file").unwrap();

        // Update goes through and carries the user's file to the exact same
        // relative path in the new version's folder!
        install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert_eq!(fs::read(&report).unwrap(), b"important user file");
        assert_eq!(names(&layout.base), ["Demo"]);

        // Uninstall completes removal of our own files while preserving the
        // user's file untouched and reporting the kept folder/file in the notice!
        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("kept sub/report.docx must be listed in uninstall notice");
        assert!(!layout.exe().exists());
        assert!(notice.contains("sub"), "{notice}");
        let kept_dirs: Vec<_> = names(&layout.base)
            .into_iter()
            .filter(|n| n.starts_with(".Demo-kept-"))
            .collect();
        assert_eq!(kept_dirs.len(), 1, "{kept_dirs:?}");
        assert_eq!(
            fs::read(layout.base.join(&kept_dirs[0]).join("sub/report.docx")).unwrap(),
            b"important user file"
        );
    }

    #[test]
    fn install_carries_link_and_remove_keeps_it_without_following() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();

        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let outside_bin = outside.join("external.bin");
        fs::write(&outside_bin, b"keep").unwrap();

        #[cfg(unix)]
        let link = {
            let p = layout.dir().join("link.bin");
            std::os::unix::fs::symlink(&outside_bin, &p).unwrap();
            p
        };
        #[cfg(windows)]
        let link = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let p = layout.dir().join("link.bin");
            match std::os::windows::fs::symlink_file(&outside_bin, &p) {
                Ok(()) => p,
                Err(e) if e.raw_os_error() == Some(1314) => {
                    let j = layout.dir().join("linked-dir");
                    let out = std::process::Command::new("cmd.exe")
                        .args(["/d", "/c", "mklink", "/J"])
                        .arg(&j)
                        .arg(&outside)
                        .creation_flags(CREATE_NO_WINDOW)
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{out:?}");
                    j
                }
                Err(e) => panic!("unexpected symlink error: {e}"),
            }
        };

        install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(fs::read(&outside_bin).unwrap(), b"keep");
        assert_eq!(names(&layout.base), ["Demo"]);

        // Uninstall completes removal of our own files while keeping the
        // symlink untouched (never traversing it) and reporting it!
        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("kept symlink must be reported");
        assert!(!layout.exe().exists());
        assert_eq!(fs::read(&outside_bin).unwrap(), b"keep");
        let link_name = link.file_name().unwrap().to_string_lossy();
        assert!(notice.contains(link_name.as_ref()), "{notice}");
    }

    #[test]
    fn tidy_preserves_old_leftover_containing_user_files() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let old_with_doc = layout.base.join(".Demo-old-keepme");
        fs::create_dir_all(&old_with_doc).unwrap();
        fs::write(old_with_doc.join("notes.md"), b"important").unwrap();
        let old_clean = layout.base.join(".Demo-old-clean");
        fs::create_dir_all(&old_clean).unwrap();
        fs::write(old_clean.join("Demo.exe"), b"old").unwrap();
        write_install_manifest(&old_clean).unwrap();

        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        assert!(old_with_doc.join("notes.md").is_file());
        assert!(!old_clean.exists());
    }

    #[test]
    fn tidy_preserves_new_leftover_containing_user_file_or_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let new_with_doc = layout.base.join(".Demo-new-keepdoc");
        fs::create_dir_all(&new_with_doc).unwrap();
        fs::write(new_with_doc.join("export.png"), b"user-image").unwrap();

        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.bin"), b"keep").unwrap();

        let new_with_link = layout.base.join(".Demo-new-keeplink");
        fs::create_dir_all(&new_with_link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.bin"), new_with_link.join("link.bin"))
            .unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(new_with_link.join("junc"))
                .arg(&outside)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }

        let new_clean = layout.base.join(".Demo-new-clean");
        fs::create_dir_all(&new_clean).unwrap();
        fs::write(new_clean.join("Demo.exe"), b"tmp").unwrap();
        write_install_manifest(&new_clean).unwrap();

        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        assert!(new_with_doc.join("export.png").is_file());
        assert!(new_with_link.exists());
        assert_eq!(fs::read(outside.join("secret.bin")).unwrap(), b"keep");
        assert!(!new_clean.exists());
    }

    #[test]
    fn pure_rust_sha256_matches_nist_vectors() {
        let hash = |data: &[u8]| {
            let mut h = Sha256::new();
            h.update(data);
            encode_hex(&h.finalize())
        };
        assert_eq!(
            hash(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Multi-chunk streaming produces identical digest to one-shot.
        let big: Vec<u8> = (0..10_000u32)
            .map(|i| (i.wrapping_mul(37) & 0xff) as u8)
            .collect();
        let mut streamed = Sha256::new();
        for chunk in big.chunks(137) {
            streamed.update(chunk);
        }
        assert_eq!(encode_hex(&streamed.finalize()), hash(&big));
    }

    #[test]
    fn image_exports_trigger_rollback_on_install_and_remove() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();

        let exports = [
            layout.dir().join("diagram.png"),
            layout.dir().join("scan.JPG"),
            layout.dir().join("photo.jpeg"),
            layout.dir().join("page.webp"),
        ];
        for p in &exports {
            fs::write(p, b"exported-image").unwrap();
        }
        match scan_install_dir_safety(&layout.dir()) {
            InstallDirSafety::ContainsUserFiles(found) => {
                assert_eq!(found.len(), 4, "{found:?}");
                for p in &exports {
                    assert!(found.contains(p), "missing {} in {found:?}", p.display());
                }
            }
            other => panic!("expected ContainsUserFiles, got {other:?}"),
        }

        // Update goes through and carries all 4 exported images into the new version's folder!
        install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        for p in &exports {
            assert_eq!(fs::read(p).unwrap(), b"exported-image");
        }

        // Uninstall removes our own files while preserving all 4 exported images and listing them!
        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("kept images must be reported");
        assert!(!layout.exe().exists());
        for fname in ["diagram.png", "scan.JPG", "photo.jpeg", "page.webp"] {
            assert!(notice.contains(fname), "{notice} missing {fname}");
        }
        let kept_dir = layout.base.join(
            names(&layout.base)
                .into_iter()
                .find(|n| n.starts_with(".Demo-kept-"))
                .unwrap(),
        );
        for fname in ["diagram.png", "scan.JPG", "photo.jpeg", "page.webp"] {
            assert_eq!(fs::read(kept_dir.join(fname)).unwrap(), b"exported-image");
        }
    }

    #[test]
    fn manifest_allows_unchanged_extra_files_and_blocks_user_edits() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());

        // 1. Fresh install with NOTICE.txt and README.md.
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("uninstall.exe", b"u"),
                ("NOTICE.txt", b"License notice v1"),
                ("README.md", b"# Demo\n"),
            ]),
        )
        .unwrap();
        assert!(layout.dir().join(INSTALL_MANIFEST).is_file());
        assert_eq!(
            scan_install_dir_safety(&layout.dir()),
            InstallDirSafety::Clean
        );

        // 2. Update succeeds cleanly when NOTICE.txt and README.md are unmodified.
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v2"),
                ("uninstall.exe", b"u"),
                ("NOTICE.txt", b"License notice v2"),
                ("README.md", b"# Demo v2\n"),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(
            fs::read(layout.dir().join("NOTICE.txt")).unwrap(),
            b"License notice v2"
        );

        // 3. Editing NOTICE.txt: update goes through, carries the edited file
        //    to `NOTICE (kept).txt` beside the new shipped `NOTICE.txt`, and
        //    uninstall removes our own files while keeping the user's file!
        fs::write(layout.dir().join("NOTICE.txt"), b"User edited notice").unwrap();
        install(
            &layout,
            &payload(&[("Demo.exe", b"v3"), ("NOTICE.txt", b"License notice v3")]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v3");
        assert_eq!(
            fs::read(layout.dir().join("NOTICE.txt")).unwrap(),
            b"License notice v3"
        );
        assert_eq!(
            fs::read(layout.dir().join("NOTICE (kept).txt")).unwrap(),
            b"User edited notice"
        );

        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("edited NOTICE (kept).txt must be reported");
        assert!(!layout.exe().exists());
        assert!(notice.contains("NOTICE (kept).txt"), "{notice}");
        let kept_dir = layout.base.join(
            names(&layout.base)
                .into_iter()
                .find(|n| n.starts_with(".Demo-kept-"))
                .unwrap(),
        );
        assert_eq!(
            fs::read(kept_dir.join("NOTICE (kept).txt")).unwrap(),
            b"User edited notice"
        );
    }

    #[test]
    fn remove_verified_install_dir_preserves_concurrent_files_and_edits() {
        let temp = tempfile::tempdir().unwrap();
        let aside = temp.path().join(".Demo-old-raced");
        fs::create_dir_all(aside.join("sub")).unwrap();
        fs::write(aside.join("Demo.exe"), b"bin").unwrap();
        fs::write(aside.join("sub").join("res.dat"), b"dat").unwrap();
        write_install_manifest(&aside).unwrap();

        let new_doc = aside.join("sub").join("created-mid-delete.docx");
        let new_png = aside.join("created-mid-delete.png");
        fs::write(&new_doc, b"precious-doc").unwrap();
        fs::write(&new_png, b"precious-png").unwrap();
        let policy = OwnedTreePolicy {
            require_manifest: true,
            ..OwnedTreePolicy::default()
        };
        let out = remove_owned_tree(&aside, &policy).unwrap();
        assert!(
            !out.kept.is_empty(),
            "owned_tree must report preserved unknown files"
        );
        assert_eq!(fs::read(&new_doc).unwrap(), b"precious-doc");
        assert_eq!(fs::read(&new_png).unwrap(), b"precious-png");

        // Also verify editing a manifest-tracked NOTICE.txt keeps it and keeps
        // the manifest intact (N1).
        let aside2 = temp.path().join(".Demo-old-edited");
        fs::create_dir_all(&aside2).unwrap();
        fs::write(aside2.join("Demo.exe"), b"bin").unwrap();
        let notice = aside2.join("NOTICE.txt");
        fs::write(&notice, b"original-notice").unwrap();
        write_install_manifest(&aside2).unwrap();
        fs::write(&notice, b"user-edited-during-cleanup").unwrap();

        let out2 = remove_owned_tree(&aside2, &policy).unwrap();
        assert!(
            out2.kept.iter().any(|p| p.ends_with("NOTICE.txt")),
            "edited NOTICE.txt must be kept: {:?}",
            out2.kept
        );
        assert_eq!(fs::read(&notice).unwrap(), b"user-edited-during-cleanup");
        assert!(
            aside2.join(INSTALL_MANIFEST).is_file(),
            "N1: manifest must remain when edited file stays"
        );
    }

    #[test]
    fn unsafe_scan_rollback_failure_reports_recovery_path_and_preserves_aside() {
        // 1. Update rollback failure when swap fails AND putting aside back fails
        //    reports recovery path and preserves aside + user file on disk.
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        fs::write(layout.dir().join("report.docx"), b"keep-me").unwrap();

        let ops = Faulty(|step: &str, dir: &Path| {
            (step == "rename" && (scratch(dir, "new") || scratch(dir, "old"))).then(broken)
        });
        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("could not be put back"), "{msg}");
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".Demo-old-"), "{left:?}");
        assert!(msg.contains(&left[0]), "{msg}");
        assert_eq!(
            fs::read(layout.base.join(&left[0]).join("report.docx")).unwrap(),
            b"keep-me"
        );

        // 2. Uninstall failure when moving aside -> removing fails AND rollback fails
        //    reports recovery path and preserves aside intact.
        let temp2 = tempfile::tempdir().unwrap();
        let layout2 = layout_at(temp2.path());
        install(&layout2, &payload(&[("Demo.exe", b"one")])).unwrap();
        fs::write(layout2.dir().join("slide.png"), b"keep-png").unwrap();

        let ops2 =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "old")).then(broken));
        let err2 = remove_with(&layout2, None, &ops2).unwrap_err();
        let msg2 = err2.to_string();
        assert!(msg2.contains("What is left is in"), "{msg2}");
        let left2 = names(&layout2.base);
        assert_eq!(left2.len(), 1, "{left2:?}");
        assert!(left2[0].starts_with(".Demo-old-"), "{left2:?}");
        assert!(msg2.contains(&left2[0]), "{msg2}");
        assert_eq!(
            fs::read(layout2.base.join(&left2[0]).join("slide.png")).unwrap(),
            b"keep-png"
        );
    }

    fn layout_at(base: &Path) -> Layout {
        Layout {
            base: base.join("Programs"),
            app: "Demo".into(),
        }
    }

    #[test]
    fn root_symlink_with_trailing_separator_or_dot_and_special_entries_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("Demo.exe"), b"exe").unwrap();

        #[cfg(unix)]
        {
            let link = temp.path().join("root-link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            for variant in [
                link.clone(),
                PathBuf::from(format!("{}/", link.display())),
                PathBuf::from(format!("{}/.", link.display())),
            ] {
                assert!(
                    matches!(
                        scan_install_dir_safety(&variant),
                        InstallDirSafety::Incomplete(ref msg)
                            if msg.contains("symlink found in install directory")
                    ),
                    "expected Incomplete for {}",
                    variant.display()
                );
            }

            // FIFO special file -> Incomplete (skip gracefully if `mkfifo` binary unavailable).
            let fifo_dir = temp.path().join("fifo-dir");
            fs::create_dir_all(&fifo_dir).unwrap();
            let fifo = fifo_dir.join("named.pipe");
            match std::process::Command::new("mkfifo").arg(&fifo).status() {
                Ok(status) if status.success() => {
                    assert!(matches!(
                        scan_install_dir_safety(&fifo_dir),
                        InstallDirSafety::Incomplete(ref msg) if msg.contains("non-regular entry")
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => panic!("unexpected mkfifo result: {other:?}"),
            }
        }

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad_dir = temp.path().join("non-utf8-ext");
            fs::create_dir_all(&bad_dir).unwrap();
            fs::write(bad_dir.join(OsStr::from_bytes(b"file.\xff\xfe")), b"x").unwrap();
            assert!(matches!(
                scan_install_dir_safety(&bad_dir),
                InstallDirSafety::Incomplete(ref msg) if msg.contains("non-UTF-8 extension")
            ));
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let junc = temp.path().join("root-junc");
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&junc)
                .arg(&target)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            for variant in [
                junc.clone(),
                PathBuf::from(format!("{}\\", junc.display())),
                PathBuf::from(format!("{}\\.", junc.display())),
            ] {
                assert!(
                    matches!(
                        scan_install_dir_safety(&variant),
                        InstallDirSafety::Incomplete(ref msg)
                            if msg.contains("symlink found in install directory")
                    ),
                    "expected Incomplete for {}",
                    variant.display()
                );
            }
        }
    }

    #[test]
    fn manifest_verifies_non_document_files_like_settings_json() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());

        // 1. Fresh install with shipped `settings.json` scans Clean.
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("uninstall.exe", b"u"),
                ("settings.json", br#"{"theme":"light"}"#),
            ]),
        )
        .unwrap();
        assert_eq!(
            scan_install_dir_safety(&layout.dir()),
            InstallDirSafety::Clean
        );

        // 2. Updating while `settings.json` is unmodified succeeds cleanly.
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v2"),
                ("uninstall.exe", b"u"),
                ("settings.json", br#"{"theme":"dark"}"#),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(
            fs::read(layout.dir().join("settings.json")).unwrap(),
            br#"{"theme":"dark"}"#
        );

        // 3. Editing `settings.json`: update goes through, carries the user's
        //    edited file to `settings (kept).json` beside the new shipped copy,
        //    and uninstall removes our own files while keeping the user's copy!
        fs::write(
            layout.dir().join("settings.json"),
            br#"{"theme":"user-edited"}"#,
        )
        .unwrap();
        assert!(matches!(
            scan_install_dir_safety(&layout.dir()),
            InstallDirSafety::ContainsUserFiles(ref files)
                if files == &[layout.dir().join("settings.json")]
        ));
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v3"),
                ("settings.json", br#"{"theme":"system"}"#),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v3");
        assert_eq!(
            fs::read(layout.dir().join("settings.json")).unwrap(),
            br#"{"theme":"system"}"#
        );
        assert_eq!(
            fs::read(layout.dir().join("settings (kept).json")).unwrap(),
            br#"{"theme":"user-edited"}"#
        );

        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("edited settings (kept).json must be reported");
        assert!(!layout.exe().exists());
        assert!(notice.contains("settings (kept).json"), "{notice}");
        let kept_dir = layout.base.join(
            names(&layout.base)
                .into_iter()
                .find(|n| n.starts_with(".Demo-kept-"))
                .unwrap(),
        );
        assert_eq!(
            fs::read(kept_dir.join("settings (kept).json")).unwrap(),
            br#"{"theme":"user-edited"}"#
        );
    }

    #[test]
    fn remove_verified_install_dir_revalidates_before_every_unlink_retry() {
        let temp = tempfile::tempdir().unwrap();
        let aside = temp.path().join(".Demo-old-retry");
        fs::create_dir_all(&aside).unwrap();
        let settings = aside.join("settings.json");
        fs::write(aside.join("Demo.exe"), b"bin").unwrap();
        fs::write(&settings, br#"{"v":1}"#).unwrap();
        write_install_manifest(&aside).unwrap();

        // Modify tracked settings.json before G1 cleanup -> kept untouched.
        fs::write(&settings, br#"{"v":"user-edited-between-retries"}"#).unwrap();
        let policy = OwnedTreePolicy {
            require_manifest: true,
            ..OwnedTreePolicy::default()
        };
        let out = remove_owned_tree(&aside, &policy).unwrap();
        assert!(out.kept.iter().any(|p| p.ends_with("settings.json")));
        assert_eq!(
            fs::read(&settings).unwrap(),
            br#"{"v":"user-edited-between-retries"}"#
        );

        // Second case: file is replaced with a symlink/junction -> G1 keeps it
        // untouched and never follows it to target_dir.
        let aside2 = temp.path().join(".Demo-old-retry-link");
        fs::create_dir_all(&aside2).unwrap();
        let target_dir = temp.path().join("retry-outside");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("secret.bin"), b"keep").unwrap();
        let swapped = aside2.join("swapped.bin");
        fs::write(&swapped, b"orig").unwrap();
        write_install_manifest(&aside2).unwrap();

        fs::remove_file(&swapped).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target_dir.join("secret.bin"), &swapped).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let out_cmd = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&swapped)
                .arg(&target_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(out_cmd.status.success(), "{out_cmd:?}");
        }
        let out2 = remove_owned_tree(&aside2, &policy).unwrap();
        assert!(out2.kept.iter().any(|p| p.ends_with("swapped.bin")));
        assert!(fs::symlink_metadata(&swapped).is_ok());
        assert_eq!(fs::read(target_dir.join("secret.bin")).unwrap(), b"keep");
    }

    #[test]
    fn verified_temp_dir_cleans_safe_files_and_preserves_user_docs_on_drop() {
        let parent = tempfile::tempdir().unwrap();

        let clean_path = {
            let guard = VerifiedTempDir::new_in(parent.path(), ".Demo-new-", &Real).unwrap();
            let p = guard.path().to_path_buf();
            fs::write(p.join("Demo.exe"), b"bin").unwrap();
            write_install_manifest(&p).unwrap();
            p
        };
        assert!(!clean_path.exists());

        let user_doc;
        let guarded_path = {
            let guard = VerifiedTempDir::new_in(parent.path(), ".Demo-new-", &Real).unwrap();
            let p = guard.path().to_path_buf();
            user_doc = p.join("precious.docx");
            fs::write(&user_doc, b"keep-me").unwrap();
            p
        };
        assert!(guarded_path.exists());
        assert_eq!(fs::read(&user_doc).unwrap(), b"keep-me");
        fs::remove_file(&user_doc).unwrap();
        fs::remove_dir(&guarded_path).unwrap();

        let promoted = {
            let guard = VerifiedTempDir::new_in(parent.path(), ".Demo-new-", &Real).unwrap();
            fs::write(guard.path().join("Demo.exe"), b"promoted").unwrap();
            guard.into_path()
        };
        assert_eq!(fs::read(promoted.join("Demo.exe")).unwrap(), b"promoted");
    }

    #[test]
    fn staged_payload_exceeding_limits_fails_before_touching_install_dir() {
        use std::cell::Cell;

        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("uninstall.exe", b"u")]),
        )
        .unwrap();

        // Track whether `install_dir` is ever touched by a rename.
        let install_dir_renamed = Cell::new(false);
        let ops = Faulty(|step: &str, dir: &Path| {
            if step == "rename" && dir == layout.dir() {
                install_dir_renamed.set(true);
            }
            None
        });

        // 1. Exceeding default scan depth (> MAX_SCAN_DEPTH = 16).
        let mut deep_rel = String::new();
        for i in 0..=MAX_SCAN_DEPTH {
            deep_rel.push_str(&format!("d{i}/"));
        }
        deep_rel.push_str("deep.bin");
        let deep_payload = payload(&[("Demo.exe", b"two"), (&deep_rel, b"x")]);
        let err = install_with(&layout, &deep_payload, &ops).unwrap_err();
        assert!(err.to_string().contains("depth"), "{err}");
        assert!(
            !install_dir_renamed.get(),
            "install_dir must never be renamed when staging fails"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");

        // 2. Exceeding entry limit fails before touching `install_dir`.
        let many_payload = payload(&[
            ("Demo.exe", b"two"),
            ("a.bin", b"a"),
            ("b.bin", b"b"),
            ("c.bin", b"c"),
        ]);
        let err = install_with_limits(
            &layout,
            &many_payload,
            &ops,
            ScanLimits {
                max_depth: MAX_SCAN_DEPTH,
                max_entries: 4, // 4 files + .maktab-manifest = 5 > 4
                max_manifest_bytes: MAX_INSTALL_MANIFEST_BYTES,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("entry limit"), "{err}");
        assert!(
            !install_dir_renamed.get(),
            "install_dir must never be renamed when staging fails"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");

        // 3. Exceeding manifest byte limit fails before touching `install_dir`.
        let err = install_with_limits(
            &layout,
            &many_payload,
            &ops,
            ScanLimits {
                max_depth: MAX_SCAN_DEPTH,
                max_entries: MAX_SCAN_ENTRIES,
                max_manifest_bytes: 64,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("maximum size"), "{err}");
        assert!(
            !install_dir_renamed.get(),
            "install_dir must never be renamed when staging fails"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
    }

    #[test]
    fn manifest_listed_file_replaced_by_directory_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"one"), ("settings.json", b"{\"v\":1}")]),
        )
        .unwrap();
        let settings = layout.dir().join("settings.json");
        fs::remove_file(&settings).unwrap();
        fs::create_dir_all(&settings).unwrap();
        fs::write(settings.join("custom.bin"), b"keep-me").unwrap();

        assert!(matches!(
            scan_install_dir_safety(&layout.dir()),
            InstallDirSafety::Incomplete(ref msg) if msg.contains("replaced by directory")
        ));
        // Update goes through and carries the user's directory over beside the
        // new version's shipped file (never deleting `custom.bin`!).
        install(
            &layout,
            &payload(&[("Demo.exe", b"two"), ("settings.json", b"{\"v\":2}")]),
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"two");
        assert_eq!(fs::read(&settings).unwrap(), b"{\"v\":2}");
        assert_eq!(
            fs::read(layout.dir().join("settings (kept).json/custom.bin")).unwrap(),
            b"keep-me"
        );
    }

    #[test]
    fn presentation_slideshow_and_template_extensions_trigger_rollback() {
        for ext in [
            "ppsx", "pps", "potx", "otp", "odg", "fodg", "mxfile", "xml", "zip", "json", "db",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let layout = layout(temp.path());
            install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
            let user_file = layout.dir().join(format!("deck.{ext}"));
            fs::write(&user_file, b"keep-deck").unwrap();

            assert!(matches!(
                scan_install_dir_safety(&layout.dir()),
                InstallDirSafety::ContainsUserFiles(ref found) if found == &vec![user_file.clone()]
            ));
            // Update carries the personal file to the same path in v2!
            install(&layout, &payload(&[("Demo.exe", b"two")])).unwrap();
            assert_eq!(fs::read(&user_file).unwrap(), b"keep-deck");
            assert_eq!(fs::read(layout.exe()).unwrap(), b"two");

            // Uninstall removes our own files, keeps the personal file, and lists it!
            let notice = remove_with(&layout, None, &Real)
                .unwrap()
                .expect("kept personal file must be reported");
            assert!(!layout.exe().exists());
            assert!(notice.contains(&format!("deck.{ext}")), "{ext}: {notice}");
            let kept_dir = layout.base.join(
                names(&layout.base)
                    .into_iter()
                    .find(|n| n.starts_with(".Demo-kept-"))
                    .unwrap(),
            );
            assert_eq!(
                fs::read(kept_dir.join(format!("deck.{ext}"))).unwrap(),
                b"keep-deck"
            );
        }
    }

    #[test]
    fn interrupted_update_recovers_backup_when_rerun_with_broken_payload() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"working-v1")])).unwrap();
        // Simulate crash between `set_aside` and final rename: `<App>` is missing,
        // `.<App>-old-crash1` holds the sole surviving copy.
        let backup = layout.base.join(".Demo-old-crash1");
        fs::rename(layout.dir(), &backup).unwrap();
        assert!(!layout.dir().exists());

        // Re-running with a broken (corrupt gzip) payload must recover the old app
        // first and leave it back at `<base>\<App>` and startable.
        let err = install(&layout, b"not-a-valid-gzip-archive").unwrap_err();
        assert!(err.to_string().contains("Unable to unpack"), "{err}");
        assert!(layout.exe().is_file(), "old app must be restored");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"working-v1");
        assert!(!backup.exists(), "restored backup moved back to app folder");
    }

    #[test]
    fn interrupted_update_recovers_backup_and_upgrades_with_good_payload() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"working-v1")])).unwrap();
        let backup = layout.base.join(".Demo-old-crash2");
        fs::rename(layout.dir(), &backup).unwrap();

        install(&layout, &payload(&[("Demo.exe", b"working-v2")])).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"working-v2");
        assert!(
            layout.old_backups().is_empty(),
            "old backup cleaned only after v2 is in place"
        );
    }

    #[test]
    fn interrupted_update_keeps_both_backups_when_two_exist() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        // Stage first backup outside `base` while installing v2 so both
        // verified backups exist simultaneously when `Demo` is missing.
        let staging = temp.path().join("tmp-b1");
        fs::rename(layout.dir(), &staging).unwrap();
        install(&layout, &payload(&[("Demo.exe", b"v2")])).unwrap();
        let backup1 = layout.base.join(".Demo-old-first");
        let backup2 = layout.base.join(".Demo-old-second");
        fs::rename(&staging, &backup1).unwrap();
        fs::rename(layout.dir(), &backup2).unwrap();
        assert!(!layout.dir().exists());

        // Broken payload: neither backup is chosen or deleted.
        assert!(install(&layout, b"broken").is_err());
        assert!(!layout.dir().exists());
        assert_eq!(fs::read(backup1.join("Demo.exe")).unwrap(), b"v1");
        assert_eq!(fs::read(backup2.join("Demo.exe")).unwrap(), b"v2");

        // Good payload: installs v3 cleanly, then tidies old verified backups
        // only once v3 is safely in place.
        install(&layout, &payload(&[("Demo.exe", b"v3")])).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v3");
    }

    #[test]
    fn interrupted_update_keeps_doubtful_backup_without_manifest_or_with_user_file() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        fs::write(layout.dir().join("notes.docx"), b"user-doc").unwrap();
        let backup = layout.base.join(".Demo-old-doubtful");
        fs::rename(layout.dir(), &backup).unwrap();

        assert!(install(&layout, b"broken").is_err());
        assert!(!layout.dir().exists());
        assert_eq!(fs::read(backup.join("notes.docx")).unwrap(), b"user-doc");
    }

    #[test]
    fn failed_remove_does_not_tidy_backups_before_app_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        // Put a clean manifested old backup beside it: a failed removal must NOT tidy it.
        let backup = layout.base.join(".Demo-old-beside");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("Demo.exe"), b"old").unwrap();
        write_install_manifest(&backup).unwrap();

        let fail_move =
            Faulty(|step: &str, dir: &Path| (step == "rename" && dir == layout.dir()).then(broken));
        assert!(remove_with(&layout, None, &fail_move).is_err());
        assert!(
            backup.join("Demo.exe").is_file(),
            "failed remove must not tidy leftovers before removing the app"
        );
    }

    #[test]
    fn concurrent_setup_for_same_app_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let held = layout.acquire_setup_lock().unwrap();

        let err = install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");

        let rm_err = remove(&layout, None).unwrap_err();
        assert!(rm_err.to_string().contains("already running"), "{rm_err}");

        drop(held);
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v1");
    }

    #[test]
    fn x1_half_removed_backup_with_only_uninstall_or_missing_manifest_file_is_not_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("uninstall.exe", b"u"),
                ("helper.dll", b"h"),
            ]),
        )
        .unwrap();

        // Case A: half-removed backup that only has uninstall.exe left (Demo.exe deleted).
        let backup_a = layout.base.join(".Demo-old-halfA");
        fs::rename(layout.dir(), &backup_a).unwrap();
        fs::remove_file(backup_a.join("Demo.exe")).unwrap();
        assert!(
            !layout.backup_is_verified(&backup_a, ScanLimits::DEFAULT),
            "X1: backup missing <App>.exe must not pass backup_is_verified"
        );
        let _ = install(&layout, b"corrupt-tgz");
        assert!(
            !layout.dir().exists(),
            "X1: half-removed backup without <App>.exe must not be restored"
        );
        assert!(backup_a.exists());
        fs::remove_dir_all(&backup_a).unwrap();

        // Case B: backup has Demo.exe, but a manifest-listed file (helper.dll) is missing.
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("uninstall.exe", b"u"),
                ("helper.dll", b"h"),
            ]),
        )
        .unwrap();
        let backup_b = layout.base.join(".Demo-old-halfB");
        fs::rename(layout.dir(), &backup_b).unwrap();
        fs::remove_file(backup_b.join("helper.dll")).unwrap();
        assert!(
            !layout.backup_is_verified(&backup_b, ScanLimits::DEFAULT),
            "X1: backup missing a manifest-listed file must not pass backup_is_verified"
        );
        let _ = install(&layout, b"corrupt-tgz");
        assert!(
            !layout.dir().exists(),
            "X1: incomplete backup missing helper.dll must not be restored"
        );
        assert!(backup_b.exists());
    }

    #[test]
    fn x2_unknown_archive_db_in_app_or_backup_is_never_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        // Unknown non-document file not listed in `.maktab-manifest`.
        let db = layout.dir().join("archive.db");
        fs::write(&db, b"sqlite-user-data").unwrap();

        // Update carries `archive.db` to the same relative place in v2!
        install(&layout, &payload(&[("Demo.exe", b"v2")])).unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(fs::read(&db).unwrap(), b"sqlite-user-data");

        // Uninstall removes our own files while keeping `archive.db` and listing it!
        let notice = remove_with(&layout, None, &Real)
            .unwrap()
            .expect("archive.db must be reported");
        assert!(!layout.exe().exists());
        assert!(notice.contains("archive.db"), "{notice}");
        let kept_dir = layout.base.join(
            names(&layout.base)
                .into_iter()
                .find(|n| n.starts_with(".Demo-kept-"))
                .unwrap(),
        );
        assert_eq!(
            fs::read(kept_dir.join("archive.db")).unwrap(),
            b"sqlite-user-data"
        );
    }

    #[test]
    fn x2_truly_missing_manifest_backup_is_kept_after_good_install() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let no_manifest = layout.base.join(".Demo-old-nomanifest");
        fs::create_dir_all(&no_manifest).unwrap();
        fs::write(no_manifest.join("Demo.exe"), b"legacy").unwrap();

        install(&layout, &payload(&[("Demo.exe", b"v2")])).unwrap();
        assert!(
            no_manifest.exists(),
            "X2: backup with no manifest must never be deleted after a good install"
        );
    }

    #[test]
    fn a_setup_waits_for_one_that_is_about_to_end() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let limit = Duration::from_secs(20);
        let held = layout.acquire_setup_lock().unwrap();
        let ending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        let mut said = Vec::new();
        let lock = layout
            .wait_for_setup_lock(limit, &CancelGate::new(), &mut |text, can_cancel| {
                said.push((text.to_owned(), can_cancel));
            })
            .unwrap();
        ending.join().unwrap();
        said.dedup();
        let waiting = "Waiting for another Demo setup to finish...";
        assert_eq!(said, [(waiting.to_owned(), true)]);
        // It does not end: the user can stop waiting, and the wait has a limit.
        let gate = CancelGate::new();
        let cancelled = layout.wait_for_setup_lock(limit, &gate, &mut |_, _| {
            gate.request_cancel();
        });
        assert!(matches!(cancelled, Err(Error::Cancelled)));
        let begin = Instant::now();
        let limit = Duration::from_millis(300);
        let err = layout
            .wait_for_setup_lock(limit, &CancelGate::new(), &mut |_, _| {})
            .err()
            .unwrap();
        assert!(err.to_string().contains("already running"), "{err}");
        assert!(begin.elapsed() >= limit);
        drop(lock);
    }

    #[cfg(windows)]
    #[test]
    fn an_install_waits_until_the_removed_app_folder_is_really_gone() {
        use crate::versioned::tests::{held_for_a_moment, remove_but_keep_the_name};
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        let release = held_for_a_moment(&layout.dir());
        remove_but_keep_the_name(&layout.dir());
        install(&layout, &payload(&[("Demo.exe", b"new")])).unwrap();
        release.join().unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"new");
    }

    #[test]
    fn x4_lock_file_stays_in_place_after_release() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let lock_a = layout.acquire_setup_lock().unwrap();
        let lock_path = layout.setup_lock_path();
        assert!(lock_path.is_file());
        drop(lock_a);
        assert!(
            lock_path.is_file(),
            "X4: lock file must stay in place after release to prevent A/B/C unlink race"
        );
        // B acquires the same lock file; C must be blocked (never creates a second unlinked inode).
        let lock_b = layout.acquire_setup_lock().unwrap();
        let err_c = layout
            .acquire_setup_lock()
            .err()
            .expect("C must be blocked");
        assert!(err_c.to_string().contains("already running"), "{err_c}");
        drop(lock_b);
        assert!(lock_path.is_file());
    }

    #[test]
    fn x2_two_backups_then_good_install_cleans_verified_and_keeps_doubtful_with_notice() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        let b1 = layout.base.join(".Demo-old-verified");
        fs::rename(layout.dir(), &b1).unwrap();

        // Second backup is doubtful because it contains an unmanifested archive.db.
        install(&layout, &payload(&[("Demo.exe", b"v2")])).unwrap();
        let b2 = layout.base.join(".Demo-old-doubtful");
        fs::rename(layout.dir(), &b2).unwrap();
        fs::write(b2.join("archive.db"), b"precious").unwrap();

        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        let notice = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v3")]),
            Some("0.3.0"),
            &gate,
            || {},
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v3");
        assert!(
            !b1.exists(),
            "X2: verified backup must be cleaned after good install"
        );
        assert!(
            b2.join("archive.db").is_file(),
            "X2: doubtful backup with archive.db must stay untouched"
        );
        let msg = notice.expect("X2: must report kept doubtful backup path to user");
        assert!(
            msg.contains(".Demo-old-doubtful"),
            "notice must mention kept backup path: {msg}"
        );
    }

    #[test]
    fn x2_older_v092_manifest_recovers_and_tidies_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let backup = layout.base.join(".Demo-old-v092");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("Demo.exe"), b"v092-exe").unwrap();
        fs::write(backup.join("uninstall.exe"), b"v092-uninst").unwrap();
        // Exact v0.9.2 manifest format: header `maktab-manifest-v1`, no `.maktab-version`.
        write_install_manifest(&backup).unwrap();
        assert!(
            !backup.join(INSTALL_VERSION_FILE).exists(),
            "v0.9.2 installs had no .maktab-version"
        );
        assert!(layout.backup_is_verified(&backup, ScanLimits::DEFAULT));

        // Broken payload recovers the v0.9.2 backup intact.
        assert!(install(&layout, b"broken").is_err());
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v092-exe");
        assert!(!backup.exists());

        // Good upgrade replaces and cleans the v0.9.2 backup with no doubtful notice.
        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        let notice = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v100")]),
            Some("1.0.0"),
            &gate,
            || {},
        )
        .unwrap();
        assert!(notice.is_none(), "unexpected notice: {notice:?}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v100");
    }

    #[test]
    fn x2_remove_with_missing_app_cleans_verified_backup_and_keeps_doubtful() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        let verified = layout.base.join(".Demo-old-good");
        fs::rename(layout.dir(), &verified).unwrap();
        let doubtful = layout.base.join(".Demo-old-nomanifest");
        fs::create_dir_all(&doubtful).unwrap();
        fs::write(doubtful.join("Demo.exe"), b"x").unwrap();

        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        let notice = remove_with_notice(&layout, &lock, None, &gate, || {}).unwrap();
        assert!(
            !verified.exists(),
            "X2: verified backup may be deleted on explicit remove when app folder is missing"
        );
        assert!(
            doubtful.join("Demo.exe").is_file(),
            "X2: doubtful backup with no manifest must stay on remove"
        );
        let msg = notice.expect("X2: remove must report kept doubtful backup");
        assert!(msg.contains(".Demo-old-nomanifest"), "{msg}");
    }

    #[test]
    fn x5_flat_install_and_remove_cancel_at_exact_commit_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();

        // 1. Cancel during unpack (already cancelled before entries).
        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let err = install_locked(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v2")]),
            Some("0.2.0"),
            false,
            &gate,
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {},
            || {},
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v1");

        // 2. Cancel RIGHT AT the commit boundary (after unpack + manifest + scan,
        //    immediately before `begin_commit` / `set_aside`).
        gate.reset();
        let mut committed = false;
        let err = install_locked(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v2")]),
            Some("0.2.0"),
            false,
            &gate,
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {
                assert!(gate.request_cancel());
            },
            || {
                committed = true;
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(!committed, "on_committing must not run when cancel wins");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v1");
        assert_eq!(names(&layout.base), ["Demo"]);

        // 3. Cancel AFTER commit begins loses the race and install completes.
        gate.reset();
        install_locked(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v2")]),
            Some("0.2.0"),
            false,
            &gate,
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {},
            || {
                assert!(
                    !gate.request_cancel(),
                    "cancel must fail once Committing began"
                );
            },
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");

        // 4. Cancel RIGHT AT the remove commit boundary leaves the app untouched.
        gate.reset();
        let err = remove_locked(
            &layout,
            &lock,
            None,
            false,
            &gate,
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {
                assert!(gate.request_cancel());
            },
            || {},
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
    }

    fn synthetic_pe_with_version(major: u16, minor: u16, patch: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 512];
        // DOS header MZ + e_lfanew = 0x80
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        // PE signature at 0x80, 1 section, OptionalHeader size 0
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        buf[0x94..0x96].copy_from_slice(&0u16.to_le_bytes());
        // Section header at 0x98: `.rsrc\0\0\0`, raw_size=128 at +16, raw_ptr=0x100 at +20
        let sec = 0x98;
        buf[sec..sec + 8].copy_from_slice(b".rsrc\0\0\0");
        buf[sec + 16..sec + 20].copy_from_slice(&128u32.to_le_bytes());
        buf[sec + 20..sec + 24].copy_from_slice(&0x100u32.to_le_bytes());
        // VS_FIXEDFILEINFO inside `.rsrc` at 0x110
        let v = 0x110;
        buf[v..v + 4].copy_from_slice(&0xFEEF_04BDu32.to_le_bytes());
        buf[v + 4..v + 8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        let ms = ((u32::from(major)) << 16) | u32::from(minor);
        let ls = (u32::from(patch)) << 16;
        buf[v + 8..v + 12].copy_from_slice(&ms.to_le_bytes());
        buf[v + 12..v + 16].copy_from_slice(&ls.to_le_bytes());
        buf
    }

    #[test]
    fn x8_flat_setup_records_version_refuses_downgrade_and_reads_pe_version() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();

        // 1. Install 0.2.0 records `.maktab-version` inside the manifest.
        install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v200")]),
            Some("0.2.0"),
            &gate,
            || {},
        )
        .unwrap();
        assert_eq!(
            installed_version(&layout),
            Some(semver::Version::new(0, 2, 0))
        );

        // 2. Trying to install older 0.1.9 is refused cleanly without touching 0.2.0.
        gate.reset();
        let err = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v190")]),
            Some("0.1.9"),
            &gate,
            || {},
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Downgrade { ref installed, ref incoming } if installed == "0.2.0" && incoming == "0.1.9"),
            "expected Downgrade error, got: {err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v200");

        // 3. No `.maktab-version`, but PE exe carries VS_FIXEDFILEINFO 0.3.1 ->
        //    reads version from exe and refuses downgrade to 0.2.0.
        fs::remove_dir_all(layout.dir()).unwrap();
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.exe(), synthetic_pe_with_version(0, 3, 1)).unwrap();
        write_install_manifest(&layout.dir()).unwrap();
        assert_eq!(
            installed_version(&layout),
            Some(semver::Version::new(0, 3, 1))
        );
        gate.reset();
        let pe_err = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v200")]),
            Some("0.2.0"),
            &gate,
            || {},
        )
        .unwrap_err();
        assert!(matches!(pe_err, Error::Downgrade { .. }), "{pe_err}");

        // 4. Unknown version (no `.maktab-version`, non-PE dummy exe) -> proceeds cleanly.
        fs::remove_dir_all(layout.dir()).unwrap();
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.exe(), b"unknown-binary").unwrap();
        write_install_manifest(&layout.dir()).unwrap();
        assert_eq!(installed_version(&layout), None);
        gate.reset();
        install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v200")]),
            Some("0.2.0"),
            &gate,
            || {},
        )
        .unwrap();
        assert_eq!(
            installed_version(&layout),
            Some(semver::Version::new(0, 2, 0))
        );
    }

    #[test]
    fn setup_lock_unlocks_on_drop_even_while_duplicate_descriptor_remains_open() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let first = layout.acquire_setup_lock().unwrap();
        // Hold a duplicate descriptor (simulating a forked child pre-exec on Unix)
        // across `SetupLock::drop`.
        let dup = first.file.try_clone().unwrap();
        drop(first);

        let second = layout
            .acquire_setup_lock()
            .expect("SetupLock::drop must unlock explicitly even while a duplicate fd is open");
        drop(second);
        drop(dup);
    }

    #[test]
    fn w9_fresh_aside_backup_preserves_unknown_archive_db_and_reports_it() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        // Simulate a pre-manifest v0.9.2 install containing an unknown user `archive.db`.
        fs::create_dir_all(layout.dir()).unwrap();
        fs::write(layout.exe(), b"v092-exe").unwrap();
        fs::write(layout.dir().join("uninstall.exe"), b"v092-uninst").unwrap();
        fs::write(layout.dir().join("archive.db"), b"precious-db").unwrap();

        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        let _notice = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v100-exe")]),
            Some("0.1.8"),
            &gate,
            || {},
        )
        .unwrap();
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v100-exe");
        assert_eq!(
            fs::read(layout.dir().join("archive.db")).unwrap(),
            b"precious-db",
            "W9: unknown archive.db must carry over right into the updated app folder"
        );
    }

    #[test]
    fn unattended_update_from_every_released_suite_app_succeeds_without_version_file() {
        // Every currently released flat suite app shipped WITHOUT `.maktab-version`:
        // Nosos 0.1.7, Jadawel 0.1.8, Wathaeq 0.1.7, Rosoom 0.1.5, Shara2e7 0.1.7.
        // Prove updates go through when reading PE version or when unreadable,
        // and refuse downgrades when PE version is newer.
        let flat_cases = [
            ("Nosos", (0u16, 1u16, 7u16), "0.1.8", "0.1.6"),
            ("Jadawel", (0, 1, 8), "0.1.9", "0.1.7"),
            ("Wathaeq", (0, 1, 7), "0.1.8", "0.1.6"),
            ("Rosoom", (0, 1, 5), "0.1.6", "0.1.4"),
            ("Shara2e7", (0, 1, 7), "0.1.8", "0.1.6"),
        ];
        for (app, (maj, min, pat), next_ver, older_ver) in flat_cases {
            let temp = tempfile::tempdir().unwrap();
            let layout = Layout {
                base: temp.path().to_path_buf(),
                app: app.to_owned(),
            };
            let exe_name = format!("{app}.exe");
            // Case 1: Pre-manifest released install with PE version resource, no `.maktab-version`.
            fs::create_dir_all(layout.dir()).unwrap();
            fs::write(layout.exe(), synthetic_pe_with_version(maj, min, pat)).unwrap();
            fs::write(layout.dir().join("uninstall.exe"), b"old-u").unwrap();
            assert_eq!(
                installed_version(&layout),
                Some(semver::Version::new(
                    u64::from(maj),
                    u64::from(min),
                    u64::from(pat)
                )),
                "{app}: PE fallback must read released version"
            );
            let lock = layout.acquire_setup_lock().unwrap();
            let gate = CancelGate::new();
            // Downgrade must be refused via PE version!
            let down = install_with_notice(
                &layout,
                &lock,
                &payload(&[(&exe_name, b"older")]),
                Some(older_ver),
                &gate,
                || {},
            )
            .unwrap_err();
            assert!(
                matches!(down, Error::Downgrade { .. }),
                "{app}: downgrade from PE {maj}.{min}.{pat} to {older_ver} must fail, got {down}"
            );
            // Upgrade to next_ver must succeed!
            gate.reset();
            install_with_notice(
                &layout,
                &lock,
                &payload(&[(&exe_name, b"upgraded")]),
                Some(next_ver),
                &gate,
                || {},
            )
            .unwrap();
            assert_eq!(
                installed_version(&layout),
                Some(semver::Version::parse(next_ver).unwrap()),
                "{app}: unattended upgrade from {maj}.{min}.{pat} -> {next_ver} must succeed"
            );

            // Case 2: Unreadable exe (no PE version, no `.maktab-version`) -> proceeds!
            let temp2 = tempfile::tempdir().unwrap();
            let layout2 = Layout {
                base: temp2.path().to_path_buf(),
                app: app.to_owned(),
            };
            fs::create_dir_all(layout2.dir()).unwrap();
            fs::write(layout2.exe(), b"unreadable-exe-bytes").unwrap();
            assert_eq!(installed_version(&layout2), None);
            let lock2 = layout2.acquire_setup_lock().unwrap();
            let gate2 = CancelGate::new();
            install_with_notice(
                &layout2,
                &lock2,
                &payload(&[(&exe_name, b"upgraded-unknown")]),
                Some(next_ver),
                &gate2,
                || {},
            )
            .unwrap();
            assert_eq!(
                installed_version(&layout2),
                Some(semver::Version::parse(next_ver).unwrap()),
                "{app}: unreadable installed version must allow update to proceed"
            );
        }

        // Bareed 0.6.10 and 0.6.58 (versioned layout) -> 0.6.59 must both succeed!
        let paths = AppPaths::bareed();
        for start_ver in ["0.6.10", "0.6.58"] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("Programs/Bareed/current");
            let exe = paths.executable(&dir);
            let marker = paths.marker(&dir);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            fs::write(&exe, start_ver).unwrap();
            fs::write(&marker, start_ver).unwrap();

            // Build tar.gz payload for 0.6.59
            let stage = tempfile::tempdir().unwrap();
            let app_dir = stage.path().join("app");
            let next_exe = paths.executable(&app_dir);
            let next_marker = paths.marker(&app_dir);
            fs::create_dir_all(next_exe.parent().unwrap()).unwrap();
            fs::create_dir_all(next_marker.parent().unwrap()).unwrap();
            fs::write(&next_exe, "0.6.59").unwrap();
            fs::write(&next_marker, "0.6.59").unwrap();
            fs::write(app_dir.join("BareedUninstall.exe"), b"u-0.6.59").unwrap();
            let mut tgz = Vec::new();
            {
                let gz = flate2::write::GzEncoder::new(&mut tgz, flate2::Compression::fast());
                let mut tar = tar::Builder::new(gz);
                tar.append_dir_all("app", &app_dir).unwrap();
                tar.finish().unwrap();
            }
            let gate = CancelGate::new();
            crate::versioned::run_bounded_with_gate(
                &paths,
                &dir,
                &tgz,
                "app",
                "0.6.59",
                "BareedUninstall.exe",
                &gate,
                false,
                None,
                |_| None,
                |_, _| {},
            )
            .unwrap();
            assert_eq!(
                paths.managed_version(&dir).unwrap().to_string(),
                "0.6.59",
                "Bareed {start_ver} -> 0.6.59 unattended update must succeed"
            );
        }
    }

    #[test]
    fn n3_quiet_flat_uninstall_commits_before_parking_exe_and_recovers_on_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[("Demo.exe", b"v1"), ("uninstall.exe", b"u1")]),
        )
        .unwrap();

        // 1. Cancel before commit -> uninstall.exe MUST NOT be parked/moved!
        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        assert!(gate.request_cancel());
        let park_dest = temp.path().join("parked-cancel.exe");
        let err = remove_with_parked_exe_closing(
            &layout,
            &lock,
            false,
            park_dest.clone(),
            &gate,
            &mut |_, _| {},
            || {},
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(
            layout.uninstaller().is_file() && !park_dest.exists(),
            "N3: cancel before commit must never park uninstall.exe"
        );
        drop(lock);

        // 2. Rollback (e.g. moving `dir` aside fails) -> parked uninstall.exe is restored!
        let lock = layout.acquire_setup_lock().unwrap();
        let park_dest2 = temp.path().join("parked-rollback.exe");
        let fail_aside =
            Faulty(|step: &str, dir: &Path| (step == "rename" && dir == layout.dir()).then(broken));
        let err2 = remove_locked_inner(
            &layout,
            &lock,
            None,
            false,
            Some(park_dest2.clone()),
            None,
            &CancelGate::new(),
            &mut |_, _| {},
            &fail_aside,
            ScanLimits::DEFAULT,
            || {},
            || {},
        )
        .unwrap_err();
        assert!(err2.to_string().contains("injected failure"), "{err2}");
        assert!(
            layout.uninstaller().is_file() && !park_dest2.exists(),
            "N3: rollback must restore parked uninstall.exe into app dir"
        );
        drop(lock);

        // 3. Clean quiet removal parks exe after commit and removes app dir cleanly!
        let lock = layout.acquire_setup_lock().unwrap();
        let park_dest3 = temp.path().join("parked-ok.exe");
        let (_notice, parked) = remove_with_parked_exe_closing(
            &layout,
            &lock,
            false,
            park_dest3.clone(),
            &CancelGate::new(),
            &mut |_, _| {},
            || {},
        )
        .unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(parked, Some(park_dest3.clone()));
        assert!(park_dest3.is_file());
    }

    #[test]
    fn n4_interrupted_flat_uninstall_uses_removing_state_and_never_restores_broken_folder() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("helper.dll", b"h1"),
                ("uninstall.exe", b"u1"),
            ]),
        )
        .unwrap();

        // Record the exact op index where removal unlinks inside `.Demo-removing`
        // so we deterministically fail mid-delete AFTER entering `.Demo-removing`.
        let remove_op = {
            let probe_tmp = tempfile::tempdir().unwrap();
            let probe_layout = Layout {
                base: probe_tmp.path().to_path_buf(),
                app: "Demo".to_owned(),
            };
            install(
                &probe_layout,
                &payload(&[
                    ("Demo.exe", b"v1"),
                    ("helper.dll", b"h1"),
                    ("uninstall.exe", b"u1"),
                ]),
            )
            .unwrap();
            let probe_lock = probe_layout.acquire_setup_lock().unwrap();
            let probe_guard = maktab_kit::update::fs_ops::FaultGuard::install(
                Some(probe_tmp.path().to_path_buf()),
                maktab_kit::update::fs_ops::FaultMode::RecordOnly,
            );
            remove_locked(
                &probe_layout,
                &probe_lock,
                None,
                false,
                &CancelGate::new(),
                &mut |_, _| {},
                &Real,
                ScanLimits::DEFAULT,
                || {},
                || {},
            )
            .unwrap();
            let ops = probe_guard.ops();
            drop(probe_guard);
            ops.iter()
                .position(|(kind, p)| {
                    *kind == "remove_file" && p.to_string_lossy().contains(".Demo-removing")
                })
                .expect("expected remove_file inside .Demo-removing")
                + 2 // fail on the 2nd file unlink inside `.Demo-removing` so 1 file is already deleted
        };

        // Fail partway through removal AFTER at least one file inside `.Demo-removing`
        // has already been deleted!
        let lock = layout.acquire_setup_lock().unwrap();
        let guard = maktab_kit::update::fs_ops::FaultGuard::install(
            Some(temp.path().to_path_buf()),
            maktab_kit::update::fs_ops::FaultMode::ErrorAt(remove_op),
        );
        let res = remove_locked(
            &layout,
            &lock,
            None,
            false,
            &CancelGate::new(),
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {},
            || {},
        );
        drop(guard);
        drop(lock);
        assert!(res.is_err(), "injected mid-delete error must fail");
        assert!(
            !layout.dir().exists(),
            "N4: half-deleted folder must NEVER be renamed back to Demo as installed!"
        );
        assert!(
            layout.removing_dir().is_dir(),
            "N4: interrupted removal must remain in explicit .Demo-removing state"
        );

        // Next remove finishes the interrupted removal cleanly!
        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
        assert!(!layout.removing_dir().exists());
    }

    #[test]
    fn n6_flat_recovery_commits_gate_before_moving_backup_and_cancel_moves_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"v1")])).unwrap();
        let backup = layout.base.join(".Demo-old-interrupted");
        fs::rename(layout.dir(), &backup).unwrap();

        // Cancel wins right before recovery commit -> backup MUST NOT be moved!
        let lock = layout.acquire_setup_lock().unwrap();
        let gate = CancelGate::new();
        let committed = std::cell::Cell::new(false);
        let err = install_locked(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v2")]),
            Some("2.0.0"),
            false,
            &gate,
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {
                assert!(gate.request_cancel());
            },
            || committed.set(true),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(!committed.get());
        assert!(
            !layout.dir().exists() && backup.is_dir(),
            "N6: cancel before commit must NOT move backup into dir"
        );
    }

    #[test]
    fn n7_flat_sweep_errors_and_kept_folders_reported_in_notice() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        // Seed a leftover `.Demo-new-unknown` holding an unknown file (not in manifest).
        let stale = layout.base.join(".Demo-new-unknown");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("extra.dat"), b"keep-me").unwrap();

        let lock = layout.acquire_setup_lock().unwrap();
        let notice = install_with_notice(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v1")]),
            Some("1.0.0"),
            &CancelGate::new(),
            || {},
        )
        .unwrap()
        .expect("N7: kept .Demo-new-unknown folder must be reported in notice");
        assert!(notice.contains(".Demo-new-unknown"), "{notice}");
        assert_eq!(fs::read(stale.join("extra.dat")).unwrap(), b"keep-me");
    }

    #[test]
    fn layout_and_app_paths_agree_across_flat_and_versioned_on_every_os() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: temp.path().to_path_buf(),
            app: "Nosos".to_owned(),
        };
        let flat_paths = AppPaths::new("Nosos", InstallLayout::Flat);
        assert_eq!(layout.app_paths(), flat_paths);

        // 1. Flat Layout vs AppPaths (OsLayout::Windows) must agree on every path.
        let dir = layout.dir();
        assert_eq!(
            layout.exe(),
            flat_paths.executable_for(&dir, OsLayout::Windows)
        );
        assert_eq!(
            layout.marker(),
            flat_paths.marker_for(&dir, OsLayout::Windows)
        );
        assert_eq!(
            layout.manifest(),
            flat_paths.manifest_for(&dir, OsLayout::Windows)
        );
        assert_eq!(layout.setup_lock_path(), flat_paths.setup_lock_path(&dir));
        assert_eq!(layout.removing_dir(), flat_paths.removing_dir(&dir));
        for kind in ["old", "new", "kept", "stage"] {
            assert_eq!(layout.scratch(kind), flat_paths.scratch_prefix(kind));
        }

        // Verify installed_version agrees with AppPaths::read_disk_version_for on every host OS.
        fs::create_dir_all(&dir).unwrap();
        fs::write(layout.exe(), synthetic_pe_with_version(0, 1, 7)).unwrap();
        assert_eq!(
            installed_version(&layout),
            flat_paths.read_disk_version_for(&dir, OsLayout::Windows)
        );
        assert_eq!(
            installed_version(&layout),
            Some(semver::Version::new(0, 1, 7))
        );
        fs::write(layout.marker(), "0.2.4\n").unwrap();
        assert_eq!(
            installed_version(&layout),
            flat_paths.read_disk_version_for(&dir, OsLayout::Windows)
        );
        assert_eq!(
            installed_version(&layout),
            Some(semver::Version::new(0, 2, 4))
        );

        // 2. Explicitly exercise Windows, Linux, and macOS layouts for BOTH
        //    Flat and Versioned + OwnedTreePolicy::for_app_paths_on on every host OS!
        let versioned = AppPaths::bareed();
        for os in [OsLayout::Windows, OsLayout::Linux, OsLayout::Macos] {
            let tag = format!("{os:?}");
            let f_dir = temp.path().join(format!("p-flat-{tag}")).join("Nosos");
            let f_exe = flat_paths.executable_for(&f_dir, os);
            let f_marker = flat_paths.marker_for(&f_dir, os);
            fs::create_dir_all(f_exe.parent().unwrap()).unwrap();
            fs::write(&f_exe, b"exe").unwrap();
            fs::write(&f_marker, "1.2.3\n").unwrap();
            assert_eq!(
                flat_paths.read_disk_version_for(&f_dir, os),
                Some(semver::Version::new(1, 2, 3))
            );
            owned_tree::write_manifest(&f_dir, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            let f_pol =
                OwnedTreePolicy::for_app_paths_on(&flat_paths, os, "uninstall.exe", &[], false);
            let f_out = remove_owned_tree(&f_dir, &f_pol).unwrap();
            assert!(
                f_out.kept.is_empty() && !f_dir.exists(),
                "flat OwnedTreePolicy({os:?}) must cleanly remove owned files: {f_out:?}"
            );

            let v_dir = temp.path().join(format!("p-ver-{tag}")).join(match os {
                OsLayout::Macos => "Bareed.app",
                OsLayout::Windows | OsLayout::Linux => "current",
            });
            let v_exe = versioned.executable_for(&v_dir, os);
            let v_marker = versioned.marker_for(&v_dir, os);
            fs::create_dir_all(v_exe.parent().unwrap()).unwrap();
            fs::create_dir_all(v_marker.parent().unwrap()).unwrap();
            fs::write(&v_exe, b"bareed").unwrap();
            fs::write(&v_marker, "0.6.59\n").unwrap();
            assert_eq!(
                versioned.read_disk_version_for(&v_dir, os),
                Some(semver::Version::new(0, 6, 59))
            );
            owned_tree::write_manifest(&v_dir, owned_tree::DEFAULT_MAX_MANIFEST_BYTES).unwrap();
            let v_pol =
                OwnedTreePolicy::for_app_paths_on(&versioned, os, "BareedUninstall.exe", &[], true);
            let v_out = remove_owned_tree(&v_dir, &v_pol).unwrap();
            assert!(
                v_out.kept.is_empty() && !v_dir.exists(),
                "versioned OwnedTreePolicy({os:?}) must cleanly remove owned files: {v_out:?}"
            );
        }
    }

    #[test]
    fn mismatching_manifest_overrides_even_the_running_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = layout(tmp.path());
        fs::create_dir_all(layout.dir()).unwrap();
        let file = layout.uninstaller();
        fs::write(&file, b"original").unwrap();
        owned_tree::write_manifest(&layout.dir(), 1 << 20).unwrap();
        assert_eq!(
            proven_uninstaller(&layout, None),
            Some(owned_tree::sha256_bytes(b"original"))
        );
        fs::write(&file, b"replacement").unwrap();
        assert!(
            proven_uninstaller(&layout, Some(owned_tree::sha256_bytes(b"replacement"))).is_none()
        );
        let outcome = remove_owned_tree(
            &layout.dir(),
            &layout.owned_tree_policy(ScanLimits::DEFAULT, false),
        )
        .unwrap();
        assert!(outcome.kept.contains(&file));
        assert_eq!(fs::read(file).unwrap(), b"replacement");
    }

    #[test]
    fn q3_recovery_uninstaller_registered_before_park_and_reconciled() {
        use std::cell::RefCell;

        #[derive(Default)]
        struct MockReg {
            events: RefCell<Vec<String>>,
            current_uninstaller: RefCell<Option<PathBuf>>,
        }
        impl RegistrationStore for MockReg {
            fn register_app(&self, _dir: &Path, uninstaller: &Path) -> Result<(), String> {
                *self.current_uninstaller.borrow_mut() = Some(uninstaller.to_path_buf());
                self.events
                    .borrow_mut()
                    .push(format!("register:{}", uninstaller.display()));
                Ok(())
            }
            fn switch_uninstaller(&self, uninstaller: &Path) -> Result<(), String> {
                assert!(
                    uninstaller.is_file(),
                    "Q3: switched uninstaller must ALREADY exist on disk: {}",
                    uninstaller.display()
                );
                *self.current_uninstaller.borrow_mut() = Some(uninstaller.to_path_buf());
                self.events
                    .borrow_mut()
                    .push(format!("switch:{}", uninstaller.display()));
                Ok(())
            }
            fn unregister_app(&self) -> Result<Option<String>, String> {
                *self.current_uninstaller.borrow_mut() = None;
                self.events.borrow_mut().push("unregister".into());
                Ok(None)
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        let reg = MockReg::default();
        let lock = layout.acquire_setup_lock().unwrap();
        install_with_registration(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v1"), ("uninstall.exe", b"u1")]),
            Some("1.0.0"),
            false,
            &CancelGate::new(),
            &reg,
            &mut |_, _| {},
            || {},
        )
        .unwrap();
        assert_eq!(
            *reg.current_uninstaller.borrow(),
            Some(layout.uninstaller())
        );

        // Run quiet uninstall with recovery uninstaller; verify switch happens BEFORE removal
        // and recovery exe is cleaned up after unregister!
        let (notice, deferred) = remove_with_recovery_uninstaller(
            &layout,
            &lock,
            None,
            false,
            true,
            &CancelGate::new(),
            &reg,
            &mut |_, _| {},
            || {},
        )
        .unwrap();
        assert!(notice.is_none());
        assert!(deferred.is_empty());
        assert!(!layout.dir().exists());
        assert!(!layout.recovery_uninstaller().exists());
        assert!(!layout.parked_uninstaller().exists());
        assert_eq!(*reg.current_uninstaller.borrow(), None);
        let events = reg.events.borrow();
        let switch_idx = events
            .iter()
            .position(|e| e.starts_with("switch:") && e.contains(".Demo-uninstall-recovery.exe"))
            .expect("Q3: must switch registration to fixed recovery uninstaller before parking");
        let unreg_idx = events
            .iter()
            .position(|e| e == "unregister")
            .expect("Q3: must unregister after removal");
        assert!(switch_idx < unreg_idx);

        // Unproven siblings survive both registration and a subsequent removal.
        drop(events);
        fs::write(layout.recovery_uninstaller(), b"leftover-rec").unwrap();
        fs::write(layout.parked_uninstaller(), b"leftover-park").unwrap();
        install_with_registration(
            &layout,
            &lock,
            &payload(&[("Demo.exe", b"v2"), ("uninstall.exe", b"u2")]),
            Some("2.0.0"),
            false,
            &CancelGate::new(),
            &reg,
            &mut |_, _| {},
            || {},
        )
        .unwrap();
        remove_with_recovery_uninstaller(
            &layout,
            &lock,
            None,
            false,
            true,
            &CancelGate::new(),
            &reg,
            &mut |_, _| {},
            || {},
        )
        .unwrap();
        assert_eq!(
            fs::read(layout.recovery_uninstaller()).unwrap(),
            b"leftover-rec"
        );
        assert_eq!(
            fs::read(layout.parked_uninstaller()).unwrap(),
            b"leftover-park"
        );
        assert_eq!(*reg.current_uninstaller.borrow(), None);
    }

    #[test]
    fn n4_no_unlinking_when_move_into_removing_fails() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("helper.dll", b"h1"),
                ("uninstall.exe", b"u1"),
            ]),
        )
        .unwrap();

        // Fail specifically on the rename `aside -> .Demo-removing`!
        struct FailRemovingRename {
            removing: PathBuf,
        }
        impl Ops for FailRemovingRename {
            fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
                if to == self.removing {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "injected removing rename failure",
                    ));
                }
                Real.rename(from, to)
            }
            fn remove_owned_tree(
                &self,
                path: &Path,
                policy: &OwnedTreePolicy,
            ) -> Result<OwnedTreeOutcome, OwnedTreeError> {
                Real.remove_owned_tree(path, policy)
            }
            fn remove_file(&self, path: &Path, digest: [u8; 32]) -> io::Result<()> {
                Real.remove_file(path, digest)
            }
            fn remove_dir(&self, path: &Path) -> io::Result<()> {
                Real.remove_dir(path)
            }
        }

        let lock = layout.acquire_setup_lock().unwrap();
        let ops = FailRemovingRename {
            removing: layout.removing_dir(),
        };
        let err = remove_locked(
            &layout,
            &lock,
            None,
            false,
            &CancelGate::new(),
            &mut |_, _| {},
            &ops,
            ScanLimits::DEFAULT,
            || {},
            || {},
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(".Demo-removing")
                && err.to_string().contains("injected removing rename failure"),
            "{err}"
        );
        // ZERO files unlinked: `Demo` rolled back completely intact!
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v1");
        assert_eq!(fs::read(layout.dir().join("helper.dll")).unwrap(), b"h1");
        assert_eq!(fs::read(layout.uninstaller()).unwrap(), b"u1");
    }

    /// Regression suite ported directly from `released_tests.txt` (all cases
    /// that failed on released Maktab-Kit v0.9.3 / v0.9.4 for all five suite
    /// apps: Nosos, Jadawel, Shara2e7, Rosoom, Wathaeq).
    #[test]
    fn released_v094_suite_keeps_all_unlisted_files_empty_dirs_scratch_shortcuts_and_registry() {
        #[cfg(windows)]
        let _reg = maktab_kit::update::uninstall::registry::use_memory_registry();
        for name in ["Nosos", "Jadawel", "Shara2e7", "Rosoom", "Wathaeq"] {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().join("Programs");
            let l = Layout {
                base: base.clone(),
                app: name.into(),
            };

            // 1. Uninstall: unlisted files of ANY extension (.txt, .zip, .json,
            //    .db, .pdf), unrelated empty folders, unmanifested uninstall.exe,
            //    and modified uninstall.exe MUST ALL be kept, while our own
            //    files are removed and removal succeeds with kept paths listed!
            let cases: &[(&str, bool, bool, bool)] = &[
                // (entry_name, is_dir, write_manifest, pre_seed_in_manifest)
                ("personal.txt", false, true, false),
                ("personal.zip", false, true, false),
                ("personal.json", false, true, false),
                ("personal.db", false, true, false),
                ("personal.pdf", false, true, false),
                ("empty", true, true, false),
                ("uninstall.exe", false, false, false),
                ("uninstall.exe", false, true, true),
            ];
            for (idx, &(entry, is_dir, with_manifest, seed_before_manifest)) in
                cases.iter().enumerate()
            {
                let sub_base = temp.path().join(format!("{name}-case-{idx}"));
                let sub_layout = Layout {
                    base: sub_base.clone(),
                    app: name.into(),
                };
                fs::create_dir_all(sub_layout.dir()).unwrap();
                fs::write(sub_layout.exe(), b"app-exe").unwrap();
                let target = sub_layout.dir().join(entry);
                if seed_before_manifest {
                    fs::write(&target, b"original").unwrap();
                }
                if with_manifest {
                    write_install_manifest(&sub_layout.dir()).unwrap();
                }
                if is_dir {
                    fs::create_dir(&target).unwrap();
                } else {
                    fs::write(&target, b"replacement").unwrap();
                }

                // Update path: update ALWAYS goes through and carries the
                // unlisted/modified entry to the same relative place in the
                // new version's folder (never deleting it)!
                if with_manifest && !is_dir {
                    install(&sub_layout, &payload(&[(&format!("{name}.exe"), b"v2")]))
                        .unwrap_or_else(|e| {
                            panic!("{name} case {idx} ({entry}) update must succeed: {e}")
                        });
                    assert_eq!(fs::read(sub_layout.exe()).unwrap(), b"v2");
                    assert_eq!(
                        fs::read(&target).unwrap(),
                        b"replacement",
                        "{name} case {idx} ({entry}): personal file must carry over on update"
                    );
                }

                // Uninstall path: MUST SUCCEED, remove our own exe, keep the
                // entry untouched, and list it in the returned notice!
                let notice = remove_with(&sub_layout, None, &Real)
                    .unwrap_or_else(|e| {
                        panic!("{name} case {idx} ({entry}) uninstall must complete: {e}")
                    })
                    .unwrap_or_else(|| {
                        panic!("{name} case {idx} ({entry}) must report kept entry")
                    });
                assert!(
                    !sub_layout.exe().exists(),
                    "{name} case {idx}: own exe must be removed"
                );
                assert!(
                    notice.contains(entry),
                    "{name} case {idx} ({entry}): notice must list kept entry: {notice}"
                );
                let kept_dir = sub_base.join(
                    names(&sub_base)
                        .into_iter()
                        .find(|n| n.starts_with(&format!(".{name}-kept-")))
                        .expect("kept folder must exist"),
                );
                let preserved = kept_dir.join(entry);
                if is_dir {
                    assert!(
                        preserved.is_dir(),
                        "{name} case {idx}: unrelated empty folder must stay"
                    );
                } else {
                    assert_eq!(
                        fs::read(&preserved).unwrap(),
                        b"replacement",
                        "{name} case {idx} ({entry}): user file must be preserved"
                    );
                }
            }

            // 2. TOCTOU case (released_tests.txt n=8/9): file modified right
            //    before park/unlink via `park_verify_and_finalize` is restored!
            let toctou_dir = temp.path().join(format!("{name}-toctou"));
            fs::create_dir_all(&toctou_dir).unwrap();
            let u = toctou_dir.join("uninstall.exe");
            fs::write(&u, b"original-uninst").unwrap();
            write_install_manifest(&toctou_dir).unwrap();
            let expected =
                owned_tree::manifest_expected_digest(&toctou_dir, "uninstall.exe").unwrap();
            fs::write(&u, b"replacement").unwrap();
            let park_path = toctou_dir.join(".parked-test.tmp");
            let res = owned_tree::park_verify_and_finalize(
                &u,
                Some(expected),
                |_| true,
                |src| {
                    fs::rename(src, &park_path)?;
                    Ok(park_path.clone())
                },
                |_| {},
                |p| {
                    fs::remove_file(p).map_err(|e| (p.to_path_buf(), e))?;
                    Ok(None)
                },
            )
            .unwrap();
            assert_eq!(res, owned_tree::VerifiedParkRemove::Kept);
            assert_eq!(fs::read(&u).unwrap(), b"replacement");

            // 3. Scratch folder containing personal.zip MUST stay untouched on tidy!
            let scratch = base
                .join(format!(".{name}-old-personal"))
                .join("personal.zip");
            fs::create_dir_all(scratch.parent().unwrap()).unwrap();
            fs::write(&scratch, b"personal").unwrap();
            let (kept, _) = l.tidy_verified(&Real, ScanLimits::DEFAULT);
            assert_eq!(fs::read(&scratch).unwrap(), b"personal");
            assert!(
                kept.iter().any(|p| p == scratch.parent().unwrap()),
                "{name}: scratch folder with personal.zip must be reported in kept: {kept:?}"
            );

            // 4. Foreign Start menu shortcut targeting Other.exe with our icon -> KEPT!
            let link = temp.path().join(format!("{name}.lnk"));
            let mut lnk_bytes = vec![0u8; 76];
            lnk_bytes[0..4].copy_from_slice(&76u32.to_le_bytes());
            lnk_bytes[4..20].copy_from_slice(&[
                0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x46,
            ]);
            lnk_bytes[20..24].copy_from_slice(&0x0000_00C8u32.to_le_bytes());
            lnk_bytes[60..64].copy_from_slice(&1u32.to_le_bytes());
            for s in ["Other.exe", &l.exe().to_string_lossy()] {
                let units: Vec<u16> = s.encode_utf16().collect();
                lnk_bytes.extend_from_slice(&(units.len() as u16).to_le_bytes());
                lnk_bytes.extend(units.into_iter().flat_map(u16::to_le_bytes));
            }
            lnk_bytes.extend_from_slice(&[0; 4]);
            fs::write(&link, &lnk_bytes).unwrap();
            assert!(
                !maktab_kit::update::uninstall::shortcut_opens(&link, &l.exe()),
                "{name}: foreign shortcut with our icon must not match"
            );
            #[cfg(windows)]
            {
                assert!(
                    !crate::platform::remove_owned_shortcut(&link, &l.exe()).unwrap(),
                    "{name}: platform::remove_owned_shortcut must keep foreign shortcut"
                );
                assert!(link.is_file());
            }

            // 5. Foreign registry key (other install or foreign command in dir) -> KEPT!
            #[cfg(windows)]
            {
                let reg_parent = format!("Software\\MaktabTest-Rel-{name}\\Uninstall");
                maktab_kit::update::uninstall::registry::write(
                    &reg_parent,
                    &format!("HamzaLabs.{name}"),
                    &[(
                        "UninstallString",
                        maktab_kit::update::uninstall::Value::Text(format!(
                            "\"{}\"",
                            l.dir().join("OtherApp.exe").display()
                        )),
                    )],
                )
                .unwrap();
                assert!(
                    !maktab_kit::update::uninstall::registry_entry_owned(
                        &reg_parent,
                        &format!("HamzaLabs.{name}"),
                        "Hamza Labs",
                        InstallLayout::Flat,
                        &l.dir(),
                    ),
                    "{name}: foreign UninstallString must not be treated as owned"
                );
            }
        }
    }

    /// Required update carry-over coverage:
    /// 1. Personal `.zip`, `.json`, `.db`, `.pdf`, nested folder, and empty folder
    ///    move to the exact same relative paths in the new version's folder.
    /// 2. Name collision with a new shipped file keeps the personal copy beside
    ///    it with a clear ` (kept)` suffix without overwriting the new file.
    /// 3. Two updates in a row (`v1 -> v2 -> v3`) preserve all personal files.
    /// 4. Rollback on swap failure restores every personal file at its original path.
    /// 5. A locked personal file that cannot be moved stays untouched in the old
    ///    backup folder, the backup folder stays, and the update still succeeds
    ///    with a report.
    #[test]
    fn repair_missing_executables_and_preserve_deep_folder() {
        let t = tempfile::tempdir().unwrap();
        let l = layout(t.path());
        let old = payload(&[("Demo.exe", b"old"), ("uninstall.exe", b"u")]);
        install(&l, &old).unwrap();
        fs::remove_file(l.exe()).unwrap();
        fs::remove_file(l.uninstaller()).unwrap();
        let deep = l.dir().join("p/".repeat(19));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("mine.pdf"), b"mine").unwrap();
        install(&l, &old).unwrap();
        assert_eq!(fs::read(l.exe()).unwrap(), b"old");
        assert_eq!(fs::read(deep.join("mine.pdf")).unwrap(), b"mine");
    }

    #[cfg(windows)]
    #[test]
    fn locked_document_stops_update_before_swap_and_retry_works() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = tempfile::tempdir().unwrap();
        let l = layout(t.path());
        install(&l, &payload(&[("Demo.exe", b"old")])).unwrap();
        let doc = l.dir().join("mine.pdf");
        fs::write(&doc, b"mine").unwrap();
        let lock = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&doc)
            .unwrap();
        let new = payload(&[("Demo.exe", b"new")]);
        assert!(matches!(install(&l,&new), Err(Error::FileInUse(p)) if p==doc));
        assert_eq!(fs::read(l.exe()).unwrap(), b"old");
        drop(lock);
        install(&l, &new).unwrap();
        assert_eq!(fs::read(l.exe()).unwrap(), b"new");
        assert_eq!(fs::read(doc).unwrap(), b"mine");
    }

    #[test]
    fn update_carries_over_personal_files_collisions_locked_two_updates_and_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(
            &layout,
            &payload(&[
                ("Demo.exe", b"v1"),
                ("uninstall.exe", b"u1"),
                ("README.md", b"shipped-v1"),
            ]),
        )
        .unwrap();

        // Seed personal .zip, .json, .db, .pdf, nested folder, empty folder, and
        // a modified shipped file (`README.md`) that will collide with v2!
        fs::write(layout.dir().join("archive.zip"), b"my-zip").unwrap();
        fs::write(layout.dir().join("config.json"), b"{\"mine\":1}").unwrap();
        fs::write(layout.dir().join("notes.db"), b"my-sqlite").unwrap();
        fs::write(layout.dir().join("invoice.pdf"), b"%PDF-mine").unwrap();
        fs::create_dir_all(layout.dir().join("projects/q4")).unwrap();
        fs::write(layout.dir().join("projects/q4/plan.pdf"), b"nested-pdf").unwrap();
        fs::create_dir_all(layout.dir().join("my-empty")).unwrap();
        fs::write(layout.dir().join("README.md"), b"my-edited-readme").unwrap();

        // 1. Rollback on swap failure restores v1 AND every personal file untouched!
        let fail_swap =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "new")).then(broken));
        let err = install_with(
            &layout,
            &payload(&[("Demo.exe", b"v2"), ("README.md", b"shipped-v2")]),
            &fail_swap,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("Unable to put the new version"),
            "{err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v1");
        assert_eq!(
            fs::read(layout.dir().join("archive.zip")).unwrap(),
            b"my-zip"
        );
        assert_eq!(
            fs::read(layout.dir().join("config.json")).unwrap(),
            b"{\"mine\":1}"
        );
        assert_eq!(
            fs::read(layout.dir().join("notes.db")).unwrap(),
            b"my-sqlite"
        );
        assert_eq!(
            fs::read(layout.dir().join("invoice.pdf")).unwrap(),
            b"%PDF-mine"
        );
        assert_eq!(
            fs::read(layout.dir().join("projects/q4/plan.pdf")).unwrap(),
            b"nested-pdf"
        );
        assert!(layout.dir().join("my-empty").is_dir());
        assert_eq!(
            fs::read(layout.dir().join("README.md")).unwrap(),
            b"my-edited-readme"
        );

        // 2. Update 1 (v1 -> v2): goes through, carries all personal files +
        //    nested/empty folders, and keeps colliding README.md as `README (kept).md`!
        let lock = layout.acquire_setup_lock().unwrap();
        let notice1 = install_locked(
            &layout,
            &lock,
            &payload(&[
                ("Demo.exe", b"v2"),
                ("uninstall.exe", b"u2"),
                ("README.md", b"shipped-v2"),
            ]),
            Some("2.0.0"),
            false,
            &CancelGate::new(),
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {},
            || {},
        )
        .unwrap();
        assert!(
            notice1
                .as_deref()
                .is_some_and(|n| n.contains("README (kept).md")),
            "the edited file must be reported at its new location: {notice1:?}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(
            fs::read(layout.dir().join("archive.zip")).unwrap(),
            b"my-zip"
        );
        assert_eq!(
            fs::read(layout.dir().join("config.json")).unwrap(),
            b"{\"mine\":1}"
        );
        assert_eq!(
            fs::read(layout.dir().join("notes.db")).unwrap(),
            b"my-sqlite"
        );
        assert_eq!(
            fs::read(layout.dir().join("invoice.pdf")).unwrap(),
            b"%PDF-mine"
        );
        assert_eq!(
            fs::read(layout.dir().join("projects/q4/plan.pdf")).unwrap(),
            b"nested-pdf"
        );
        assert!(layout.dir().join("my-empty").is_dir());
        assert_eq!(
            fs::read(layout.dir().join("README.md")).unwrap(),
            b"shipped-v2"
        );
        assert_eq!(
            fs::read(layout.dir().join("README (kept).md")).unwrap(),
            b"my-edited-readme"
        );
        assert_eq!(names(&layout.base), ["Demo"]);

        // 3. Update 2 (v2 -> v3): two updates in a row preserve EVERYTHING!
        let notice2 = install_locked(
            &layout,
            &lock,
            &payload(&[
                ("Demo.exe", b"v3"),
                ("uninstall.exe", b"u3"),
                ("README.md", b"shipped-v3"),
            ]),
            Some("3.0.0"),
            false,
            &CancelGate::new(),
            &mut |_, _| {},
            &Real,
            ScanLimits::DEFAULT,
            || {},
            || {},
        )
        .unwrap();
        assert!(
            notice2.is_none(),
            "second carry-over leaves no backup: {notice2:?}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v3");
        assert_eq!(
            fs::read(layout.dir().join("archive.zip")).unwrap(),
            b"my-zip"
        );
        assert_eq!(
            fs::read(layout.dir().join("config.json")).unwrap(),
            b"{\"mine\":1}"
        );
        assert_eq!(
            fs::read(layout.dir().join("notes.db")).unwrap(),
            b"my-sqlite"
        );
        assert_eq!(
            fs::read(layout.dir().join("invoice.pdf")).unwrap(),
            b"%PDF-mine"
        );
        assert_eq!(
            fs::read(layout.dir().join("projects/q4/plan.pdf")).unwrap(),
            b"nested-pdf"
        );
        assert!(layout.dir().join("my-empty").is_dir());
        assert_eq!(
            fs::read(layout.dir().join("README.md")).unwrap(),
            b"shipped-v3"
        );
        assert_eq!(
            fs::read(layout.dir().join("README (kept).md")).unwrap(),
            b"my-edited-readme"
        );
        assert_eq!(names(&layout.base), ["Demo"]);
        drop(lock);

        // 4. Locked personal file: if moving `locked.db` fails, unlocked files
        //    still carry over to `new_dir`, `locked.db` stays untouched in
        //    `old_dir`, and `old_dir` is kept and reported!
        {
            let tmp = tempfile::tempdir().unwrap();
            let old_dir = tmp.path().join(".Demo-old-locked");
            let new_dir = tmp.path().join("Demo");
            fs::create_dir_all(&old_dir).unwrap();
            fs::create_dir_all(&new_dir).unwrap();
            fs::write(old_dir.join("locked.db"), b"held-db").unwrap();
            fs::write(old_dir.join("unlocked.zip"), b"free-zip").unwrap();
            fs::write(new_dir.join("Demo.exe"), b"v2").unwrap();
            #[cfg(windows)]
            let _held = {
                use std::os::windows::fs::OpenOptionsExt;
                fs::File::options()
                    .read(true)
                    .share_mode(0)
                    .open(old_dir.join("locked.db"))
                    .unwrap()
            };
            #[cfg(not(windows))]
            let _fault = fs_ops::FaultGuard::install(
                Some(old_dir.join("locked.db")),
                fs_ops::FaultMode::ErrorKindAt(1, fs_ops::InjectedErrorKind::SharingViolation),
            );
            let carry = owned_tree::carry_over_unowned_entries(&old_dir, &new_dir);
            assert_eq!(fs::read(new_dir.join("unlocked.zip")).unwrap(), b"free-zip");
            assert!(
                carry.left_in_old.iter().any(|p| p.ends_with("locked.db")),
                "locked.db must be reported in left_in_old: {carry:?}"
            );
            assert!(!carry.errors.is_empty());
            assert!(
                old_dir.is_dir(),
                "old backup folder must be kept when moving a personal file fails"
            );
            #[cfg(windows)]
            drop(_held);
            assert_eq!(fs::read(old_dir.join("locked.db")).unwrap(), b"held-db");
        }
    }
}
