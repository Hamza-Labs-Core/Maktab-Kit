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
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    thread,
    time::Duration,
};

const MAX_SCAN_DEPTH: usize = 16;
const MAX_SCAN_ENTRIES: usize = 8192;
const MAX_SYMLINK_HOPS: usize = 32;

const INSTALL_MANIFEST: &str = ".maktab-manifest";
const INSTALL_MANIFEST_HEADER: &str = "maktab-manifest-v1";
const MAX_INSTALL_MANIFEST_BYTES: u64 = 1024 * 1024;

const USER_DOCUMENT_EXTENSIONS: &[&str] = &[
    "docx", "doc", "docm", "dotx", "dotm", "dot", "rtf", "odt", "ott", "txt", "md", "html", "htm",
    "xlsx", "xls", "xlsm", "xlsb", "xltx", "xltm", "xlt", "csv", "tsv", "ods", "ots", "pptx",
    "ppt", "pptm", "ppsx", "pps", "ppsm", "potx", "potm", "pot", "odp", "otp", "vsdx", "vsd",
    "vsdm", "vssx", "vstx", "vdx", "odg", "fodg", "mxfile", "xml", "svg", "drawio", "pdf", "eml",
    "msg", "png", "jpg", "jpeg", "webp",
];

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

fn encode_hex(bytes: &[u8]) -> String {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtensionClass {
    NonDocument,
    UserDocument,
    NonUtf8,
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

fn classify_extension(path: &Path) -> ExtensionClass {
    let Some(ext) = path.extension() else {
        return ExtensionClass::NonDocument;
    };
    let Some(ext_str) = ext.to_str() else {
        return ExtensionClass::NonUtf8;
    };
    if USER_DOCUMENT_EXTENSIONS
        .iter()
        .any(|candidate| ext_str.eq_ignore_ascii_case(candidate))
    {
        ExtensionClass::UserDocument
    } else {
        ExtensionClass::NonDocument
    }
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
            fs::remove_file(&manifest_path)?;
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
                if classify_extension(&path) == ExtensionClass::NonUtf8 {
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
    fs::write(&manifest_path, content)?;
    Ok(())
}

#[derive(Debug)]
struct VerifiedFile {
    path: PathBuf,
    manifest_sha256: Option<[u8; 32]>,
}

#[derive(Debug, Default)]
struct VerifiedInstallSnapshot {
    files: Vec<VerifiedFile>,
    dirs_bottom_up: Vec<PathBuf>,
}

fn scan_install_dir_safety(dir: &Path) -> InstallDirSafety {
    scan_install_dir_safety_for_limits(dir, ScanLimits::DEFAULT)
}

fn scan_install_dir_safety_for_limits(dir: &Path, limits: ScanLimits) -> InstallDirSafety {
    match scan_install_dir_snapshot(dir, limits) {
        Ok(_) => InstallDirSafety::Clean,
        Err(unsafe_state) => unsafe_state,
    }
}

fn scan_install_dir_snapshot(
    dir: &Path,
    limits: ScanLimits,
) -> Result<VerifiedInstallSnapshot, InstallDirSafety> {
    let max_depth = limits.max_depth;
    let max_entries = limits.max_entries;
    let norm_dir = normalize_root_path(dir);
    let root_meta = match fs::symlink_metadata(&norm_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(VerifiedInstallSnapshot::default());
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

    let mut stack: Vec<(PathBuf, usize)> = vec![(norm_dir.clone(), 0)];
    let mut dirs_by_depth: Vec<(usize, PathBuf)> = vec![(0, norm_dir.clone())];
    let mut files: Vec<VerifiedFile> = Vec::new();
    let mut trailing_files: Vec<VerifiedFile> = Vec::new();
    let mut visited_entries: usize = 0;
    let mut user_files: Vec<PathBuf> = Vec::new();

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
                dirs_by_depth.push((next_depth, path.clone()));
                stack.push((path, next_depth));
            } else if meta.is_file() {
                if path == manifest_path {
                    trailing_files.push(VerifiedFile {
                        path,
                        manifest_sha256: None,
                    });
                    continue;
                }
                let ext_class = classify_extension(&path);
                if ext_class == ExtensionClass::NonUtf8 {
                    return Err(InstallDirSafety::Incomplete(format!(
                        "file with non-UTF-8 extension in install directory: {}",
                        path.display()
                    )));
                }
                let expected_digest = manifest.as_ref().and_then(|map| {
                    let rel = path.strip_prefix(&norm_dir).ok()?;
                    let display = manifest_rel_display(rel)?;
                    let key = manifest_lookup_key(&display);
                    map.get(&key).copied()
                });
                if let Some(expected) = expected_digest {
                    let actual =
                        sha256_regular_file(&path).map_err(InstallDirSafety::Incomplete)?;
                    if actual == expected {
                        files.push(VerifiedFile {
                            path,
                            manifest_sha256: Some(expected),
                        });
                    } else {
                        user_files.push(path);
                    }
                } else if ext_class == ExtensionClass::UserDocument {
                    user_files.push(path);
                } else {
                    files.push(VerifiedFile {
                        path,
                        manifest_sha256: None,
                    });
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

    files.extend(trailing_files);
    dirs_by_depth.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let dirs_bottom_up = dirs_by_depth.into_iter().map(|(_, p)| p).collect();
    Ok(VerifiedInstallSnapshot {
        files,
        dirs_bottom_up,
    })
}

#[derive(Debug)]
enum RemoveDirError {
    Unsafe(InstallDirSafety),
    ConcurrentModification(String),
    Io(io::Error),
}

fn verify_file_for_unlink(vf: &VerifiedFile) -> Result<bool, RemoveDirError> {
    let meta = match fs::symlink_metadata(&vf.path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(RemoveDirError::Io(e)),
        Ok(meta) => meta,
    };
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return Err(RemoveDirError::ConcurrentModification(format!(
            "refusing to unlink non-regular entry {}",
            vf.path.display()
        )));
    }
    match classify_extension(&vf.path) {
        ExtensionClass::NonUtf8 => {
            return Err(RemoveDirError::ConcurrentModification(format!(
                "refusing to unlink file with non-UTF-8 extension {}",
                vf.path.display()
            )));
        }
        ExtensionClass::UserDocument if vf.manifest_sha256.is_none() => {
            return Err(RemoveDirError::ConcurrentModification(format!(
                "refusing to unlink unmanifested user document {}",
                vf.path.display()
            )));
        }
        ExtensionClass::UserDocument | ExtensionClass::NonDocument => {}
    }
    if let Some(expected) = vf.manifest_sha256 {
        let actual =
            sha256_regular_file(&vf.path).map_err(RemoveDirError::ConcurrentModification)?;
        if actual != expected {
            return Err(RemoveDirError::ConcurrentModification(format!(
                "refusing to unlink modified file {}",
                vf.path.display()
            )));
        }
    }
    Ok(true)
}

fn remove_verified_install_dir(dir: &Path, ops: &impl Ops) -> Result<(), RemoveDirError> {
    remove_verified_install_dir_with_hook(dir, ops, || {})
}

fn remove_verified_install_dir_with_hook(
    dir: &Path,
    ops: &impl Ops,
    before_delete: impl FnOnce(),
) -> Result<(), RemoveDirError> {
    remove_verified_install_dir_inner(
        dir,
        before_delete,
        |p| ops.remove_file(p),
        |p| ops.remove_dir(p),
        busy,
        |_, _| ops.pause(),
    )
}

fn remove_verified_install_dir_inner(
    dir: &Path,
    before_delete: impl FnOnce(),
    mut remove_file_op: impl FnMut(&Path) -> io::Result<()>,
    mut remove_dir_op: impl FnMut(&Path) -> io::Result<()>,
    should_retry: impl Fn(&io::Error) -> bool,
    mut on_retry: impl FnMut(&Path, u32),
) -> Result<(), RemoveDirError> {
    let snapshot =
        scan_install_dir_snapshot(dir, ScanLimits::DEFAULT).map_err(RemoveDirError::Unsafe)?;
    before_delete();

    for vf in &snapshot.files {
        let mut tries = 0u32;
        loop {
            if !verify_file_for_unlink(vf)? {
                break;
            }
            match remove_file_op(&vf.path) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) if should_retry(&e) && tries < 20 => {
                    tries += 1;
                    on_retry(&vf.path, tries);
                }
                Err(e) => return Err(RemoveDirError::Io(e)),
            }
        }
    }

    for sub_dir in &snapshot.dirs_bottom_up {
        let mut tries = 0u32;
        loop {
            let meta = match fs::symlink_metadata(sub_dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(RemoveDirError::Io(e)),
                Ok(meta) => meta,
            };
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(RemoveDirError::ConcurrentModification(format!(
                    "refusing to remove non-directory {}",
                    sub_dir.display()
                )));
            }
            match remove_dir_op(sub_dir) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
                    return Err(RemoveDirError::ConcurrentModification(format!(
                        "directory {} is not empty (concurrently created files preserved)",
                        sub_dir.display()
                    )));
                }
                Err(e) if should_retry(&e) && tries < 20 => {
                    tries += 1;
                    on_retry(sub_dir, tries);
                }
                Err(e) => return Err(RemoveDirError::Io(e)),
            }
        }
    }
    Ok(())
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
    /// Anything else, in the system's words.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AppOpen => f.write_str("The app is open. Close it, then try again."),
            Error::Other(message) => f.write_str(message),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Other(e.to_string())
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
    pub fn dir(&self) -> PathBuf {
        self.base.join(&self.app)
    }

    pub fn exe(&self) -> PathBuf {
        self.dir().join(format!("{}.exe", self.app))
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
        format!(".{}-{kind}-", self.app)
    }

    fn setup_lock_path(&self) -> PathBuf {
        self.base.join(format!(".{}-setup.lock", self.app))
    }

    /// Acquires an exclusive per-app setup lock so two setups or uninstallers
    /// for the same app cannot race on `<base>\<App>` or `.<App>-old-*`.
    /// Removes the lock file cleanly on drop when unlocked.
    fn acquire_setup_lock(&self) -> Result<SetupLock, Error> {
        fs::create_dir_all(&self.base)?;
        let path = self.setup_lock_path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && is_symlink_or_reparse(&meta)
        {
            return Err(Error::Other(format!(
                "Refusing to lock {}: lock path is a symlink.",
                path.display()
            )));
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(SetupLock {
                file: Some(file),
                path,
            }),
            Err(fs::TryLockError::WouldBlock) => Err(Error::Other(format!(
                "Another {} setup is already running. Finish or close it, then try again.",
                self.app
            ))),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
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

    /// Checks whether a candidate backup folder holds the app, has a valid
    /// `.maktab-manifest`, and passes the fail-closed safety scan.
    fn backup_is_verified(&self, candidate: &Path, limits: ScanLimits) -> bool {
        let exe_ok = fs::symlink_metadata(candidate.join(format!("{}.exe", self.app)))
            .is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_file());
        let uninst_ok = fs::symlink_metadata(candidate.join("uninstall.exe"))
            .is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_file());
        if !(exe_ok || uninst_ok) {
            return false;
        }
        let manifest_ok = fs::symlink_metadata(candidate.join(INSTALL_MANIFEST))
            .is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_file());
        if !manifest_ok {
            return false;
        }
        matches!(
            scan_install_dir_safety_for_limits(candidate, limits),
            InstallDirSafety::Clean
        )
    }

    /// When `<base>\<App>` is missing after an interrupted update, restores a
    /// single verified `.<App>-old-*` backup back into place. If there are
    /// multiple backups or any backup is doubtful, leaves every backup untouched
    /// and returns `true` so callers preserve them.
    fn recover_missing_app(&self, ops: &impl Ops, limits: ScanLimits) -> Result<bool, Error> {
        if dir_entry_exists(&self.dir())? {
            return Ok(false);
        }
        let backups = self.old_backups();
        match backups.as_slice() {
            [] => Ok(false),
            [only] => {
                if self.backup_is_verified(only, limits) {
                    settle(ops, || ops.rename(only, &self.dir())).map_err(in_use)?;
                    Ok(false)
                } else {
                    // Doubtful backup: keep it untouched rather than restoring or deleting it.
                    Ok(true)
                }
            }
            _ => {
                // Multiple backups exist while the app folder is missing: keep them all.
                Ok(true)
            }
        }
    }

    /// Remove leftover scratch folders beside the app once a working install or
    /// clean removal has succeeded, scanning fail-closed and removing
    /// non-recursively. When `preserve_old` is true, keeps pre-existing
    /// `.<App>-old-*` folders untouched (only cleaning `.<App>-new-*`).
    fn tidy(&self, preserve_old: bool) {
        let Ok(entries) = fs::read_dir(&self.base) else {
            return;
        };
        let new_prefix = self.scratch("new");
        let old_prefix = self.scratch("old");
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_new = name.starts_with(new_prefix.as_str());
            let is_old = !preserve_old && name.starts_with(old_prefix.as_str());
            if !(is_new || is_old) {
                continue;
            }
            let path = entry.path();
            // Real folders only: never follow a link or junction out of here,
            // and never call recursive `remove_dir_all`.
            let plain =
                fs::symlink_metadata(&path).is_ok_and(|m| !is_symlink_or_reparse(&m) && m.is_dir());
            if !plain {
                continue;
            }
            let _ = remove_verified_install_dir(&path, &Real);
        }
    }

    /// Rename the install folder out of the way, waiting a little for
    /// Windows (or a virus scan) to let go of it.
    fn set_aside(&self, ops: &impl Ops) -> Result<PathBuf, Error> {
        let aside = tempfile::Builder::new()
            .prefix(&self.scratch("old"))
            .tempdir_in(&self.base)?
            .keep();
        fs::remove_dir(&aside)?;
        settle(ops, || ops.rename(&self.dir(), &aside)).map_err(in_use)?;
        Ok(aside)
    }
}

