use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::cache::arm64e_rewrite::{
    InstructionPatch, RewriteStats, find_macho64_code_sections, rewrite_code_slice,
    write_cache_patches,
};
use crate::error::{FwprepError, Result};

const DYLD_CACHE_MAGIC_PREFIX: &[u8] = b"dyld_v1 ";

/// Parsed `dyld_cache_header` fields needed for subcaches, slide info, and image enumeration.
#[derive(Debug, Clone)]
pub struct DyldCacheHeader {
    pub magic: String,
    pub mapping_offset: u32,
    pub mapping_count: u32,
    pub images_offset: u32,
    pub images_count: u32,
    pub dyld_base_address: u64,
    pub uuid: [u8; 16],
    pub shared_region_size: u64,
    pub mapping_with_slide_offset: u32,
    pub mapping_with_slide_count: u32,
    pub subcache_array_offset: u32,
    pub subcache_array_count: u32,
    pub images_text_offset: u64,
    pub images_text_count: u64,
    pub dynamic_data_offset: u64,
    pub dynamic_data_max_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DyldCacheMappingAndSlide {
    pub address: u64,
    pub size: u64,
    pub file_offset: u64,
    pub slide_info_file_offset: u64,
    pub slide_info_file_size: u64,
    pub flags: u64,
    pub max_prot: u32,
    pub init_prot: u32,
}

/// Key encoded in an authenticated shared-cache rebase record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePointerKey {
    InstructionA,
    InstructionB,
    DataA,
    DataB,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePointerAuth {
    pub key: CachePointerKey,
    pub diversity: u16,
    pub address_diversity: bool,
}

/// Slide chains retained in the original cache, before preparation rebases the words.
#[derive(PartialEq, Eq)]
pub struct Arm64eSlide {
    version: u32,
    pub page_size: usize,
    page_starts: Box<[u16]>,
    value_add: u64,
}

impl Arm64eSlide {
    pub fn parse(cache: &[u8], mapping: &DyldCacheMappingAndSlide) -> Result<Option<Self>> {
        if mapping.slide_info_file_size == 0 {
            return Ok(None);
        }
        let start = mapping.slide_info_file_offset as usize;
        let end = start
            .checked_add(mapping.slide_info_file_size as usize)
            .ok_or_else(|| FwprepError::invalid("dsc-slide", "slide info extent overflows"))?;
        let slide = cache
            .get(start..end)
            .filter(|bytes| start != 0 && bytes.len() >= 4)
            .ok_or_else(|| FwprepError::invalid("dsc-slide", "truncated slide info"))?;
        Self::parse_table(slide, mapping)
    }

    fn parse_table(slide: &[u8], mapping: &DyldCacheMappingAndSlide) -> Result<Option<Self>> {
        let version = read_u32(slide, 0);
        match version {
            2 => return Ok(None), // V2 has no authenticated pointers.
            3 | 5 => {}
            _ => {
                return Err(FwprepError::unsupported(
                    "dsc-slide",
                    format!("version {version}"),
                ));
            }
        }
        if slide.len() < 24 {
            return Err(FwprepError::invalid(
                "dsc-slide",
                "truncated arm64e slide header",
            ));
        }
        let page_size = read_u32(slide, 4) as usize;
        let count = read_u32(slide, 8) as usize;
        if !matches!(page_size, 4096 | 16384)
            || count > (slide.len() - 24) / 2
            || count as u64 > mapping.size / page_size as u64
        {
            return Err(FwprepError::invalid(
                "dsc-slide",
                "invalid arm64e slide page table",
            ));
        }
        Ok(Some(Self {
            version,
            page_size,
            page_starts: slide[24..24 + count * 2]
                .chunks_exact(2)
                .map(|entry| u16::from_le_bytes([entry[0], entry[1]]))
                .collect(),
            value_add: read_u64(slide, 16),
        }))
    }

    pub fn page_count(&self) -> usize {
        self.page_starts.len()
    }

    pub fn has_chain(&self, page: usize) -> bool {
        self.page_starts
            .get(page)
            .is_some_and(|&start| start != u16::MAX)
    }

