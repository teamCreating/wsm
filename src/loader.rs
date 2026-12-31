//! Mach-O 64 / Fat binary loader, `dyld_shared_cache` pre-mapper (with Dynamic Region v4),
//! Commpage mapper, and `dyld4` `KernelArgs` initial stack builder.

use std::fs;
use std::path::Path;

#[cfg(all(windows, target_arch = "x86_64"))]
use wsm_fwprep::cache::dsc::{Arm64eSlide, DyldCacheMappingAndSlide};
use wsm_fwprep::cache::dsc::{
    format_uuid, parse_cache_header, parse_mappings_with_slide, parse_subcache_entries,
};

use crate::commpage::{
    COMMPAGE_PAGE_SIZE, COMMPAGE_RO_BASE, COMMPAGE_RW_BASE, HostClock, build_commpage_image,
};
use crate::vfs::{GUEST_DEV_ROOTFS, GuestVfs};
use crate::vm::{
    GUEST_PAGE_SIZE, MAIN_STACK_BASE, MAIN_STACK_GUARD, MAIN_STACK_SIZE, MAIN_STACK_TOP, PROT_NONE,
    PROT_READ, PROT_WRITE, VmSpace, align_down_16k, align_up_16k,
};

pub const MH_MAGIC_64: u32 = 0xFEED_FACF;
pub const FAT_MAGIC: u32 = 0xCAFE_BABE;
pub const FAT_CIGAM: u32 = 0xBEBA_FECA;
pub const FAT_MAGIC_64: u32 = 0xCAFE_BABF;
pub const FAT_CIGAM_64: u32 = 0xBFBA_FECA;

pub const CPU_TYPE_ARM64: u32 = 0x0100_000C;
pub const CPU_SUBTYPE_ARM64_ALL: u32 = 0;
pub const CPU_SUBTYPE_ARM64E: u32 = 2;

pub const LC_UNIXTHREAD: u32 = 0x05;
pub const LC_LOAD_DYLINKER: u32 = 0x0E;
pub const LC_SEGMENT_64: u32 = 0x19;
pub const LC_UUID: u32 = 0x1B;
pub const LC_CODE_SIGNATURE: u32 = 0x1D;
pub const LC_MAIN: u32 = 0x8000_0028;

pub const DEFAULT_EXE_BASE: u64 = 0x1_0000_0000;
pub const DEFAULT_DYLD_BASE: u64 = 0x1_0400_0000;

#[derive(Debug, Clone)]
pub struct MachoSegment {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: u32,
    pub initprot: u32,
}

#[derive(Debug, Clone)]
pub struct ParsedMacho {
    pub slice_offset: usize,
    pub slice_size: usize,
    pub cputype: u32,
    pub cpusubtype: u32,
    pub filetype: u32,
    pub flags: u32,
    pub segments: Vec<MachoSegment>,
    pub dylinker: Option<String>,
    pub unixthread_pc: Option<u64>,
    pub main_entryoff: Option<u64>,
    pub uuid: Option<[u8; 16]>,
    pub all_image_infos_vmaddr: Option<u64>,
    pub all_image_infos_size: u64,
}

/// Result of loading an executable + `/usr/lib/dyld` + `dyld_shared_cache` + Commpage into `VmSpace`.
#[derive(Debug, Clone)]
pub struct LoadedImage {
    pub entry_pc: u64,
    pub initial_sp: u64,
    pub exe_mh_addr: u64,
    pub dyld_mh_addr: Option<u64>,
    pub dyld_all_image_infos: u64,
    pub dyld_all_image_infos_size: u64,
    pub shared_cache_base: Option<u64>,
    pub shared_cache_size: u64,
    pub canonical_exe_path: String,
}

