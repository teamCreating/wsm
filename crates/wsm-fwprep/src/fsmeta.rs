use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::apfs::{ApfsNode, ApfsNodeMeta, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use crate::error::{FwprepError, Result};

pub const FSMETA_MAGIC: &[u8; 8] = b"WSMFS001";
pub const FSMETA_VERSION: u32 = 1;

#[derive(Default, Debug)]
pub struct RepairReport {
    pub recoverable: usize,
    pub correct: usize,
    pub conflicts: usize,
}

/// Early extractions zero-filled inline type 9 data but preserved the
/// original payload in the manifest-covered metadata. Do not modify Data,
/// symlinks, missing files, or content edited since extraction.
pub fn repair_inline(dir: &Path, apply: bool) -> Result<RepairReport> {
    let manifest = crate::manifest::PrepManifest::read_from_file(dir.join("manifest.json"))?;
    let summary = manifest
        .fs
        .ok_or_else(|| FwprepError::invalid("repair", "no fsmeta digest"))?;
    let data = fs::read(dir.join("fsmeta.bin"))?;
    if format!("{:x}", Sha256::digest(&data)) != summary.fsmeta_sha256 {
        return Err(FwprepError::integrity("repair", "fsmeta SHA-256 mismatch"));
    }
    let root = dir.join("rootfs").canonicalize()?;
    if root.parent() != Some(dir.canonicalize()?.as_path()) || !root.ends_with("rootfs") {
        return Err(FwprepError::invalid("repair", "unexpected rootfs target"));
    }
    let count = entry_count(&data)?;
    let mut pos = 16;
    let mut files = BTreeMap::new();
    for _ in 0..count {
        let mut entry = read_entry(&data, &mut pos, true)?.1.unwrap();
        if !entry.is_file() || entry.bsd_flags & crate::apfs::UF_COMPRESSED == 0 {
            continue;
        }
        let Some(header) = entry.xattrs.remove("com.apple.decmpfs") else {
            continue;
        };
        if header.get(4..8) != Some(&9u32.to_le_bytes()) || header.get(16) != Some(&0xcc) {
            continue;
        }
        let path = PathBuf::from(entry.host_rel_path);
        if path.as_os_str().is_empty()
            || !path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || path.as_os_str().to_string_lossy().contains(':')
        {
            return Err(FwprepError::invalid("repair", "invalid inline file path"));
        }
        let bytes = crate::apfs::decompress_decmpfs(&header, None)?;
        if bytes.len() as u64 != entry.size || bytes != header[17..] {
            return Err(FwprepError::invalid("repair", "inline file data mismatch"));
        }
        if let Some(prev) = files.insert(path.clone(), bytes)
            && prev != files[&path]
        {
            return Err(FwprepError::invalid("repair", "inconsistent file aliases"));
        }
    }
    let mut report = RepairReport::default();
    for (name, bytes) in files {
        let path = root.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                report.conflicts += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !metadata.is_file()
            || metadata.len() != bytes.len() as u64
            || !path.canonicalize()?.starts_with(&root)
        {
            report.conflicts += 1;
            continue;
        }
        let current = fs::read(&path)?;
        if current == bytes {
            report.correct += 1;
        } else if current.iter().any(|&b| b != 0) {
            report.conflicts += 1;
        } else {
            if apply {
                let mut out = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
                out.write_all(&bytes)?;
                out.persist(&path).map_err(|e| e.error)?;
            }
            report.recoverable += 1;
        }
    }
    Ok(report)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsMetaEntry {
    /// Canonical POSIX guest path (e.g. `/usr/lib/dyld`, `/Foo.txt`).
    pub guest_path: String,
    /// Relative host path under `rootfs/` (empty for symlinks or virtual-only nodes).
    pub host_rel_path: String,
    /// Symlink target if `(mode & S_IFMT) == S_IFLNK`.
    pub symlink_target: String,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub bsd_flags: u64,
    pub size: u64,
    pub xattrs: BTreeMap<String, Vec<u8>>,
}

impl FsMetaEntry {
    pub fn is_dir(&self) -> bool {
        (self.mode & S_IFMT) == S_IFDIR
    }

    pub fn is_symlink(&self) -> bool {
        (self.mode & S_IFMT) == S_IFLNK
    }

    pub fn is_file(&self) -> bool {
        (self.mode & S_IFMT) == S_IFREG
    }
}

#[derive(Debug, Clone, Default)]
pub struct MaterializeStats {
    pub total_entries: usize,
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub remapped_host_names: usize,
}

/// Compact binary index (`fsmeta.bin`) sorted lexicographically by `guest_path` for O(log N) lookup.
#[derive(Debug, Clone)]
pub struct FsMetaIndex {
    pub entries: Vec<FsMetaEntry>,
}

impl FsMetaIndex {
    pub fn lookup(&self, guest_path: &str) -> Option<&FsMetaEntry> {
        let norm = normalize_guest_path(guest_path);
        self.entries
            .binary_search_by(|e| e.guest_path.as_str().cmp(norm.as_str()))
            .ok()
            .map(|idx| &self.entries[idx])
    }

    /// Serialize to compact binary format `WSMFS001`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut sorted = self.entries.clone();
        sorted.sort_by(|a, b| a.guest_path.cmp(&b.guest_path));

        let mut out = Vec::new();
        out.extend_from_slice(FSMETA_MAGIC);
        out.extend_from_slice(&FSMETA_VERSION.to_le_bytes());
        out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());

        for e in &sorted {
            write_str(&mut out, &e.guest_path);
            write_str(&mut out, &e.host_rel_path);
            write_str(&mut out, &e.symlink_target);
            out.extend_from_slice(&e.mode.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // padding
            out.extend_from_slice(&e.uid.to_le_bytes());
            out.extend_from_slice(&e.gid.to_le_bytes());
            out.extend_from_slice(&e.bsd_flags.to_le_bytes());
            out.extend_from_slice(&e.size.to_le_bytes());
            out.extend_from_slice(&(e.xattrs.len() as u32).to_le_bytes());
            for (k, v) in &e.xattrs {
                write_str(&mut out, k);
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v);
            }
        }
        out
    }

    /// Deserialize from `fsmeta.bin` bytes.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let count = entry_count(data)?;
        let mut pos = 16;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(read_entry(data, &mut pos, true)?.1.unwrap());
        }
        Ok(Self { entries })
    }

    pub fn write_to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let bytes = self.to_bytes();
        if let Some(parent) = path.as_ref().parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = File::create(path)?;
        f.write_all(&bytes)?;
        f.flush()?;
        Ok(())
    }

    pub fn read_from_file(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = fs::read(path)?;
        Self::from_bytes(&bytes)
    }
}