    /// Visit the relocated value and authentication recipe for each word of an original page.
    pub fn visit_page(
        &self,
        page: usize,
        original: &[u8],
        mut visit: impl FnMut(usize, u64, Option<CachePointerAuth>) -> Result<()>,
    ) -> Result<()> {
        if !self.has_chain(page) {
            return Ok(());
        }
        let mut offset = self.page_starts[page] as usize;
        loop {
            let bytes = original
                .get(offset..offset + 8)
                .filter(|_| offset + 8 <= self.page_size)
                .ok_or_else(|| FwprepError::invalid("dsc-slide", "arm64e chain leaves its page"))?;
            let word = u64::from_le_bytes(bytes.try_into().unwrap());
            let (target, auth, next) = self.decode(word)?;
            visit(offset, target, auth)?;
            if next == 0 {
                return Ok(());
            }
            offset += next * 8;
        }
    }

    fn decode(&self, word: u64) -> Result<(u64, Option<CachePointerAuth>, usize)> {
        let authenticated = word >> 63 != 0;
        let target_offset = |bits: u32| word & ((1u64 << bits) - 1);
        let add_address = |offset| {
            self.value_add
                .checked_add(offset)
                .ok_or_else(|| FwprepError::invalid("dsc-slide", "arm64e target overflows"))
        };
        let (target, diversity_bit, key, next) = if self.version == 3 {
            let key = match (word >> 49) & 3 {
                0 => CachePointerKey::InstructionA,
                1 => CachePointerKey::InstructionB,
                2 => CachePointerKey::DataA,
                _ => CachePointerKey::DataB,
            };
            let target = if authenticated {
                add_address(target_offset(32))?
            } else {
                target_offset(43) | (((word >> 43) & 0xff) << 56)
            };
            (target, 32, key, (word >> 51) & 0x7ff)
        } else {
            let key = if (word >> 51) & 1 != 0 {
                CachePointerKey::DataA
            } else {
                CachePointerKey::InstructionA
            };
            let mut target = add_address(target_offset(34))?;
            if !authenticated {
                target |= ((word >> 34) & 0xff) << 56;
            }
            (target, 34, key, (word >> 52) & 0x7ff)
        };
        let auth = authenticated.then(|| CachePointerAuth {
            key,
            diversity: (word >> diversity_bit) as u16,
            address_diversity: (word >> (diversity_bit + 16)) & 1 != 0,
        });
        Ok((target, auth, next as usize))
    }
}

#[derive(Debug, Clone)]
pub struct DyldSubcacheEntry {
    pub uuid: [u8; 16],
    pub cache_vm_offset: u64,
    pub file_suffix: String,
}

#[derive(Debug, Clone)]
pub struct DyldImageInfo {
    pub address: u64,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct SubcacheReport {
    pub filename: String,
    pub uuid: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub rebased_pointers: u64,
}

#[derive(Debug, Clone)]
pub struct CachePrepReport {
    pub main_cache_name: String,
    pub main_uuid: String,
    pub shared_region_start: u64,
    pub subcaches: Vec<SubcacheReport>,
    pub total_rebased_pointers: u64,
    pub rewrite_stats: RewriteStats,
    pub total_patches: usize,
}

pub fn format_uuid(uuid: &[u8; 16]) -> String {
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15]
    )
}