/// Extract the best ARM64 slice from a Fat (Universal) or Thin Mach-O 64 buffer,
/// preferring `CPU_SUBTYPE_ARM64E (2)` and falling back to `CPU_SUBTYPE_ARM64_ALL (0)`.
pub fn select_arm64_slice(data: &[u8]) -> Result<(usize, usize), String> {
    if data.len() < 32 {
        return Err("Mach-O file too short".into());
    }
    let magic_le = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if magic_le == MH_MAGIC_64 {
        return Ok((0, data.len()));
    }
    let magic_be = u32::from_be_bytes(data[0..4].try_into().unwrap());
    if magic_be == FAT_MAGIC || magic_le == FAT_CIGAM {
        let nfat = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        let mut fallback = None;
        for i in 0..nfat {
            let off = 8 + i * 20;
            if off + 20 > data.len() {
                break;
            }
            let cputype = u32::from_be_bytes(data[off..off + 4].try_into().unwrap());
            let cpusubtype =
                u32::from_be_bytes(data[off + 4..off + 8].try_into().unwrap()) & 0x00FF_FFFF;
            let slice_off =
                u32::from_be_bytes(data[off + 8..off + 12].try_into().unwrap()) as usize;
            let slice_size =
                u32::from_be_bytes(data[off + 12..off + 16].try_into().unwrap()) as usize;
            if cputype == CPU_TYPE_ARM64
                && slice_off
                    .checked_add(slice_size)
                    .is_some_and(|end| end <= data.len())
            {
                if cpusubtype == CPU_SUBTYPE_ARM64E {
                    return Ok((slice_off, slice_size));
                }
                if fallback.is_none() || cpusubtype == CPU_SUBTYPE_ARM64_ALL {
                    fallback = Some((slice_off, slice_size));
                }
            }
        }
        return fallback.ok_or_else(|| "no ARM64/arm64e slice in Fat Mach-O".into());
    }
    if magic_be == FAT_MAGIC_64 || magic_le == FAT_CIGAM_64 {
        let nfat = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        let mut fallback = None;
        for i in 0..nfat {
            let off = 8 + i * 32;
            if off + 32 > data.len() {
                break;
            }
            let cputype = u32::from_be_bytes(data[off..off + 4].try_into().unwrap());
            let cpusubtype =
                u32::from_be_bytes(data[off + 4..off + 8].try_into().unwrap()) & 0x00FF_FFFF;
            let slice_off =
                u64::from_be_bytes(data[off + 8..off + 16].try_into().unwrap()) as usize;
            let slice_size =
                u64::from_be_bytes(data[off + 16..off + 24].try_into().unwrap()) as usize;
            if cputype == CPU_TYPE_ARM64
                && slice_off
                    .checked_add(slice_size)
                    .is_some_and(|end| end <= data.len())
            {
                if cpusubtype == CPU_SUBTYPE_ARM64E {
                    return Ok((slice_off, slice_size));
                }
                if fallback.is_none() || cpusubtype == CPU_SUBTYPE_ARM64_ALL {
                    fallback = Some((slice_off, slice_size));
                }
            }
        }
        return fallback.ok_or_else(|| "no ARM64/arm64e slice in Fat64 Mach-O".into());
    }
    Err(format!("unsupported Mach-O magic {magic_le:#010x}"))
}