fn entry_count(data: &[u8]) -> Result<usize> {
    if data.len() < 16 || &data[0..8] != FSMETA_MAGIC {
        return Err(FwprepError::invalid("fsmeta", "missing WSMFS001 magic"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != FSMETA_VERSION {
        return Err(FwprepError::unsupported(
            "fsmeta",
            format!("unsupported fsmeta version {version}"),
        ));
    }
    let count = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;

    // Three string lengths and 32 bytes of fixed fields, before any payload.
    if count > (data.len() - 16) / 44 {
        return Err(FwprepError::invalid("fsmeta", "truncated entry table"));
    }
    Ok(count)
}

// Both the eager and mapped readers validate the full file. When building
// the offset table, skip allocations for strings and xattrs.
fn read_entry(data: &[u8], pos: &mut usize, decode: bool) -> Result<(bool, Option<FsMetaEntry>)> {
    let guest_path = read_str(data, pos)?;
    let host_rel_path = read_str(data, pos)?;
    let symlink_target = read_str(data, pos)?;
    if *pos + 32 > data.len() {
        return Err(FwprepError::invalid("fsmeta", "truncated entry metadata"));
    }
    let mode = u16::from_le_bytes(data[*pos..*pos + 2].try_into().unwrap());
    *pos += 4; // mode + padding
    let uid = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap());
    let gid = u32::from_le_bytes(data[*pos + 4..*pos + 8].try_into().unwrap());
    let bsd_flags = u64::from_le_bytes(data[*pos + 8..*pos + 16].try_into().unwrap());
    let size = u64::from_le_bytes(data[*pos + 16..*pos + 24].try_into().unwrap());
    let nxattr = u32::from_le_bytes(data[*pos + 24..*pos + 28].try_into().unwrap()) as usize;
    *pos += 28;

    let mut xattrs = BTreeMap::new();
    for _ in 0..nxattr {
        let k = read_str(data, pos)?;
        if *pos + 4 > data.len() {
            return Err(FwprepError::invalid("fsmeta", "truncated xattr length"));
        }
        let vlen = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
        *pos += 4;
        if *pos + vlen > data.len() {
            return Err(FwprepError::invalid("fsmeta", "truncated xattr value"));
        }
        if decode {
            xattrs.insert(k.to_owned(), data[*pos..*pos + vlen].to_vec());
        }
        *pos += vlen;
    }

    let is_symlink = mode & S_IFMT == S_IFLNK;
    let entry = decode.then(|| FsMetaEntry {
        guest_path: guest_path.to_owned(),
        host_rel_path: host_rel_path.to_owned(),
        symlink_target: symlink_target.to_owned(),
        mode,
        uid,
        gid,
        bsd_flags,
        size,
        xattrs,
    });
    Ok((is_symlink, entry))
}

// Workers usually touch only a small fraction of the catalog. Allocate the
// per-entry locks in chunks, keeping decoded strings and xattrs process-local.
const ENTRY_CHUNK: usize = 128;
type EntrySlot = std::sync::OnceLock<Box<FsMetaEntry>>;

/// The first `count` words are file offsets. The remaining words are the
/// indices of symlinks in catalog order. Both arrays can share one section.
pub struct FsMetaView<T, I = Vec<usize>> {
    data: T,
    table: I,
    count: usize,
    chunks: Vec<std::sync::OnceLock<Box<[EntrySlot]>>>,
}

impl<T: AsRef<[u8]>> FsMetaView<T> {
    pub fn new(data: T) -> Result<Self> {
        let bytes = data.as_ref();
        let count = entry_count(bytes)?;
        let mut pos = 16;
        let mut offsets = Vec::with_capacity(count);
        let mut symlinks = Vec::new();
        for index in 0..count {
            offsets.push(pos);
            if read_entry(bytes, &mut pos, false)?.0 {
                symlinks.push(index);
            }
        }
        offsets.extend(symlinks);
        Ok(Self::with_table(data, offsets, count))
    }

    /// Consume a fully validated view to move its table into read-only storage.
    pub fn into_parts(self) -> (T, Vec<usize>) {
        (self.data, self.table)
    }
}

impl<T: AsRef<[u8]>, I: AsRef<[usize]>> FsMetaView<T, I> {
    fn with_table(data: T, table: I, count: usize) -> Self {
        Self {
            data,
            table,
            count,
            chunks: (0..count.div_ceil(ENTRY_CHUNK))
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        }
    }

    pub fn backing(&self) -> (&T, &I) {
        (&self.data, &self.table)
    }

    /// Reattach the immutable pair returned by `new` / `into_parts` in the
    /// same process tree. Only the original validator may publish this pair.
    /// The shape checks here detect transfer errors. They do not validate an
    /// arbitrary file or sidecar, which must always go through `new`.
    pub fn from_validated_parts(data: T, table: I) -> Result<Self> {
        let count = entry_count(data.as_ref())?;
        let words = table.as_ref();
        if words.len() < count
            || words.len() - count > count
            || (count != 0 && (words[0] != 16 || words[count - 1] > data.as_ref().len() - 44))
            || words[count..].last().is_some_and(|&i| i >= count)
        {
            return Err(FwprepError::invalid("fsmeta", "inconsistent offset table"));
        }
        Ok(Self::with_table(data, table, count))
    }

    fn offsets(&self) -> &[usize] {
        &self.table.as_ref()[..self.count]
    }

    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn path_bytes_at(&self, offset: usize) -> &[u8] {
        let entry = &self.data.as_ref()[offset..];
        let len = u32::from_le_bytes(entry[..4].try_into().unwrap()) as usize;
        &entry[4..4 + len]
    }

    fn path_at(&self, offset: usize) -> &str {
        std::str::from_utf8(self.path_bytes_at(offset)).expect("validated path")
    }

    pub fn path(&self, index: usize) -> Option<&str> {
        Some(self.path_at(*self.offsets().get(index)?))
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        self.offsets()
            .binary_search_by(|&off| self.path_bytes_at(off).cmp(path.as_bytes()))
            .ok()
    }

    pub fn symlink_target(&self, path: &str) -> Option<&str> {
        let (offsets, symlinks) = self.table.as_ref().split_at(self.count);
        symlinks
            .binary_search_by(|&i| self.path_bytes_at(offsets[i]).cmp(path.as_bytes()))
            .ok()?;
        // Resolve positive matches with the same ordering as a normal lookup.
        let entry = self.get(self.find(path)?)?;
        (entry.is_symlink() && !entry.symlink_target.is_empty()).then_some(&entry.symlink_target)
    }

    pub fn partition_point(&self, from: usize, pred: impl Fn(&str) -> bool) -> usize {
        from + self.offsets()[from..].partition_point(|&off| pred(self.path_at(off)))
    }

    pub fn get(&self, index: usize) -> Option<&FsMetaEntry> {
        let mut pos = *self.offsets().get(index)?;
        let chunk = self.chunks[index / ENTRY_CHUNK]
            .get_or_init(|| (0..ENTRY_CHUNK).map(|_| EntrySlot::new()).collect());
        Some(chunk[index % ENTRY_CHUNK].get_or_init(|| {
            Box::new(
                read_entry(self.data.as_ref(), &mut pos, true)
                    .expect("validated entry")
                    .1
                    .unwrap(),
            )
        }))
    }

    pub fn lookup(&self, guest_path: &str) -> Option<&FsMetaEntry> {
        self.get(self.find(&normalize_guest_path(guest_path))?)
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn shared_offsets_keep_sorted_links_and_allocate_only_touched_chunks() {
        let entries = (0..=ENTRY_CHUNK * 2)
            .map(|i| FsMetaEntry {
                guest_path: format!("/{i:04}"),
                host_rel_path: String::new(),
                symlink_target: if i == ENTRY_CHUNK {
                    "/0000".into()
                } else {
                    String::new()
                },
                mode: if i == ENTRY_CHUNK { S_IFLNK } else { S_IFREG },
                uid: 0,
                gid: 0,
                bsd_flags: 0,
                size: i as u64,
                xattrs: BTreeMap::new(),
            })
            .collect();
        let bytes = FsMetaIndex { entries }.to_bytes();
        let (data, table) = FsMetaView::new(&bytes).unwrap().into_parts();
        let view = FsMetaView::from_validated_parts(data, &table[..]).unwrap();
        let link = format!("/{ENTRY_CHUNK:04}");
        assert_eq!(view.find(&link), Some(ENTRY_CHUNK));
        assert!(view.chunks.iter().all(|chunk| chunk.get().is_none()));
        assert_eq!(view.symlink_target(&link), Some("/0000"));
        assert!(view.chunks[0].get().is_none());
        assert!(view.chunks[1].get().is_some());
        assert!(view.chunks[2].get().is_none());
        assert_eq!(
            view.get(ENTRY_CHUNK * 2).unwrap().size,
            (ENTRY_CHUNK * 2) as u64
        );
        assert!(view.get(view.len()).is_none());
        assert!(FsMetaView::from_validated_parts(data, &table[..view.len() - 1]).is_err());
    }
}

fn read_str<'a>(data: &'a [u8], pos: &mut usize) -> Result<&'a str> {
    if *pos + 4 > data.len() {
        return Err(FwprepError::invalid("fsmeta", "truncated string length"));
    }
    let len = u32::from_le_bytes(data[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    if *pos + len > data.len() {
        return Err(FwprepError::invalid("fsmeta", "truncated string payload"));
    }
    let s = std::str::from_utf8(&data[*pos..*pos + len])
        .map_err(|_| FwprepError::invalid("fsmeta", "invalid UTF-8 in fsmeta string"))?;
    *pos += len;
    Ok(s)
}

pub fn normalize_guest_path(path: &str) -> String {
    let trimmed = path.trim();
    let mut normalized = String::with_capacity(trimmed.len().saturating_add(1));
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        normalized.push('/');
        normalized.push_str(seg);
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    normalized
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn needs_windows_sanitization(seg: &str) -> bool {
    if seg.is_empty() || is_windows_reserved_name(seg) || seg.ends_with('.') || seg.ends_with(' ') {
        return true;
    }
    seg.chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
    })
}

fn sanitize_segment(seg: &str, collision_tag: Option<&str>) -> String {
    let mut clean = String::with_capacity(seg.len() + 16);
    for c in seg.chars() {
        if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32 {
            clean.push('_');
        } else {
            clean.push(c);
        }
    }
    while clean.ends_with('.') || clean.ends_with(' ') {
        clean.pop();
        clean.push('_');
    }
    if clean.is_empty() || is_windows_reserved_name(&clean) {
        clean = format!("_{clean}");
    }
    if let Some(tag) = collision_tag {
        let digest = Sha256::digest(tag.as_bytes());
        let suffix = format!(
            "__wsm_{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        clean.push_str(&suffix);
    }
    clean
}

/// Incremental streaming rootfs materializer that writes files directly to `rootfs/`
/// without buffering all payloads in memory, while tracking Windows NTFS case collisions
/// and lossless `FsMetaEntry` metadata.
pub struct StreamingRootfsMaterializer {
    rootfs_dir: PathBuf,
    used_host_names: HashMap<(String, String), String>,
    dir_host_map: HashMap<String, String>,
    entries: BTreeMap<String, FsMetaEntry>,
    pub stats: MaterializeStats,
}

impl StreamingRootfsMaterializer {
    pub fn new(rootfs_dir: impl AsRef<Path>) -> Result<Self> {
        let rootfs_dir = rootfs_dir.as_ref().to_path_buf();
        fs::create_dir_all(&rootfs_dir)?;
        let mut dir_host_map = HashMap::new();
        dir_host_map.insert("/".to_string(), String::new());
        Ok(Self {
            rootfs_dir,
            used_host_names: HashMap::new(),
            dir_host_map,
            entries: BTreeMap::new(),
            stats: MaterializeStats::default(),
        })
    }

    pub fn from_existing(rootfs_dir: impl AsRef<Path>, existing: FsMetaIndex) -> Result<Self> {
        let mut mat = Self::new(rootfs_dir)?;
        for e in existing.entries {
            mat.stats.total_entries += 1;
            if e.is_dir() {
                mat.stats.dirs += 1;
                mat.dir_host_map
                    .insert(e.guest_path.clone(), e.host_rel_path.clone());
            } else if e.is_symlink() {
                mat.stats.symlinks += 1;
            } else if e.is_file() {
                mat.stats.files += 1;
            }
            if !e.host_rel_path.is_empty() {
                let (parent_host, host_seg) = match e.host_rel_path.rfind('/') {
                    Some(i) => (&e.host_rel_path[..i], &e.host_rel_path[i + 1..]),
                    None => ("", e.host_rel_path.as_str()),
                };
                let (_, guest_seg) = split_parent(&e.guest_path);
                if host_seg != guest_seg {
                    mat.stats.remapped_host_names += 1;
                }
                mat.used_host_names.insert(
                    (
                        parent_host.to_ascii_lowercase(),
                        host_seg.to_ascii_lowercase(),
                    ),
                    guest_seg.to_string(),
                );
            }
            mat.entries.insert(e.guest_path.clone(), e);
        }
        Ok(mat)
    }

    pub fn has_guest_path(&self, guest_path: &str) -> bool {
        let norm = normalize_guest_path(guest_path);
        self.entries.contains_key(&norm)
    }

    pub(crate) fn symlink_target(&self, path: &str) -> Option<&str> {
        let entry = self.entries.get(path)?;
        entry.is_symlink().then_some(entry.symlink_target.as_str())
    }

    /// Older catalogs put the OS payload beneath a symlink. Expose those
    /// same host files at the link target, including framework symlinks.
    pub(crate) fn alias_mount(&mut self, source: &str, target: &str) -> Result<()> {
        let prefix = format!("{source}/");
        let paths: Vec<_> = self
            .entries
            .range(prefix.clone()..)
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(&prefix))
            .cloned()
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        let (parent, _) = split_parent(source);
        self.add_alias(split_parent(target).0, parent);
        if !self.has_guest_path(target) {
            let host = resolve_or_create_parent_host_rel(
                source,
                &mut self.dir_host_map,
                &mut self.used_host_names,
                &self.rootfs_dir,
            )?;
            self.add_alias(target, parent);
            if let Some(root) = self.entries.get_mut(target) {
                root.host_rel_path = host;
            }
        }
        for path in paths {
            self.add_alias(&format!("{target}{}", &path[source.len()..]), &path);
        }
        Ok(())
    }

    /// Register an additional guest path pointing to the same materialized `host_rel_path`
    /// and metadata as `source_guest_path` without duplicating file data on disk.
    pub fn add_alias(&mut self, alias_guest_path: &str, source_guest_path: &str) {
        let alias = normalize_guest_path(alias_guest_path);
        if self.entries.contains_key(&alias) {
            return;
        }
        let src = normalize_guest_path(source_guest_path);
        if let Some(existing) = self.entries.get(&src).cloned() {
            let mut aliased = existing;
            aliased.guest_path = alias.clone();
            self.stats.total_entries += 1;
            if aliased.is_dir() {
                self.stats.dirs += 1;
            } else if aliased.is_symlink() {
                self.stats.symlinks += 1;
            } else if aliased.is_file() {
                self.stats.files += 1;
            }
            self.entries.insert(alias, aliased);
        }
    }

    pub fn add_node(
        &mut self,
        guest_path: &str,
        meta: &ApfsNodeMeta,
        write_payload: Option<&mut dyn FnMut(&mut dyn Write) -> Result<u64>>,
    ) -> Result<()> {
        let norm = normalize_guest_path(guest_path);
        if norm == "/" {
            if !self.entries.contains_key("/") {
                self.stats.total_entries += 1;
                self.stats.dirs += 1;
            }
            self.entries.insert(
                "/".to_string(),
                FsMetaEntry {
                    guest_path: "/".to_string(),
                    host_rel_path: String::new(),
                    symlink_target: String::new(),
                    mode: meta.mode,
                    uid: meta.uid,
                    gid: meta.gid,
                    bsd_flags: meta.bsd_flags,
                    size: 0,
                    xattrs: meta.xattrs.clone(),
                },
            );
            return Ok(());
        }

        if meta.is_symlink() {
            if !self.entries.contains_key(&norm) {
                self.stats.total_entries += 1;
                self.stats.symlinks += 1;
            }
            self.entries.insert(
                norm.clone(),
                FsMetaEntry {
                    guest_path: norm,
                    host_rel_path: String::new(),
                    symlink_target: meta.symlink_target.clone().unwrap_or_default(),
                    mode: meta.mode,
                    uid: meta.uid,
                    gid: meta.gid,
                    bsd_flags: meta.bsd_flags,
                    size: meta.size,
                    xattrs: meta.xattrs.clone(),
                },
            );
            return Ok(());
        }

        let (parent_guest, seg) = split_parent(&norm);
        let parent_host_rel = resolve_or_create_parent_host_rel(
            parent_guest,
            &mut self.dir_host_map,
            &mut self.used_host_names,
            &self.rootfs_dir,
        )?;

        let host_rel_path = if let Some(existing) = self.entries.get(&norm) {
            existing.host_rel_path.clone()
        } else {
            let parent_key = parent_host_rel.to_ascii_lowercase();
            let seg_lower = seg.to_ascii_lowercase();
            let collision = self
                .used_host_names
                .get(&(parent_key.clone(), seg_lower))
                .is_some_and(|existing| existing != seg);

            let host_seg = if collision || needs_windows_sanitization(seg) {
                self.stats.remapped_host_names += 1;
                sanitize_segment(seg, Some(&norm))
            } else {
                seg.to_string()
            };

            self.used_host_names
                .insert((parent_key, host_seg.to_ascii_lowercase()), seg.to_string());

            if parent_host_rel.is_empty() {
                host_seg
            } else {
                format!("{parent_host_rel}/{host_seg}")
            }
        };

        let host_abs = self.rootfs_dir.join(&host_rel_path);
        let mut final_size = meta.size;

        if meta.is_dir() {
            if !self.entries.contains_key(&norm) {
                self.stats.total_entries += 1;
                self.stats.dirs += 1;
            }
            fs::create_dir_all(&host_abs)?;
            self.dir_host_map
                .insert(norm.clone(), host_rel_path.clone());
        } else if meta.is_file() {
            if !self.entries.contains_key(&norm) {
                self.stats.total_entries += 1;
                self.stats.files += 1;
            }
            if let Some(p) = host_abs.parent() {
                fs::create_dir_all(p)?;
            }
            let mut f = File::create(&host_abs)?;
            if let Some(cb) = write_payload {
                final_size = cb(&mut f)?;
            }
        }

        self.entries.insert(
            norm.clone(),
            FsMetaEntry {
                guest_path: norm,
                host_rel_path,
                symlink_target: String::new(),
                mode: meta.mode,
                uid: meta.uid,
                gid: meta.gid,
                bsd_flags: meta.bsd_flags,
                size: final_size,
                xattrs: meta.xattrs.clone(),
            },
        );
        Ok(())
    }

    pub fn finish(self) -> (FsMetaIndex, MaterializeStats) {
        let entries: Vec<FsMetaEntry> = self.entries.into_values().collect();
        (FsMetaIndex { entries }, self.stats)
    }
}

/// Materialize merged APFS nodes (System + Cryptex1,SystemOS) onto Windows `rootfs/`
/// without requiring administrator privileges or Windows Developer Mode, and return the
/// lossless `FsMetaIndex` (`fsmeta.bin`).
pub fn materialize_rootfs(
    system_nodes: &[ApfsNode],
    cryptex_nodes: &[ApfsNode],
    rootfs_dir: impl AsRef<Path>,
) -> Result<(FsMetaIndex, MaterializeStats)> {
    let rootfs_dir = rootfs_dir.as_ref();
    fs::create_dir_all(rootfs_dir)?;

    // Merge System + Cryptex nodes by canonical guest path.
    // Cryptex nodes are mounted both under `/System/Cryptexes/OS/...` and overlaid onto `/System/...`
    // if not already present (matching macOS dyld / SystemOS layout).
    let mut merged: BTreeMap<String, ApfsNode> = BTreeMap::new();
    for node in system_nodes {
        let norm = normalize_guest_path(&node.path);
        let mut n = node.clone();
        n.path = norm.clone();
        merged.insert(norm, n);
    }
    for node in cryptex_nodes {
        let norm = normalize_guest_path(&node.path);
        if norm == "/" {
            continue;
        }
        let cryptex_path = format!("/System/Cryptexes/OS{norm}");
        let mut cn = node.clone();
        cn.path = cryptex_path.clone();
        merged.insert(cryptex_path, cn);

        // Also overlay Cryptex `/System/Library/dyld/...` or top-level `/System/...` when absent
        if norm.starts_with("/System/") && !merged.contains_key(&norm) {
            let mut overlay = node.clone();
            overlay.path = norm.clone();
            merged.insert(norm, overlay);
        }
    }

    // Track case-insensitive host paths per parent directory to avoid NTFS collisions.
    // Key: (parent_host_rel_lower, segment_lower) -> original guest segment
    let mut used_host_names: HashMap<(String, String), String> = HashMap::new();
    // Map canonical guest directory path -> allocated host relative path
    let mut dir_host_map: HashMap<String, String> = HashMap::new();
    dir_host_map.insert("/".to_string(), String::new());

    let mut entries = Vec::with_capacity(merged.len());
    let mut stats = MaterializeStats::default();

    // Ensure directories are processed in depth order so parent host paths are resolved first.
    let mut ordered: Vec<ApfsNode> = merged.into_values().collect();
    ordered.sort_by(|a, b| {
        let da = a.path.matches('/').count();
        let db = b.path.matches('/').count();
        da.cmp(&db).then_with(|| a.path.cmp(&b.path))
    });

    for node in ordered {
        stats.total_entries += 1;

        if node.path == "/" {
            stats.dirs += 1;
            entries.push(FsMetaEntry {
                guest_path: "/".to_string(),
                host_rel_path: String::new(),
                symlink_target: String::new(),
                mode: node.mode,
                uid: node.uid,
                gid: node.gid,
                bsd_flags: node.bsd_flags,
                size: 0,
                xattrs: node.xattrs,
            });
            continue;
        }

        if node.is_symlink() {
            stats.symlinks += 1;
            entries.push(FsMetaEntry {
                guest_path: node.path.clone(),
                host_rel_path: String::new(),
                symlink_target: node.symlink_target.unwrap_or_default(),
                mode: node.mode,
                uid: node.uid,
                gid: node.gid,
                bsd_flags: node.bsd_flags,
                size: node.size,
                xattrs: node.xattrs,
            });
            continue;
        }

        let (parent_guest, seg) = split_parent(&node.path);
        let parent_host_rel = resolve_or_create_parent_host_rel(
            parent_guest,
            &mut dir_host_map,
            &mut used_host_names,
            rootfs_dir,
        )?;

        let parent_key = parent_host_rel.to_ascii_lowercase();
        let seg_lower = seg.to_ascii_lowercase();
        let collision = used_host_names
            .get(&(parent_key.clone(), seg_lower.clone()))
            .is_some_and(|existing| existing != seg);

        let host_seg = if collision || needs_windows_sanitization(seg) {
            stats.remapped_host_names += 1;
            sanitize_segment(seg, Some(&node.path))
        } else {
            seg.to_string()
        };

        used_host_names.insert((parent_key, host_seg.to_ascii_lowercase()), seg.to_string());

        let host_rel_path = if parent_host_rel.is_empty() {
            host_seg
        } else {
            format!("{parent_host_rel}/{host_seg}")
        };
        let host_abs: PathBuf = rootfs_dir.join(&host_rel_path);

        if node.is_dir() {
            stats.dirs += 1;
            fs::create_dir_all(&host_abs)?;
            dir_host_map.insert(node.path.clone(), host_rel_path.clone());
        } else if node.is_file() {
            stats.files += 1;
            if let Some(p) = host_abs.parent() {
                fs::create_dir_all(p)?;
            }
            let mut f = File::create(&host_abs)?;
            f.write_all(&node.data)?;
        }

        entries.push(FsMetaEntry {
            guest_path: node.path,
            host_rel_path,
            symlink_target: String::new(),
            mode: node.mode,
            uid: node.uid,
            gid: node.gid,
            bsd_flags: node.bsd_flags,
            size: node.size,
            xattrs: node.xattrs,
        });
    }

    entries.sort_by(|a, b| a.guest_path.cmp(&b.guest_path));
    Ok((FsMetaIndex { entries }, stats))
}

fn split_parent(guest_path: &str) -> (&str, &str) {
    match guest_path.rfind('/') {
        Some(0) => ("/", &guest_path[1..]),
        Some(idx) => (&guest_path[..idx], &guest_path[idx + 1..]),
        None => ("/", guest_path),
    }
}

fn resolve_or_create_parent_host_rel(
    parent_guest: &str,
    dir_host_map: &mut HashMap<String, String>,
    used_host_names: &mut HashMap<(String, String), String>,
    rootfs_dir: &Path,
) -> Result<String> {
    if let Some(existing) = dir_host_map.get(parent_guest) {
        return Ok(existing.clone());
    }
    let (gp, seg) = split_parent(parent_guest);
    let gp_host = resolve_or_create_parent_host_rel(gp, dir_host_map, used_host_names, rootfs_dir)?;
    let host_seg = if needs_windows_sanitization(seg) {
        sanitize_segment(seg, Some(parent_guest))
    } else {
        seg.to_string()
    };
    used_host_names.insert(
        (gp_host.to_ascii_lowercase(), host_seg.to_ascii_lowercase()),
        seg.to_string(),
    );
    let host_rel = if gp_host.is_empty() {
        host_seg
    } else {
        format!("{gp_host}/{host_seg}")
    };
    fs::create_dir_all(rootfs_dir.join(&host_rel))?;
    dir_host_map.insert(parent_guest.to_string(), host_rel.clone());
    Ok(host_rel)
}