pub fn parse_cache_header(buf: &[u8]) -> Result<DyldCacheHeader> {
    if buf.len() < 0x100 || !buf.starts_with(DYLD_CACHE_MAGIC_PREFIX) {
        return Err(FwprepError::invalid(
            "dsc",
            "missing 'dyld_v1 ' magic in shared cache header",
        ));
    }
    let magic_end = buf[..16].iter().position(|&b| b == 0).unwrap_or(16);
    let magic = String::from_utf8_lossy(&buf[..magic_end])
        .trim()
        .to_string();

    let mapping_offset = read_u32(buf, 0x10);
    let mapping_count = read_u32(buf, 0x14);
    let images_offset_old = read_u32(buf, 0x18);
    let images_count_old = read_u32(buf, 0x1C);
    let dyld_base_address = read_u64(buf, 0x20);

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&buf[0x58..0x68]);

    let images_text_count = if buf.len() >= 0xC0 {
        read_u64(buf, 0xB0)
    } else {
        0
    };
    let images_text_offset = if buf.len() >= 0xC0 {
        read_u64(buf, 0xB8)
    } else {
        0
    };

    // Newer dyld_cache_header fields (checked against mapping_offset so older/shorter headers remain safe)
    let hdr_limit = (mapping_offset as usize).min(buf.len());
    let shared_region_size = if hdr_limit >= 0xF0 {
        read_u64(buf, 0xE8)
    } else {
        0
    };
    let mapping_with_slide_offset = if hdr_limit >= 0x140 {
        read_u32(buf, 0x138)
    } else {
        0
    };
    let mapping_with_slide_count = if hdr_limit >= 0x140 {
        read_u32(buf, 0x13C)
    } else {
        0
    };

    // Standard dyld_cache_header layout:
    // - 0x188: subCacheArrayOffset (u32)
    // - 0x18C: subCacheArrayCount (u32)
    // - 0x1C0: imagesOffset (u32)
    // - 0x1C4: imagesCount (u32)
    // - 0x1F0: dynamicDataOffset (u64)
    // - 0x1F8: dynamicDataMaxSize (u64)
    let subcache_array_offset = if hdr_limit >= 0x190 {
        read_u32(buf, 0x188)
    } else {
        0
    };
    let subcache_array_count = if hdr_limit >= 0x190 {
        read_u32(buf, 0x18C)
    } else {
        0
    };

    let (images_offset, images_count) = if hdr_limit >= 0x1C8 && read_u32(buf, 0x1C4) > 0 {
        (read_u32(buf, 0x1C0), read_u32(buf, 0x1C4))
    } else if images_count_old > 0 {
        (images_offset_old, images_count_old)
    } else {
        (0, 0)
    };

    let dynamic_data_offset = if hdr_limit >= 0x1F8 {
        read_u64(buf, 0x1F0)
    } else {
        0
    };
    let dynamic_data_max_size = if hdr_limit >= 0x200 {
        read_u64(buf, 0x1F8)
    } else {
        0
    };

    Ok(DyldCacheHeader {
        magic,
        mapping_offset,
        mapping_count,
        images_offset,
        images_count,
        dyld_base_address,
        uuid,
        shared_region_size,
        mapping_with_slide_offset,
        mapping_with_slide_count,
        subcache_array_offset,
        subcache_array_count,
        images_text_offset,
        images_text_count,
        dynamic_data_offset,
        dynamic_data_max_size,
    })
}

pub fn parse_mappings_with_slide(
    buf: &[u8],
    hdr: &DyldCacheHeader,
) -> Result<Vec<DyldCacheMappingAndSlide>> {
    let mut out = Vec::new();
    if hdr.mapping_with_slide_count > 0 && hdr.mapping_with_slide_offset > 0 {
        let base = hdr.mapping_with_slide_offset as usize;
        for i in 0..hdr.mapping_with_slide_count as usize {
            let off = base + i * 56;
            if off + 56 > buf.len() {
                return Err(FwprepError::invalid(
                    "dsc",
                    "truncated mapping_with_slide_info",
                ));
            }
            out.push(DyldCacheMappingAndSlide {
                address: read_u64(buf, off),
                size: read_u64(buf, off + 8),
                file_offset: read_u64(buf, off + 16),
                slide_info_file_offset: read_u64(buf, off + 24),
                slide_info_file_size: read_u64(buf, off + 32),
                flags: read_u64(buf, off + 40),
                max_prot: read_u32(buf, off + 48),
                init_prot: read_u32(buf, off + 52),
            });
        }
    } else {
        let base = hdr.mapping_offset as usize;
        for i in 0..hdr.mapping_count as usize {
            let off = base + i * 32;
            if off + 32 > buf.len() {
                return Err(FwprepError::invalid("dsc", "truncated mapping_info"));
            }
            out.push(DyldCacheMappingAndSlide {
                address: read_u64(buf, off),
                size: read_u64(buf, off + 8),
                file_offset: read_u64(buf, off + 16),
                slide_info_file_offset: 0,
                slide_info_file_size: 0,
                flags: 0,
                max_prot: read_u32(buf, off + 24),
                init_prot: read_u32(buf, off + 28),
            });
        }
    }
    Ok(out)
}