pub fn parse_macho64(data: &[u8]) -> Result<ParsedMacho, String> {
    let (slice_offset, slice_size) = select_arm64_slice(data)?;
    let slice = &data[slice_offset..slice_offset + slice_size];
    if slice.len() < 32 {
        return Err("Mach-O 64 slice shorter than header".into());
    }
    let magic = u32::from_le_bytes(slice[0..4].try_into().unwrap());
    if magic != MH_MAGIC_64 {
        return Err(format!("expected MH_MAGIC_64, got {magic:#010x}"));
    }
    let cputype = u32::from_le_bytes(slice[4..8].try_into().unwrap());
    if cputype != CPU_TYPE_ARM64 {
        return Err(format!("expected ARM64 Mach-O, got CPU type {cputype:#x}"));
    }
    let cpusubtype = u32::from_le_bytes(slice[8..12].try_into().unwrap());
    let filetype = u32::from_le_bytes(slice[12..16].try_into().unwrap());
    let ncmds = u32::from_le_bytes(slice[16..20].try_into().unwrap()) as usize;
    let sizeofcmds = u32::from_le_bytes(slice[20..24].try_into().unwrap()) as usize;
    let commands_end = 32 + sizeofcmds;
    if commands_end > slice.len() {
        return Err("truncated Mach-O load commands".into());
    }
    let flags = u32::from_le_bytes(slice[24..28].try_into().unwrap());

    let mut segments = Vec::new();
    let mut dylinker = None;
    let mut unixthread_pc = None;
    let mut main_entryoff = None;
    let mut uuid = None;
    let mut all_image_infos_vmaddr = None;
    let mut all_image_infos_size = 0;

    let mut pos = 32usize;
    for _ in 0..ncmds {
        if pos + 8 > commands_end {
            return Err("truncated Mach-O load command header".into());
        }
        let cmd = u32::from_le_bytes(slice[pos..pos + 4].try_into().unwrap());
        let cmdsize = u32::from_le_bytes(slice[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if cmdsize < 8 || pos + cmdsize > commands_end {
            return Err(format!("invalid Mach-O load command size for {cmd:#x}"));
        }
        let lc = &slice[pos..pos + cmdsize];
        match cmd {
            LC_SEGMENT_64 if lc.len() >= 72 => {
                let name = read_fixed_cstr(&lc[8..24]);
                let vmaddr = u64::from_le_bytes(lc[24..32].try_into().unwrap());
                let vmsize = u64::from_le_bytes(lc[32..40].try_into().unwrap());
                let fileoff = u64::from_le_bytes(lc[40..48].try_into().unwrap());
                let filesize = u64::from_le_bytes(lc[48..56].try_into().unwrap());
                let maxprot = u32::from_le_bytes(lc[56..60].try_into().unwrap());
                let initprot = u32::from_le_bytes(lc[60..64].try_into().unwrap());
                let nsects = u32::from_le_bytes(lc[64..68].try_into().unwrap()) as usize;
                if filesize > vmsize
                    || fileoff
                        .checked_add(filesize)
                        .is_none_or(|end| end > slice.len() as u64)
                {
                    return Err(format!("invalid or truncated Mach-O segment '{name}'"));
                }
                if initprot & !maxprot != 0 {
                    return Err(format!(
                        "initial protection exceeds maximum for segment '{name}'"
                    ));
                }

                for s in 0..nsects {
                    let soff = 72 + s * 80;
                    if soff + 80 > lc.len() {
                        return Err(format!("truncated section table in segment '{name}'"));
                    }
                    let sectname = read_fixed_cstr(&lc[soff..soff + 16]);
                    if sectname == "__all_image_info" {
                        all_image_infos_vmaddr = Some(u64::from_le_bytes(
                            lc[soff + 32..soff + 40].try_into().unwrap(),
                        ));
                        all_image_infos_size = u64::from_le_bytes(
                            lc[soff + 40..soff + 48].try_into().unwrap(),
                        );
                    }
                }

                segments.push(MachoSegment {
                    name,
                    vmaddr,
                    vmsize,
                    fileoff,
                    filesize,
                    maxprot,
                    initprot,
                });
            }
            LC_LOAD_DYLINKER if lc.len() >= 12 => {
                let str_off = u32::from_le_bytes(lc[8..12].try_into().unwrap()) as usize;
                if str_off < 12 || str_off >= lc.len() || !lc[str_off..].contains(&0) {
                    return Err("invalid LC_LOAD_DYLINKER path".into());
                }
                dylinker = Some(read_fixed_cstr(&lc[str_off..]));
            }
            LC_UNIXTHREAD if lc.len() >= 16 => {
                // cmd(4), cmdsize(4), flavor(4), count(4), arm_thread_state64_t:
                // x[29] (232B) + fp (8B) + lr (8B) + sp (8B) + pc (8B) -> pc at offset 256 in state
                let flavor = u32::from_le_bytes(lc[8..12].try_into().unwrap());
                let count = u32::from_le_bytes(lc[12..16].try_into().unwrap()) as usize;
                if 16 + count * 4 > lc.len() || (flavor == 6 && count < 68) {
                    return Err("truncated LC_UNIXTHREAD state".into());
                }
                if flavor == 6 {
                    let pc = u64::from_le_bytes(lc[16 + 256..16 + 264].try_into().unwrap());
                    unixthread_pc = Some(pc);
                }
            }
            LC_MAIN if lc.len() >= 24 => {
                let entryoff = u64::from_le_bytes(lc[8..16].try_into().unwrap());
                main_entryoff = Some(entryoff);
            }
            LC_UUID if lc.len() >= 24 => {
                let mut u = [0u8; 16];
                u.copy_from_slice(&lc[8..24]);
                uuid = Some(u);
            }
            LC_SEGMENT_64 | LC_LOAD_DYLINKER | LC_UNIXTHREAD | LC_MAIN | LC_UUID => {
                return Err(format!("truncated Mach-O load command {cmd:#x}"));
            }
            _ => {}
        }
        pos += cmdsize;
    }

    if pos != commands_end {
        return Err("Mach-O ncmds and sizeofcmds disagree".into());
    }

    Ok(ParsedMacho {
        slice_offset,
        slice_size,
        cputype,
        cpusubtype,
        filetype,
        flags,
        segments,
        dylinker,
        unixthread_pc,
        main_entryoff,
        uuid,
        all_image_infos_vmaddr,
        all_image_infos_size,
    })
}

/// Map a parsed Mach-O 64 image into `vm` with an optional 16 KiB-aligned `slide`.
/// Returns `(mh_base_addr, text_slide)`.
pub fn map_macho_into_vm(
    vm: &mut VmSpace,
    raw_bytes: &[u8],
    parsed: &ParsedMacho,
    preferred_base: Option<u64>,
) -> Result<(u64, u64), String> {
    let slice = raw_bytes
        .get(parsed.slice_offset..)
        .and_then(|data| data.get(..parsed.slice_size))
        .ok_or("truncated Mach-O slice")?;

    let text_seg = parsed
        .segments
        .iter()
        .find(|s| s.name == "__TEXT")
        .or_else(|| parsed.segments.iter().find(|s| s.name != "__PAGEZERO"))
        .ok_or("Mach-O has no loadable segments")?;

    let slide = if let Some(target) = preferred_base {
        align_up_16k(target).wrapping_sub(align_down_16k(text_seg.vmaddr))
    } else {
        0
    };

    let mut mh_addr = text_seg.vmaddr.wrapping_add(slide);
    for seg in &parsed.segments {
        if seg.name == "__PAGEZERO" || seg.vmsize == 0 {
            continue;
        }
        let seg_va = seg.vmaddr.wrapping_add(slide);
        let page_va = align_down_16k(seg_va);
        let page_off = (seg_va - page_va) as usize;
        let map_size = (page_off as u64)
            .checked_add(seg.vmsize)
            .and_then(|size| size.checked_add(GUEST_PAGE_SIZE - 1))
            .map(align_down_16k)
            .ok_or("Mach-O segment size overflow")?;

        if seg.fileoff == 0 && seg.filesize > 0 {
            mh_addr = seg_va;
        }

        // Kernel writes can populate RX pages without widening the guest's maximum protection.
        let bytes = slice
            .get(seg.fileoff as usize..)
            .and_then(|data| data.get(..seg.filesize as usize))
            .ok_or_else(|| format!("truncated Mach-O segment '{}'", seg.name))?;
        vm.map_anon_fixed(page_va, map_size, seg.initprot, seg.maxprot)?;
        if !vm.write_bytes_force(seg_va, bytes) {
            return Err(format!("cannot populate Mach-O segment '{}'", seg.name));
        }
    }

    Ok((mh_addr, slide))
}

/// Map the macOS ARM64 Commpage v3 RO (`0xFFFF_F4000`) and RW (`0xFFFF_FC000`) pages.
pub fn map_commpage(vm: &mut VmSpace, clock: &HostClock) -> Result<(), String> {
    let img = build_commpage_image(clock);
    vm.map_bytes_fixed(
        COMMPAGE_RO_BASE,
        COMMPAGE_PAGE_SIZE as u64,
        &img,
        PROT_READ,
        PROT_READ,
        false,
    )?;
    vm.map_bytes_fixed(
        COMMPAGE_RW_BASE,
        COMMPAGE_PAGE_SIZE as u64,
        &img,
        PROT_READ,
        PROT_READ,
        false,
    )?;
    Ok(())
}

/// Pre-map `dyld_shared_cache_arm64e` (plus all subcaches) at slide 0 and synthesize the
/// `dyld_data    v4` Dynamic Region header at `cache_base + header.dynamic_data_offset`.
pub fn map_shared_cache(
    vm: &mut VmSpace,
    vfs: &mut GuestVfs,
) -> Result<Option<(u64, u64)>, String> {
    Ok(map_cache_with_metadata(vm, vfs)?.map(|cache| (cache.base, cache.size)))
}

struct SharedCache {
    base: u64,
    size: u64,
    uuid: [u8; 16],
}

fn map_cache_with_metadata(
    vm: &mut VmSpace,
    vfs: &mut GuestVfs,
) -> Result<Option<SharedCache>, String> {
    let main_cache_path = find_prepared_shared_cache(vfs);
    let Some(main_cache_path) = main_cache_path else {
        return Ok(None);
    };

    let main_dir = main_cache_path.parent().unwrap_or_else(|| Path::new("."));
    let main_name = main_cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dyld_shared_cache_arm64e");

    let main_file = vfs.map_dyld_file(&main_cache_path)?;
    let main_hdr_len = main_file.len().min(4 * 1024 * 1024);
    let main_hdr = parse_cache_header(&main_file.as_slice()[..main_hdr_len])
        .map_err(|e| format!("parse main DSC header: {e}"))?;
    let main_mappings = parse_mappings_with_slide(&main_file.as_slice()[..main_hdr_len], &main_hdr)
        .map_err(|e| format!("parse main DSC mappings: {e}"))?;
    let subcaches = parse_subcache_entries(&main_file.as_slice()[..main_hdr_len], &main_hdr)
        .map_err(|e| format!("parse DSC subcaches: {e}"))?;

    let cache_base = main_mappings
        .first()
        .map(|m| m.address)
        .ok_or("main DSC has no mappings")?;

    // Resolve and validate all declared files before installing the first guest page.
    let mut files = vec![(main_name.to_owned(), main_file, main_mappings)];
    for sc in &subcaches {
        let sub_path = main_dir.join(format!("{main_name}{}", sc.file_suffix));
        let sub_file = vfs
            .map_dyld_file(&sub_path)
            .map_err(|e| format!("cannot open DSC subcache '{}': {e}", sc.file_suffix))?;
        let sub_hdr_len = sub_file.len().min(4 * 1024 * 1024);
        let sub_hdr = parse_cache_header(&sub_file.as_slice()[..sub_hdr_len])
            .map_err(|e| format!("parse subcache '{}' header: {e}", sc.file_suffix))?;
        if sub_hdr.uuid != sc.uuid {
            return Err(format!(
                "DSC subcache '{}' UUID mismatch: expected {}, got {}",
                sc.file_suffix,
                format_uuid(&sc.uuid),
                format_uuid(&sub_hdr.uuid)
            ));
        }
        let sub_mappings = parse_mappings_with_slide(&sub_file.as_slice()[..sub_hdr_len], &sub_hdr)
            .map_err(|e| format!("parse subcache '{}' mappings: {e}", sc.file_suffix))?;
        files.push((
            format!("{main_name}{}", sc.file_suffix),
            sub_file,
            sub_mappings,
        ));
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    let mut fixups = Vec::new();
    for (name, file, mappings) in &files {
        for m in mappings {
            if m.size == 0
                || m.address.checked_add(m.size).is_none()
                || m.file_offset
                    .checked_add(m.size)
                    .is_none_or(|end| end > file.len() as u64)
            {
                return Err(format!("invalid or truncated DSC mapping in '{name}'"));
            }
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        fixups.extend(cache_file_fixups(
            vfs,
            main_dir == vfs.cache_dir,
            name,
            file,
            mappings,
        )?);
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    let mut fixups = fixups.into_iter();
    let mut max_end = cache_base;
    for (_, file, mappings) in files {
        for m in mappings {
            max_end = max_end.max(m.address + m.size);
            #[cfg(all(windows, target_arch = "x86_64"))]
            if let Some(fixups) = fixups.next().unwrap() {
                vm.map_authenticated_cache(file.clone(), &m, fixups)?;
                continue;
            }
            let is_cow = (m.init_prot & PROT_WRITE) != 0;
            vm.map_file_fixed(
                m.address,
                m.size,
                file.clone(),
                m.file_offset,
                m.init_prot,
                m.max_prot,
                is_cow,
            )?;
        }
    }

    // Synthesize read-only Dynamic Region v4 (`dyld_data    v4\0`) page at `cache_base + dynamic_data_offset`.
    let guest_cache_path = "/System/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e";
    let (cache_dev, cache_ino) = vfs
        .stat_canonical_metadata(guest_cache_path)
        .map(|st| (st.dev, st.ino))
        .unwrap_or_else(|_| vfs.intern_ino(GUEST_DEV_ROOTFS, guest_cache_path));

    if main_hdr.dynamic_data_offset != 0 {
        let dyn_va = cache_base.wrapping_add(main_hdr.dynamic_data_offset);
        let mut dyn_page = [0u8; GUEST_PAGE_SIZE as usize];
        dyn_page[0..16].copy_from_slice(b"dyld_data    v4\0");
        dyn_page[16..24].copy_from_slice(&(cache_dev as u64).to_le_bytes());
        dyn_page[24..32].copy_from_slice(&cache_ino.to_le_bytes());
        let path_bytes = guest_cache_path.as_bytes();
        let path_len_nul = path_bytes.len() + 1;
        let off1: usize = 0x70;
        let off2: usize = off1 + path_len_nul;
        // Offset 0x20 / size 0x58: runtime path; offset 0x24 / size 0x5c: cache file path
        dyn_page[0x20..0x24].copy_from_slice(&(off1 as u32).to_le_bytes());
        dyn_page[0x24..0x28].copy_from_slice(&(off2 as u32).to_le_bytes());
        dyn_page[0x58..0x5c].copy_from_slice(&(path_len_nul as u32).to_le_bytes());
        dyn_page[0x5c..0x60].copy_from_slice(&(path_len_nul as u32).to_le_bytes());
        dyn_page[off1..off1 + path_bytes.len()].copy_from_slice(path_bytes);
        dyn_page[off2..off2 + path_bytes.len()].copy_from_slice(path_bytes);
        vm.map_bytes_fixed(
            dyn_va,
            GUEST_PAGE_SIZE,
            &dyn_page,
            PROT_READ,
            PROT_READ,
            false,
        )?;
        if dyn_va + GUEST_PAGE_SIZE > max_end {
            max_end = dyn_va + GUEST_PAGE_SIZE;
        }
    }

    let region_size = if main_hdr.shared_region_size > 0 {
        main_hdr.shared_region_size
    } else {
        max_end.saturating_sub(cache_base)
    };
    Ok(Some(SharedCache {
        base: cache_base,
        size: region_size,
        uuid: main_hdr.uuid,
    }))
}

fn find_prepared_shared_cache(vfs: &GuestVfs) -> Option<std::path::PathBuf> {
    let prepared = vfs.cache_dir.join("dyld_shared_cache_arm64e");
    prepared
        .exists()
        .then_some(prepared)
        .or_else(|| find_original_shared_cache(vfs))
}

fn find_original_shared_cache(vfs: &GuestVfs) -> Option<std::path::PathBuf> {
    let candidates = [
        "System/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e",
        "System/Library/dyld/dyld_shared_cache_arm64e",
        "System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e",
    ]
    .map(|relative| vfs.rootfs_dir.join(relative));
    candidates.into_iter().find(|p| p.exists())
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn cache_file_fixups(
    vfs: &mut GuestVfs,
    prepared: bool,
    name: &str,
    file: &std::sync::Arc<crate::vm::MappedFile>,
    mappings: &[DyldCacheMappingAndSlide],
) -> Result<Vec<Option<crate::vm::CacheFixups>>, String> {
    let slides = mappings
        .iter()
        .map(|mapping| {
            Arm64eSlide::parse(file.as_slice(), mapping).map_err(|error| format!("{name}: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !prepared
        && slides
            .iter()
            .zip(mappings)
            .any(|(slide, mapping)| slide.is_none() && mapping.slide_info_file_size != 0)
    {
        return Err(format!(
            "{name}: V2 slide records require a prepared shared cache"
        ));
    }
    if slides.iter().all(Option::is_none) {
        return Ok(slides.into_iter().map(|_| None).collect());
    }
    let original = if prepared {
        let path = find_original_shared_cache(vfs)
            .ok_or_else(|| {
                format!("{name}: original shared cache is required for authenticated rebases")
            })?
            .with_file_name(name);
        let original = vfs
            .map_dyld_file(&path)
            .map_err(|error| format!("open original DSC {name}: {error}"))?;
        let original_header = parse_cache_header(original.as_slice()).map_err(|e| e.to_string())?;
        let prepared_header = parse_cache_header(file.as_slice()).map_err(|e| e.to_string())?;
        if original_header.uuid != prepared_header.uuid
            || parse_mappings_with_slide(original.as_slice(), &original_header)
                .map_err(|e| e.to_string())?
                != mappings
        {
            return Err(format!(
                "{name}: original and prepared DSC UUID or mappings differ"
            ));
        }
        original
    } else {
        file.clone()
    };
    slides
        .into_iter()
        .zip(mappings)
        .map(|(slide, mapping)| {
            if mapping
                .file_offset
                .checked_add(mapping.size)
                .is_none_or(|end| end > original.len() as u64)
                || (prepared
                    && Arm64eSlide::parse(original.as_slice(), mapping)
                        .map_err(|e| e.to_string())?
                        != slide)
            {
                return Err(format!(
                    "{name}: original cache mapping or slide info does not match"
                ));
            }
            Ok(slide.map(|slide| {
                crate::vm::CacheFixups::new(original.clone(), mapping, slide, prepared)
            }))
        })
        .collect()
}

/// Full Phase 2 process loader: maps Commpage, pre-maps `dyld_shared_cache`, maps main
/// `MH_EXECUTE` and `/usr/lib/dyld`, allocates 8 MiB main stack + guard page, and writes
/// the process arguments. Only dyld receives an extra executable header pointer before argc.
pub fn load_guest_process(
    vm: &mut VmSpace,
    vfs: &mut GuestVfs,
    clock: &HostClock,
    cwd: &str,
    guest_exe_path: &str,
    argv: &[String],
    envp: &[String],
) -> Result<LoadedImage, String> {
    // 1. Map Commpage RO & RW
    map_commpage(vm, clock)?;

    // 2. Pre-map dyld_shared_cache (if present in runtime-out)
    let shared_cache = map_cache_with_metadata(vm, vfs)?;

    // 3. Allocate 8 MiB main stack + bottom 16 KiB PROT_NONE guard page
    vm.map_anon_fixed(MAIN_STACK_GUARD, GUEST_PAGE_SIZE, PROT_NONE, PROT_NONE)?;
    vm.map_anon_fixed(
        MAIN_STACK_BASE,
        MAIN_STACK_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )?;

    // 4. Resolve & load main executable (`MH_EXECUTE`)
    let exe_stat = vfs
        .stat(cwd, guest_exe_path, true)
        .map_err(|e| format!("cannot stat guest executable '{guest_exe_path}': errno {e}"))?;
    let exe_host = exe_stat
        .host_path
        .as_ref()
        .ok_or_else(|| format!("guest executable '{guest_exe_path}' has no host file"))?;
    let exe_bytes =
        fs::read(exe_host).map_err(|e| format!("read '{}': {e}", exe_host.display()))?;
    let exe_parsed = parse_macho64(&exe_bytes)?;
    let (exe_mh_addr, exe_slide) =
        map_macho_into_vm(vm, &exe_bytes, &exe_parsed, Some(DEFAULT_EXE_BASE))?;

    // 5. Load `/usr/lib/dyld` if `LC_LOAD_DYLINKER` is present
    let mut dyld_mh_addr = None;
    let mut dyld_all_image_infos = 0u64;
    let mut dyld_all_image_infos_size = 0;
    let mut dyld_dev_ino = (exe_stat.dev, exe_stat.ino);
    let entry_pc = if let Some(dylinker_path) = &exe_parsed.dylinker {
        let dyld_stat = vfs
            .stat("/", dylinker_path, true)
            .map_err(|e| format!("cannot stat dylinker '{dylinker_path}': errno {e}"))?;
        dyld_dev_ino = (dyld_stat.dev, dyld_stat.ino);
        let dyld_host = dyld_stat
            .host_path
            .as_ref()
            .ok_or_else(|| format!("dylinker '{dylinker_path}' has no host file"))?;
        let dyld_bytes =
            fs::read(dyld_host).map_err(|e| format!("read '{}': {e}", dyld_host.display()))?;
        let dyld_parsed = parse_macho64(&dyld_bytes)?;
        let (dmh, dslide) =
            map_macho_into_vm(vm, &dyld_bytes, &dyld_parsed, Some(DEFAULT_DYLD_BASE))?;
        dyld_mh_addr = Some(dmh);
        if let Some(aii) = dyld_parsed.all_image_infos_vmaddr {
            dyld_all_image_infos = aii.wrapping_add(dslide);
            dyld_all_image_infos_size = dyld_parsed.all_image_infos_size;
        }
        // dyld MUST enter via LC_UNIXTHREAD (not LC_MAIN)
        let pc = dyld_parsed
            .unixthread_pc
            .ok_or("dyld missing LC_UNIXTHREAD entry point")?;
        pc.wrapping_add(dslide)
    } else if let Some(pc) = exe_parsed.unixthread_pc {
        pc.wrapping_add(exe_slide)
    } else if let Some(entryoff) = exe_parsed.main_entryoff {
        exe_mh_addr.wrapping_add(entryoff)
    } else {
        return Err("executable has neither LC_LOAD_DYLINKER, LC_UNIXTHREAD, nor LC_MAIN".into());
    };

    // 6. Build argv, envp, and apple[] on the main stack.
    let mut apple_vars = vec![
        format!("executable_path={}", exe_stat.canonical_path),
        "ptr_munge=0x1122334455667788".to_string(),
        format!(
            "main_stack={MAIN_STACK_TOP:#x},{MAIN_STACK_SIZE:#x},{MAIN_STACK_TOP:#x},{MAIN_STACK_SIZE:#x}"
        ),
        format!("executable_file={:#x},{:#x}", exe_stat.dev, exe_stat.ino),
        format!("dyld_file={:#x},{:#x}", dyld_dev_ino.0, dyld_dev_ino.1),
        "executable_cdhash=0000000000000000000000000000000000000000".to_string(),
        "executable_boothash=0000000000000000000000000000000000000000".to_string(),
        "arm64e_abi=os".to_string(),
        "th_port=0x203".to_string(),
        "stack_guard=0x0123456789abcdef".to_string(),
        "malloc_entropy=0x1111111111111111,0x2222222222222222".to_string(),
    ];

    if let Some(cache) = &shared_cache {
        apple_vars.push(format!(
            "dyld_shared_cache_uuid={}",
            format_uuid(&cache.uuid)
        ));
    }
    let initial_sp = write_initial_stack(
        vm,
        dyld_mh_addr.map(|_| exe_mh_addr),
        argv,
        envp,
        &apple_vars,
    )?;

    Ok(LoadedImage {
        entry_pc,
        initial_sp,
        exe_mh_addr,
        dyld_mh_addr,
        dyld_all_image_infos,
        dyld_all_image_infos_size,
        shared_cache_base: shared_cache.as_ref().map(|cache| cache.base),
        shared_cache_size: shared_cache.map_or(0, |cache| cache.size),
        canonical_exe_path: exe_stat.canonical_path,
    })
}

/// Push `KernelArgs` strings and pointer arrays onto the top of the main stack with 16-byte SP alignment.
pub fn write_kernel_args_to_stack(
    vm: &mut VmSpace,
    exe_mh_addr: u64,
    argv: &[String],
    envp: &[String],
    apple: &[String],
) -> Result<u64, String> {
    write_initial_stack(vm, Some(exe_mh_addr), argv, envp, apple)
}

fn write_initial_stack(
    vm: &mut VmSpace,
    dyld_executable_header: Option<u64>,
    argv: &[String],
    envp: &[String],
    apple: &[String],
) -> Result<u64, String> {
    let mut sp = MAIN_STACK_TOP - 64;

    let mut push_cstr = |s: &str| -> Result<u64, String> {
        let bytes = s.as_bytes();
        let len = bytes.len() + 1;
        sp -= len as u64;
        if !vm.guest_write_bytes(sp, bytes) || !vm.guest_write_bytes(sp + bytes.len() as u64, &[0])
        {
            return Err("failed writing string to guest stack".into());
        }
        Ok(sp)
    };

    let mut apple_ptrs = Vec::with_capacity(apple.len());
    for a in apple {
        apple_ptrs.push(push_cstr(a)?);
    }
    let mut envp_ptrs = Vec::with_capacity(envp.len());
    for e in envp {
        envp_ptrs.push(push_cstr(e)?);
    }
    let mut argv_ptrs = Vec::with_capacity(argv.len());
    for a in argv {
        argv_ptrs.push(push_cstr(a)?);
    }

    // Align string pool end down to 16 bytes
    sp &= !15;

    // Optional dyld header, argc, and three null-terminated pointer arrays.
    let words = usize::from(dyld_executable_header.is_some())
        + 1
        + argv_ptrs.len()
        + 1
        + envp_ptrs.len()
        + 1
        + apple_ptrs.len()
        + 1;
    let total_bytes = (words * 8) as u64;
    sp = (sp - total_bytes) & !15;

    let mut cur = sp;
    let mut write_u64 = |val: u64| -> Result<(), String> {
        if !vm.guest_write_bytes(cur, &val.to_le_bytes()) {
            return Err("failed writing KernelArgs slot to guest stack".into());
        }
        cur += 8;
        Ok(())
    };

    if let Some(header) = dyld_executable_header {
        write_u64(header)?;
    }
    write_u64(argv_ptrs.len() as u64)?;
    for p in argv_ptrs {
        write_u64(p)?;
    }
    write_u64(0)?;
    for p in envp_ptrs {
        write_u64(p)?;
    }
    write_u64(0)?;
    for p in apple_ptrs {
        write_u64(p)?;
    }
    write_u64(0)?;

    Ok(sp)
}

fn read_fixed_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