/// Held for the duration of `install` or `remove`, preventing two setups for
/// the same app from racing on `<base>\<App>`. Removes the lock file on drop
/// when no other process holds it.
struct SetupLock {
    file: Option<fs::File>,
    path: PathBuf,
}

impl Drop for SetupLock {
    fn drop(&mut self) {
        let _ = self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// The file system steps that Windows (or a virus scan) can hold up for a
/// moment. Tests put failures in here.
trait Ops: Sized {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_verified_dir(&self, dir: &Path) -> Result<(), RemoveDirError> {
        remove_verified_install_dir(dir, self)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir(&self, dir: &Path) -> io::Result<()> {
        fs::remove_dir(dir)
    }

    /// The wait between two tries.
    fn pause(&self) {
        thread::sleep(Duration::from_millis(250));
    }
}

/// The real file system.
struct Real;

impl Ops for Real {}

/// Whether the app's executable is running: Windows refuses to open a
/// running program for writing.
pub fn running(exe: &Path) -> bool {
    match fs::OpenOptions::new().write(true).open(exe) {
        Ok(_) => false,
        Err(e) => cfg!(windows) && busy(&e),
    }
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

fn wait_closed(exe: &Path) -> Result<(), Error> {
    for _ in 0..12 {
        if !running(exe) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(Error::AppOpen)
}

/// Refuse a folder at the app's place that does not hold the app, so that
/// install and remove never move or delete someone else's files.
fn check_holds_app(layout: &Layout, action: &str) -> Result<(), Error> {
    let dir = normalize_root_path(&layout.dir());
    let meta = fs::symlink_metadata(&dir)?;
    if is_symlink_or_reparse(&meta)
        || !meta.is_dir()
        || !(layout.exe().is_file() || layout.uninstaller().is_file())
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
pub fn check(layout: &Layout) -> Result<Checked, Error> {
    check_holds_app(layout, "removed").map(|()| Checked(()))
}

/// Ownership guard for staging directories that immediately disarms
/// `tempfile::TempDir`'s implicit `fs::remove_dir_all` via `TempDir::keep()`
/// and cleans up via `ops.remove_verified_dir` on drop unless disarmed by
/// `into_path`.
struct VerifiedTempDir<'a, O: Ops> {
    path: Option<PathBuf>,
    ops: &'a O,
}

impl<'a, O: Ops> VerifiedTempDir<'a, O> {
    fn new_in(parent: &Path, prefix: &str, ops: &'a O) -> io::Result<Self> {
        let path = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)?
            .keep();
        Ok(Self {
            path: Some(path),
            ops,
        })
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("VerifiedTempDir path accessed after into_path")
    }

    fn into_path(mut self) -> PathBuf {
        self.path
            .take()
            .expect("VerifiedTempDir::into_path called twice")
    }
}

impl<O: Ops> Drop for VerifiedTempDir<'_, O> {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = self.ops.remove_verified_dir(&path);
        }
    }
}

/// Install or update: unpack `payload` (a .tgz of the app folder, with
/// `<App>.exe` at its root) and swap it in.
pub fn install(layout: &Layout, payload: &[u8]) -> Result<(), Error> {
    install_with(layout, payload, &Real)
}

fn install_with(layout: &Layout, payload: &[u8], ops: &impl Ops) -> Result<(), Error> {
    install_with_limits(layout, payload, ops, ScanLimits::DEFAULT)
}

fn install_with_limits(
    layout: &Layout,
    payload: &[u8],
    ops: &impl Ops,
    limits: ScanLimits,
) -> Result<(), Error> {
    fs::create_dir_all(&layout.base)?;
    let _setup_lock = layout.acquire_setup_lock()?;
    // If an earlier update stopped after `set_aside` and before the final
    // rename, restore a single verified backup BEFORE unpacking so a failed
    // unpack or safety check still leaves the old app working and startable.
    // Never delete `.<App>-old-*` folders before a working app is in place.
    let preserve_preexisting_old = layout.recover_missing_app(ops, limits)?;
    if dir_entry_exists(&layout.dir())? {
        check_holds_app(layout, "installed")?;
    }
    let stage = VerifiedTempDir::new_in(&layout.base, &layout.scratch("new"), ops)?;
    tar::Archive::new(GzDecoder::new(payload))
        .unpack(stage.path())
        .map_err(|e| format!("Unable to unpack the app: {e}"))?;
    let exe = format!("{}.exe", layout.app);
    if !stage.path().join(&exe).is_file() {
        return Err(format!("This setup has no {exe}.").into());
    }
    write_install_manifest_with_limits(stage.path(), limits)?;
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
    let aside = if dir_entry_exists(&dir)? {
        wait_closed(&layout.exe())?;
        Some(layout.set_aside(ops)?)
    } else {
        None
    };
    // Move `dir` aside first, then scan fail-closed before swapping in the new
    // version. If anything unsafe is found, roll `aside` back into place.
    let aside_clean = if let Some(ref aside) = aside {
        match scan_install_dir_safety_for_limits(aside, limits) {
            InstallDirSafety::Clean => true,
            unsafe_state => {
                let reason = describe_unsafety(&unsafe_state);
                let mut message = format!(
                    "Refusing to replace {}: {reason}. Move your files out of the app folder, then try again.",
                    dir.display()
                );
                if let Err(back) = settle(ops, || ops.rename(aside, &dir)) {
                    message += &format!(
                        " The previous version could not be put back either ({back}); it is in {}.",
                        aside.display()
                    );
                }
                drop(stage);
                return Err(Error::Other(message));
            }
        }
    } else {
        false
    };
    let stage_path = stage.path().to_path_buf();
    // The new folder is setup's own: if it stays held, the app is not why.
    if let Err(e) = settle(ops, || ops.rename(&stage_path, &dir)) {
        let mut message = format!("Unable to put the new version in {}: {e}", dir.display());
        // Put the previous version back.
        if let Some(aside) = &aside
            && let Err(back) = settle(ops, || ops.rename(aside, &dir))
        {
            message += &format!(
                " The previous version could not be put back either ({back}); it is in {}.",
                aside.display()
            );
        }
        drop(stage);
        return Err(Error::Other(message));
    }
    let _ = stage.into_path();
    // Non-recursive verified cleanup of `aside`: if a concurrent writer adds
    // files or edits user/manifest-tracked files during cleanup, stop rather
    // than falling back to `remove_dir_all`, preserving concurrently added
    // files, user documents, or modified manifest-tracked files in the leftover
    // backup directory (while previously verified installer files may have
    // already been removed).
    if aside_clean
        && let Some(aside) = aside
        && let Err(err) = ops.remove_verified_dir(&aside)
    {
        eprintln!(
            "Preserving leftover backup folder {} after update (concurrently added files, user documents, or modified manifest-tracked files remain there): {err:?}",
            aside.display()
        );
    }
    // Only now that a verified working app is in place at `dir`, clean up
    // leftover scratch folders. When recovery declined multiple/doubtful
    // backups (`preserve_preexisting_old`), `remove_verified_install_dir` still
    // preserves any folder with user files or symlinks while cleaning clean
    // leftovers once the new app is safely installed.
    layout.tidy(false);
    let _ = preserve_preexisting_old;
    Ok(())
}

/// Remove the app's folder. Only a folder that holds the app is removed:
/// `checked` says it was found to hold it before the caller changed it,
/// otherwise it is checked here.
pub fn remove(layout: &Layout, checked: Option<Checked>) -> Result<(), Error> {
    remove_with(layout, checked, &Real)
}

fn remove_with(layout: &Layout, checked: Option<Checked>, ops: &impl Ops) -> Result<(), Error> {
    let dir = layout.dir();
    if !layout.base.exists() {
        return Ok(());
    }
    let _setup_lock = layout.acquire_setup_lock()?;
    if !dir_entry_exists(&dir)? {
        // Explicit removal when the app folder is already absent: tidy safe
        // leftovers (skipping any folder with user files or symlinks).
        layout.tidy(false);
        return Ok(());
    }
    if checked.is_none() {
        check_holds_app(layout, "removed")?;
    }
    wait_closed(&layout.exe())?;
    let aside = layout.set_aside(ops)?;
    // Move `dir` aside first, then scan fail-closed before removing anything.
    // If any user document, symlink, or unreadable entry is present, roll back.
    match scan_install_dir_safety(&aside) {
        InstallDirSafety::Clean => {}
        unsafe_state => {
            let reason = describe_unsafety(&unsafe_state);
            let mut message = format!(
                "Refusing to remove {}: {reason}. Move your files out of the app folder, then try again.",
                dir.display()
            );
            if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
                message += &format!(" What is left is in {} ({back}).", aside.display());
            }
            return Err(Error::Other(message));
        }
    }
    match ops.remove_verified_dir(&aside) {
        Ok(()) => {
            // Only tidy leftover scratch folders after the app itself is gone.
            layout.tidy(false);
            Ok(())
        }
        Err(RemoveDirError::Unsafe(unsafe_state)) => {
            let reason = describe_unsafety(&unsafe_state);
            let mut message = format!(
                "Refusing to remove {}: {reason}. Move your files out of the app folder, then try again.",
                dir.display()
            );
            if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
                message += &format!(" What is left is in {} ({back}).", aside.display());
            }
            Err(Error::Other(message))
        }
        Err(RemoveDirError::ConcurrentModification(detail)) => {
            eprintln!(
                "Preserving leftover backup {} because files changed during removal: {detail}",
                aside.display()
            );
            Err(Error::Other(format!(
                "Stopped removing {} because files changed during removal ({detail}). Concurrently added files, user documents, or modified manifest-tracked files remain in {}.",
                dir.display(),
                aside.display()
            )))
        }
        Err(RemoveDirError::Io(e)) => {
            // Put what is left back, so the app stays registered and removing
            // again finds it, instead of an orphaned folder beside it.
            let mut message = format!("Unable to remove {}: {e}", dir.display());
            if let Err(back) = settle(ops, || ops.rename(&aside, &dir)) {
                message += &format!(" What is left is in {} ({back}).", aside.display());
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
        // Nothing left beside it.
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);

        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 0);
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
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);
    }

    #[test]
    fn leftovers_of_an_interrupted_run_are_tidied() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        fs::create_dir_all(layout.base.join(".Demo-new-abc123/sub")).unwrap();
        fs::create_dir_all(layout.base.join(".Demo-old-def456")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        let mut names: Vec<_> = fs::read_dir(&layout.base)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["Demo", "Other"]);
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
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 1);
    }

    #[test]
    fn an_unreadable_payload_fails_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        assert!(install(&layout, b"not a tgz").is_err());
        assert!(!layout.dir().exists());
        assert_eq!(fs::read_dir(&layout.base).unwrap().count(), 0);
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

        fn remove_verified_dir(&self, dir: &Path) -> Result<(), RemoveDirError> {
            match (self.0)("remove", dir) {
                Some(e) => Err(RemoveDirError::Io(e)),
                None => remove_verified_install_dir(dir, self),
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
        name.starts_with(&format!(".Demo-{kind}-"))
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
        fs::create_dir_all(layout.base.join(".Demo-old-abc123/sub")).unwrap();
        fs::create_dir_all(layout.base.join(".Demo-new-def456")).unwrap();
        fs::create_dir_all(layout.base.join("Other")).unwrap();
        remove(&layout, None).unwrap();
        assert_eq!(names(&layout.base), ["Other"]);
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
        // Remove: set aside, remove.
        remove_with(&layout, None, &ops).unwrap();
        assert!(!layout.dir().exists());
        assert_eq!(names(&layout.base), Vec::<String>::new());
        assert_eq!(tries.get(), 20);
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

        // Update refuses replacement, rolls back, and preserves the user file.
        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap_err();
        assert!(matches!(err, Error::Other(_)), "{err}");
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(fs::read(&report).unwrap(), b"important user file");
        assert_eq!(names(&layout.base), ["Demo"]);

        // Uninstall also refuses removal, rolls back, and preserves the user file.
        let err = remove_with(&layout, None, &Real).unwrap_err();
        assert!(matches!(err, Error::Other(_)), "{err}");
        assert!(err.to_string().contains("Refusing to remove"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert_eq!(fs::read(&report).unwrap(), b"important user file");
        assert_eq!(names(&layout.base), ["Demo"]);
    }

    #[test]
    fn install_and_remove_roll_back_when_symlink_present() {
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

        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap_err();
        assert!(
            err.to_string()
                .contains("symlink found in install directory"),
            "{err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(fs::read(&outside_bin).unwrap(), b"keep");
        assert_eq!(names(&layout.base), ["Demo"]);

        let err = remove_with(&layout, None, &Real).unwrap_err();
        assert!(
            err.to_string()
                .contains("symlink found in install directory"),
            "{err}"
        );
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        assert!(fs::symlink_metadata(&link).is_ok());
        assert_eq!(names(&layout.base), ["Demo"]);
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

        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &Real).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        for p in &exports {
            assert_eq!(fs::read(p).unwrap(), b"exported-image");
        }

        let err = remove_with(&layout, None, &Real).unwrap_err();
        assert!(err.to_string().contains("Refusing to remove"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"one");
        for p in &exports {
            assert_eq!(fs::read(p).unwrap(), b"exported-image");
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

        // 3. Editing NOTICE.txt blocks BOTH update and uninstall and rolls back.
        fs::write(layout.dir().join("NOTICE.txt"), b"User edited notice").unwrap();
        let err = install(&layout, &payload(&[("Demo.exe", b"v3")])).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(
            fs::read(layout.dir().join("NOTICE.txt")).unwrap(),
            b"User edited notice"
        );

        let err = remove(&layout, None).unwrap_err();
        assert!(err.to_string().contains("Refusing to remove"), "{err}");
        assert_eq!(
            fs::read(layout.dir().join("NOTICE.txt")).unwrap(),
            b"User edited notice"
        );

        // 4. Restoring NOTICE.txt to the manifest contents allows uninstall cleanly.
        fs::write(layout.dir().join("NOTICE.txt"), b"License notice v2").unwrap();
        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
    }

    #[test]
    fn remove_verified_install_dir_preserves_concurrent_files_and_edits() {
        let temp = tempfile::tempdir().unwrap();
        let aside = temp.path().join(".Demo-old-raced");
        fs::create_dir_all(aside.join("sub")).unwrap();
        fs::write(aside.join("Demo.exe"), b"bin").unwrap();
        fs::write(aside.join("sub").join("res.dat"), b"dat").unwrap();

        let new_doc = aside.join("sub").join("created-mid-delete.docx");
        let new_png = aside.join("created-mid-delete.png");
        let err = remove_verified_install_dir_with_hook(&aside, &Real, || {
            fs::write(&new_doc, b"precious-doc").unwrap();
            fs::write(&new_png, b"precious-png").unwrap();
        })
        .unwrap_err();
        assert!(
            matches!(err, RemoveDirError::ConcurrentModification(_)),
            "{err:?}"
        );
        assert_eq!(fs::read(&new_doc).unwrap(), b"precious-doc");
        assert_eq!(fs::read(&new_png).unwrap(), b"precious-png");

        // Also verify concurrently editing a manifest-exempt NOTICE.txt right before
        // unlink refuses to delete it.
        let aside2 = temp.path().join(".Demo-old-edited");
        fs::create_dir_all(&aside2).unwrap();
        fs::write(aside2.join("Demo.exe"), b"bin").unwrap();
        let notice = aside2.join("NOTICE.txt");
        fs::write(&notice, b"original-notice").unwrap();
        write_install_manifest(&aside2).unwrap();

        let err2 = remove_verified_install_dir_with_hook(&aside2, &Real, || {
            fs::write(&notice, b"user-edited-during-cleanup").unwrap();
        })
        .unwrap_err();
        assert!(
            matches!(err2, RemoveDirError::ConcurrentModification(_)),
            "{err2:?}"
        );
        assert_eq!(fs::read(&notice).unwrap(), b"user-edited-during-cleanup");
    }

    #[test]
    fn unsafe_scan_rollback_failure_reports_recovery_path_and_preserves_aside() {
        // 1. Update rollback failure when user file triggers refusal.
        let temp = tempfile::tempdir().unwrap();
        let layout = layout(temp.path());
        install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
        fs::write(layout.dir().join("report.docx"), b"keep-me").unwrap();

        let ops =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "old")).then(broken));
        let err = install_with(&layout, &payload(&[("Demo.exe", b"two")]), &ops).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Refusing to replace"), "{msg}");
        assert!(msg.contains("could not be put back"), "{msg}");
        let left = names(&layout.base);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".Demo-old-"), "{left:?}");
        assert!(msg.contains(&left[0]), "{msg}");
        assert_eq!(
            fs::read(layout.base.join(&left[0]).join("report.docx")).unwrap(),
            b"keep-me"
        );

        // 2. Uninstall rollback failure when user file triggers refusal.
        let temp2 = tempfile::tempdir().unwrap();
        let layout2 = layout_at(temp2.path());
        install(&layout2, &payload(&[("Demo.exe", b"one")])).unwrap();
        fs::write(layout2.dir().join("slide.png"), b"keep-png").unwrap();

        let ops2 =
            Faulty(|step: &str, dir: &Path| (step == "rename" && scratch(dir, "old")).then(broken));
        let err2 = remove_with(&layout2, None, &ops2).unwrap_err();
        let msg2 = err2.to_string();
        assert!(msg2.contains("Refusing to remove"), "{msg2}");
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

        // 3. Editing `settings.json` blocks BOTH update and uninstall and rolls back!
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
        let err = install(&layout, &payload(&[("Demo.exe", b"v3")])).unwrap_err();
        assert!(err.to_string().contains("Refusing to replace"), "{err}");
        assert_eq!(fs::read(layout.exe()).unwrap(), b"v2");
        assert_eq!(
            fs::read(layout.dir().join("settings.json")).unwrap(),
            br#"{"theme":"user-edited"}"#
        );

        let err = remove(&layout, None).unwrap_err();
        assert!(err.to_string().contains("Refusing to remove"), "{err}");
        assert_eq!(
            fs::read(layout.dir().join("settings.json")).unwrap(),
            br#"{"theme":"user-edited"}"#
        );

        // 4. Restoring `settings.json` allows uninstall cleanly.
        fs::write(layout.dir().join("settings.json"), br#"{"theme":"dark"}"#).unwrap();
        remove(&layout, None).unwrap();
        assert!(!layout.dir().exists());
    }

    #[test]
    fn remove_verified_install_dir_revalidates_before_every_unlink_retry() {
        use std::cell::Cell;

        let temp = tempfile::tempdir().unwrap();
        let aside = temp.path().join(".Demo-old-retry");
        fs::create_dir_all(&aside).unwrap();
        let settings = aside.join("settings.json");
        fs::write(aside.join("Demo.exe"), b"bin").unwrap();
        fs::write(&settings, br#"{"v":1}"#).unwrap();
        write_install_manifest(&aside).unwrap();

        let settings_attempts = Cell::new(0u32);
        let err = remove_verified_install_dir_inner(
            &aside,
            || {},
            |path| {
                if path == settings {
                    settings_attempts.set(settings_attempts.get() + 1);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "transient lock",
                    ));
                }
                fs::remove_file(path)
            },
            |dir| fs::remove_dir(dir),
            |e| e.kind() == io::ErrorKind::PermissionDenied,
            |path, _attempt| {
                if path == settings {
                    fs::write(&settings, br#"{"v":"user-edited-between-retries"}"#).unwrap();
                }
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, RemoveDirError::ConcurrentModification(ref msg) if msg.contains("modified file")),
            "{err:?}"
        );
        assert_eq!(
            settings_attempts.get(),
            1,
            "must not attempt a second unlink after modification"
        );
        assert_eq!(
            fs::read(&settings).unwrap(),
            br#"{"v":"user-edited-between-retries"}"#
        );

        // Second case: file is replaced with a symlink/junction between retries ->
        // retry detects non-regular entry and refuses to unlink it.
        let aside2 = temp.path().join(".Demo-old-retry-link");
        fs::create_dir_all(&aside2).unwrap();
        let target_dir = temp.path().join("retry-outside");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("secret.bin"), b"keep").unwrap();
        let swapped = aside2.join("swapped.bin");
        fs::write(&swapped, b"orig").unwrap();

        let swapped_attempts = Cell::new(0u32);
        let err2 = remove_verified_install_dir_inner(
            &aside2,
            || {},
            |path| {
                if path == swapped {
                    swapped_attempts.set(swapped_attempts.get() + 1);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "transient lock",
                    ));
                }
                fs::remove_file(path)
            },
            |dir| fs::remove_dir(dir),
            |e| e.kind() == io::ErrorKind::PermissionDenied,
            |path, _attempt| {
                if path == swapped {
                    fs::remove_file(&swapped).unwrap();
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(target_dir.join("secret.bin"), &swapped).unwrap();
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                        let out = std::process::Command::new("cmd.exe")
                            .args(["/d", "/c", "mklink", "/J"])
                            .arg(&swapped)
                            .arg(&target_dir)
                            .creation_flags(CREATE_NO_WINDOW)
                            .output()
                            .unwrap();
                        assert!(out.status.success(), "{out:?}");
                    }
                }
            },
        )
        .unwrap_err();
        assert!(
            matches!(err2, RemoveDirError::ConcurrentModification(ref msg) if msg.contains("non-regular entry")),
            "{err2:?}"
        );
        assert_eq!(
            swapped_attempts.get(),
            1,
            "must not attempt a second unlink after symlink/junction replacement"
        );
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
        let err = install(&layout, &payload(&[("Demo.exe", b"two")])).unwrap_err();
        assert!(err.to_string().contains("replaced by directory"), "{err}");
        assert_eq!(fs::read(settings.join("custom.bin")).unwrap(), b"keep-me");
    }

    #[test]
    fn presentation_slideshow_and_template_extensions_trigger_rollback() {
        for ext in ["ppsx", "pps", "potx", "otp", "odg", "fodg", "mxfile", "xml"] {
            let temp = tempfile::tempdir().unwrap();
            let layout = layout(temp.path());
            install(&layout, &payload(&[("Demo.exe", b"one")])).unwrap();
            let user_file = layout.dir().join(format!("deck.{ext}"));
            fs::write(&user_file, b"keep-deck").unwrap();

            assert!(matches!(
                scan_install_dir_safety(&layout.dir()),
                InstallDirSafety::ContainsUserFiles(ref found) if found == &vec![user_file.clone()]
            ));
            let err = install(&layout, &payload(&[("Demo.exe", b"two")])).unwrap_err();
            assert!(
                err.to_string().contains("user or modified file"),
                "{ext}: {err}"
            );
            assert_eq!(fs::read(&user_file).unwrap(), b"keep-deck");
            assert_eq!(fs::read(layout.exe()).unwrap(), b"one");

            let rm_err = remove(&layout, None).unwrap_err();
            assert!(
                rm_err.to_string().contains("user or modified file"),
                "{ext}: {rm_err}"
            );
            assert_eq!(fs::read(&user_file).unwrap(), b"keep-deck");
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
        // Put a user file in `Demo` so `remove` refuses and rolls back.
        fs::write(layout.dir().join("report.docx"), b"mine").unwrap();
        // Put a clean old backup beside it: a failed removal must NOT tidy it.
        let backup = layout.base.join(".Demo-old-beside");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("Demo.exe"), b"old").unwrap();

        assert!(remove(&layout, None).is_err());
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
}