pub fn parse_subcache_entries(buf: &[u8], hdr: &DyldCacheHeader) -> Result<Vec<DyldSubcacheEntry>> {
    let mut out = Vec::new();
    if hdr.subcache_array_count == 0 || hdr.subcache_array_offset == 0 {
        return Ok(out);
    }
    let base = hdr.subcache_array_offset as usize;
    let count = hdr.subcache_array_count as usize;
    // Detect v2 (56 bytes: uuid[16] + cacheVMOffset[8] + fileSuffix[32]) vs v1 (24 bytes: uuid[16] + cacheVMOffset[8])
    let is_v2 = base + count * 56 <= buf.len() && buf[base + 24..base + 56].first() == Some(&b'.');
    let stride = if is_v2 { 56 } else { 24 };

    for i in 0..count {
        let off = base + i * stride;
        if off + stride > buf.len() {
            return Err(FwprepError::invalid("dsc", "truncated subcache_entry"));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buf[off..off + 16]);
        let cache_vm_offset = read_u64(buf, off + 16);
        let file_suffix = if is_v2 {
            let raw = &buf[off + 24..off + 56];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            String::from_utf8_lossy(&raw[..end]).to_string()
        } else {
            format!(".{:02}", i + 1)
        };
        out.push(DyldSubcacheEntry {
            uuid,
            cache_vm_offset,
            file_suffix,
        });
    }
    Ok(out)
}

pub fn parse_images(buf: &[u8], hdr: &DyldCacheHeader) -> Result<Vec<DyldImageInfo>> {
    let mut out = Vec::new();
    if hdr.images_count == 0 || hdr.images_offset == 0 {
        return Ok(out);
    }
    let base = hdr.images_offset as usize;
    for i in 0..hdr.images_count as usize {
        let off = base + i * 32;
        if off + 32 > buf.len() {
            break;
        }
        let address = read_u64(buf, off);
        let path_off = read_u32(buf, off + 24) as usize;
        let path = if path_off < buf.len() {
            let end = buf[path_off..].iter().position(|&b| b == 0).unwrap_or(0);
            String::from_utf8_lossy(&buf[path_off..path_off + end]).to_string()
        } else {
            String::new()
        };
        out.push(DyldImageInfo { address, path });
    }
    Ok(out)
}

/// Rebase a copy of a cache file at slide zero. Retain the original in rootfs
/// so the loader can recover authentication metadata for each guest VM.
pub fn rebase_cache_file_slide0(
    file: &mut File,
    mappings: &[DyldCacheMappingAndSlide],
) -> Result<u64> {
    let mut total_rebased = 0u64;
    let file_len = file.metadata()?.len();

    for m in mappings {
        if m.slide_info_file_size == 0 {
            continue;
        }
        if m.slide_info_file_offset == 0
            || m.slide_info_file_size < 4
            || m.slide_info_file_offset
                .checked_add(m.slide_info_file_size)
                .is_none_or(|end| end > file_len)
        {
            return Err(FwprepError::invalid("dsc-slide", "truncated slide info"));
        }
        file.seek(SeekFrom::Start(m.slide_info_file_offset))?;
        let mut slide_buf = vec![0u8; m.slide_info_file_size as usize];
        file.read_exact(&mut slide_buf)?;

        let rebased = match Arm64eSlide::parse_table(&slide_buf, m)? {
            Some(slide) => apply_arm64e_slide(file, m, &slide)?,
            None => apply_slide_v2(file, m, &slide_buf)?,
        };
        total_rebased += rebased;
    }

    Ok(total_rebased)
}

/// Slide Info V2: non-authenticated delta chains.
fn apply_slide_v2(
    file: &mut File,
    mapping: &DyldCacheMappingAndSlide,
    slide: &[u8],
) -> Result<u64> {
    if slide.len() < 40 {
        return Err(FwprepError::invalid("dsc-slide", "truncated V2 header"));
    }
    let page_size = read_u32(slide, 4) as u64;
    let page_starts_offset = read_u32(slide, 8) as usize;
    let page_starts_count = read_u32(slide, 12) as usize;
    let delta_mask = read_u64(slide, 24);
    let value_add = read_u64(slide, 32);
    let delta_shift = delta_mask.trailing_zeros();

    let mut count = 0u64;
    let mut page_buf = vec![0u8; page_size as usize];

    for page_idx in 0..page_starts_count {
        let ps_off = page_starts_offset + page_idx * 2;
        if ps_off + 2 > slide.len() {
            break;
        }
        let page_start = read_u16(slide, ps_off);
        if page_start == 0xFFFF || (page_start & 0x8000) != 0 {
            continue;
        }

        let page_file_off = mapping.file_offset + (page_idx as u64) * page_size;
        file.seek(SeekFrom::Start(page_file_off))?;
        file.read_exact(&mut page_buf)?;

        let mut cur = (page_start as usize) * 4;
        loop {
            if cur + 8 > page_buf.len() {
                break;
            }
            let raw = u64::from_le_bytes(page_buf[cur..cur + 8].try_into().unwrap());
            let delta = (raw & delta_mask) >> delta_shift;
            let mut val = raw & !delta_mask;
            if val != 0 {
                val = val.wrapping_add(value_add);
            }
            page_buf[cur..cur + 8].copy_from_slice(&val.to_le_bytes());
            count += 1;

            if delta == 0 {
                break;
            }
            cur += (delta as usize) * 4;
        }

        file.seek(SeekFrom::Start(page_file_off))?;
        file.write_all(&page_buf)?;
    }

    Ok(count)
}

/// Write the same slide-zero targets that the runtime will verify against the
/// original chains. Only the guest VM can supply the per-process signatures.
fn apply_arm64e_slide(
    file: &mut File,
    mapping: &DyldCacheMappingAndSlide,
    slide: &Arm64eSlide,
) -> Result<u64> {
    let mut count = 0;
    let mut original = vec![0; slide.page_size];
    let mut rebased = vec![0; slide.page_size];
    for page in 0..slide.page_count() {
        if !slide.has_chain(page) {
            continue;
        }
        let start = mapping
            .file_offset
            .checked_add((page * slide.page_size) as u64)
            .ok_or_else(|| FwprepError::invalid("dsc-slide", "page offset overflows"))?;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut original)?;
        rebased.copy_from_slice(&original);
        slide.visit_page(page, &original, |offset, target, _| {
            rebased[offset..offset + 8].copy_from_slice(&target.to_le_bytes());
            count += 1;
            Ok(())
        })?;
        file.seek(SeekFrom::Start(start))?;
        file.write_all(&rebased)?;
    }
    Ok(count)
}

struct OpenSubcache {
    filename: String,
    out_path: PathBuf,
    header: DyldCacheHeader,
    mappings: Vec<DyldCacheMappingAndSlide>,
    file: File,
    rebased_pointers: u64,
}

impl OpenSubcache {
    fn vm_to_file_offset(&self, vm_addr: u64) -> Option<u64> {
        for m in &self.mappings {
            if vm_addr >= m.address && vm_addr < m.address + m.size {
                return Some(m.file_offset + (vm_addr - m.address));
            }
        }
        None
    }
}

/// Prepare a `dyld_shared_cache_arm64e` (plus all its `.01`, `.02`, ... subcaches):
/// 1. Copy main cache and all subcaches to `out_dir` and validate each subcache's UUID.
/// 2. Apply Slide-0 rebase (V2/V3/V5) across every subcache, stripping PAC signature metadata.
/// 3. Parse Mach-O `__TEXT` code sections of every image in the cache and rewrite PAC & TLS
///    instructions in place (strictly skipping non-code data sections).
/// 4. Write `cache_patches.bin` and compute SHA-256 digests for all output cache files.
pub fn prepare_shared_cache(
    main_cache_path: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
) -> Result<CachePrepReport> {
    prepare_shared_cache_with_options(main_cache_path, out_dir, true)
}

/// Prepare a `dyld_shared_cache_arm64e` (plus all its `.01`, `.02`, ... subcaches) with optional
/// static PAC/TLS code rewriting.
///
/// When `rewrite_code` is `false` (default for Phase 2 `x86sim/dynarmic` execution, which natively
/// executes arm64e PAuth and `TPIDR*_EL0`), only Slide-0 pointer rebasing is performed so all
/// `__TEXT` sections—including `libcorecrypto.dylib` FIPS self-test hashes—remain untouched.
/// Even when `rewrite_code` is `true`, `libcorecrypto.dylib` is always skipped.
pub fn prepare_shared_cache_with_options(
    main_cache_path: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
    rewrite_code: bool,
) -> Result<CachePrepReport> {
    let main_cache_path = main_cache_path.as_ref();
    let out_dir = out_dir.as_ref();
    fs::create_dir_all(out_dir)?;

    let main_name = main_cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FwprepError::invalid("dsc", "invalid main cache filename"))?
        .to_string();
    let src_dir = main_cache_path.parent().unwrap_or_else(|| Path::new("."));

    // Copy main cache to out_dir and parse header/mappings/subcaches/images
    let out_main_path = out_dir.join(&main_name);
    fs::copy(main_cache_path, &out_main_path)?;

    let main_hdr_bytes = read_header_prefix(&out_main_path)?;
    let main_hdr = parse_cache_header(&main_hdr_bytes)?;
    let main_mappings = parse_mappings_with_slide(&main_hdr_bytes, &main_hdr)?;
    let subcache_entries = parse_subcache_entries(&main_hdr_bytes, &main_hdr)?;
    let images = parse_images(&main_hdr_bytes, &main_hdr)?;

    let shared_region_start = main_mappings
        .first()
        .map(|m| m.address)
        .unwrap_or(main_hdr.dyld_base_address);

    let mut open_caches = Vec::with_capacity(1 + subcache_entries.len());
    open_caches.push(OpenSubcache {
        filename: main_name.clone(),
        out_path: out_main_path.clone(),
        header: main_hdr.clone(),
        mappings: main_mappings,
        file: OpenOptions::new()
            .read(true)
            .write(true)
            .open(&out_main_path)?,
        rebased_pointers: 0,
    });

    for sub in &subcache_entries {
        let sub_name = format!("{main_name}{}", sub.file_suffix);
        let src_sub = src_dir.join(&sub_name);
        if !src_sub.exists() {
            return Err(FwprepError::NotFound(format!(
                "subcache file '{}' referenced by main cache",
                src_sub.display()
            )));
        }
        let dst_sub = out_dir.join(&sub_name);
        fs::copy(&src_sub, &dst_sub)?;

        let sub_hdr_bytes = read_header_prefix(&dst_sub)?;
        let sub_hdr = parse_cache_header(&sub_hdr_bytes)?;
        if sub_hdr.uuid != sub.uuid {
            return Err(FwprepError::integrity(
                "dsc",
                format!(
                    "subcache '{}' UUID mismatch: header {} != main reference {}",
                    sub_name,
                    format_uuid(&sub_hdr.uuid),
                    format_uuid(&sub.uuid)
                ),
            ));
        }
        let sub_mappings = parse_mappings_with_slide(&sub_hdr_bytes, &sub_hdr)?;
        open_caches.push(OpenSubcache {
            filename: sub_name,
            out_path: dst_sub.clone(),
            header: sub_hdr,
            mappings: sub_mappings,
            file: OpenOptions::new().read(true).write(true).open(&dst_sub)?,
            rebased_pointers: 0,
        });
    }

    // Step 1: Slide-0 rebase across main + all subcaches
    let mut total_rebased_pointers = 0u64;
    for sc in &mut open_caches {
        let rebased = rebase_cache_file_slide0(&mut sc.file, &sc.mappings)?;
        sc.rebased_pointers = rebased;
        total_rebased_pointers += rebased;
    }

    // Step 2: Locate Mach-O code sections across all images and optionally rewrite arm64e PAC/TLS instructions.
    // Always skip libcorecrypto.dylib because its startup FIPS integrity check hashes its own __TEXT.
    let mut patches: Vec<InstructionPatch> = Vec::new();
    let mut rewrite_stats = RewriteStats::default();

    if rewrite_code {
        for img in &images {
            if img.path.contains("libcorecrypto") {
                continue;
            }
            // Find which subcache contains the image's Mach-O header
            let Some(owner_idx) = open_caches
                .iter()
                .position(|sc| sc.vm_to_file_offset(img.address).is_some())
            else {
                continue;
            };
            let hdr_file_off = open_caches[owner_idx]
                .vm_to_file_offset(img.address)
                .unwrap();

            // Read enough of the Mach-O header + load commands (up to 64 KiB, clamped to file len)
            let file_len = open_caches[owner_idx].file.metadata()?.len();
            let read_len = (64 * 1024usize).min((file_len.saturating_sub(hdr_file_off)) as usize);
            if read_len < 32 {
                continue;
            }
            let mut hdr_buf = vec![0u8; read_len];
            open_caches[owner_idx]
                .file
                .seek(SeekFrom::Start(hdr_file_off))?;
            open_caches[owner_idx].file.read_exact(&mut hdr_buf)?;

            let Ok(code_sections) = find_macho64_code_sections(&hdr_buf) else {
                continue;
            };

            for sec in code_sections {
                // Find which subcache maps sec.vm_addr (usually same subcache, may differ in split caches)
                let Some(sec_owner_idx) = open_caches
                    .iter()
                    .position(|sc| sc.vm_to_file_offset(sec.vm_addr).is_some())
                else {
                    continue;
                };
                let sec_file_off = open_caches[sec_owner_idx]
                    .vm_to_file_offset(sec.vm_addr)
                    .unwrap();
                let sec_file_len = open_caches[sec_owner_idx].file.metadata()?.len();
                if sec_file_off + sec.size > sec_file_len {
                    continue;
                }
                let mut sec_buf = vec![0u8; sec.size as usize];
                open_caches[sec_owner_idx]
                    .file
                    .seek(SeekFrom::Start(sec_file_off))?;
                open_caches[sec_owner_idx].file.read_exact(&mut sec_buf)?;

                let before = patches.len();
                rewrite_code_slice(&mut sec_buf, sec.vm_addr, &mut patches, &mut rewrite_stats);
                if patches.len() > before {
                    open_caches[sec_owner_idx]
                        .file
                        .seek(SeekFrom::Start(sec_file_off))?;
                    open_caches[sec_owner_idx].file.write_all(&sec_buf)?;
                }
            }
        }
    }

    // Flush all cache files and compute final SHA-256 digests
    let mut subcache_reports = Vec::with_capacity(open_caches.len());
    for sc in &mut open_caches {
        sc.file.flush()?;
        let size_bytes = sc.file.metadata()?.len();
        let sha256 = sha256_file(&sc.out_path)?;
        subcache_reports.push(SubcacheReport {
            filename: sc.filename.clone(),
            uuid: format_uuid(&sc.header.uuid),
            sha256,
            size_bytes,
            rebased_pointers: sc.rebased_pointers,
        });
    }

    let patches_path = out_dir.join("cache_patches.bin");
    write_cache_patches(&patches_path, &patches)?;

    Ok(CachePrepReport {
        main_cache_name: main_name,
        main_uuid: format_uuid(&main_hdr.uuid),
        shared_region_start,
        subcaches: subcache_reports,
        total_rebased_pointers,
        rewrite_stats,
        total_patches: patches.len(),
    })
}

fn read_header_prefix(path: &Path) -> Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len() as usize;
    // Read up to 4 MiB so header, mapping tables, subcache array, and image info/paths are covered
    let to_read = len.min(4 * 1024 * 1024);
    let mut buf = vec![0u8; to_read];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn sha256_file(path: impl AsRef<Path>) -> Result<String> {
    sha256_file_with_progress(path, |_| Ok(()))
}

pub(crate) fn sha256_file_with_progress(
    path: impl AsRef<Path>,
    mut consumed: impl FnMut(u64) -> Result<()>,
) -> Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        consumed(n as u64)?;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

#[inline]
fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
}

#[inline]
fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

#[inline]
fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}
