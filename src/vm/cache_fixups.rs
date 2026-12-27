use std::sync::{Arc, OnceLock};

use wsm_fwprep::cache::dsc::{Arm64eSlide, DyldCacheMappingAndSlide};
use wsm_fwprep::error::FwprepError;

use super::{AlignedPage16K, GUEST_PAGE_SIZE, MappedFile};
use crate::dynarmic::GuestPointerKeys;

type FixedPage = Result<Option<Arc<AlignedPage16K>>, Box<FwprepError>>;
// Most workers touch only a fraction of the dyld data mappings. Allocate
// the result slots one MiB of guest address space at a time, and keep the
// uncommon error payload out of every slot.
const PAGES_PER_GROUP: usize = 64;
type PageGroup = Box<[OnceLock<FixedPage>]>;

/// Per-address-space overlays for original arm64e slide chains. This backing is
/// immutable after publication and kept alive across COW and remapping.
pub(crate) struct CacheFixups {
    original: Arc<MappedFile>,
    mapping_base: u64,
    mapping_file_offset: usize,
    slide: Arm64eSlide,
    prepared: bool,
    page_count: usize,
    groups: Box<[OnceLock<PageGroup>]>,
}

impl CacheFixups {
    pub(crate) fn new(
        original: Arc<MappedFile>,
        mapping: &DyldCacheMappingAndSlide,
        slide: Arm64eSlide,
        prepared: bool,
    ) -> Self {
        let count = (slide.page_count() * slide.page_size).div_ceil(GUEST_PAGE_SIZE as usize);
        Self {
            original,
            mapping_base: mapping.address,
            mapping_file_offset: mapping.file_offset as usize,
            slide,
            prepared,
            page_count: count,
            groups: (0..count.div_ceil(PAGES_PER_GROUP))
                .map(|_| OnceLock::new())
                .collect(),
        }
    }

    pub(super) fn page(
        &self,
        address: u64,
        backing: &MappedFile,
        keys: &GuestPointerKeys,
    ) -> Result<Option<&Arc<AlignedPage16K>>, &FwprepError> {
        let relative = (address - self.mapping_base) as usize;
        let index = relative / GUEST_PAGE_SIZE as usize;
        if index >= self.page_count {
            return Ok(None);
        }
        let group = self.groups[index / PAGES_PER_GROUP]
            .get_or_init(|| (0..PAGES_PER_GROUP).map(|_| OnceLock::new()).collect());
        group[index % PAGES_PER_GROUP].get_or_init(|| {
            let result = self.relocate_page(address, relative, backing, keys).map_err(Box::new);
            if let Err(error) = &result {
                eprintln!("dyld cache page {address:#x}: {error}");
            }
            result
        })
        .as_ref()
        .map(Option::as_ref)
        .map_err(Box::as_ref)
    }

    fn relocate_page(
        &self,
        address: u64,
        relative: usize,
        backing: &MappedFile,
        keys: &GuestPointerKeys,
    ) -> Result<Option<Arc<AlignedPage16K>>, FwprepError> {
        let file_offset = self.mapping_file_offset + relative;
        let slide_page = relative / self.slide.page_size;
        let page_size = GUEST_PAGE_SIZE as usize;
        let mut fixed = None;
        for part in 0..page_size / self.slide.page_size {
            if !self.slide.has_chain(slide_page + part) {
                continue;
            }
            let part_offset = part * self.slide.page_size;
            let start = file_offset + part_offset;
            let original = self
                .original
                .as_slice()
                .get(start..start + self.slide.page_size)
                .ok_or_else(|| FwprepError::invalid("dsc-slide", "missing original cache page"))?;
            self.slide
                .visit_page(slide_page + part, original, |offset, target, auth| {
                    let offset = part_offset + offset;
                    let value = if let Some(auth) = auth {
                        if self.prepared
                            && backing
                                .as_slice()
                                .get(file_offset + offset..file_offset + offset + 8)
                                != Some(target.to_le_bytes().as_slice())
                        {
                            return Err(FwprepError::integrity(
                                "dsc-slide",
                                format!(
                                    "prepared pointer at {:#x} differs from its original rebase",
                                    address + offset as u64
                                ),
                            ));
                        }
                        keys.sign_cache_pointer(target, address + offset as u64, auth)
                            .ok_or_else(|| {
                                FwprepError::invalid("dsc-slide", "invalid authenticated target")
                            })?
                    } else if self.prepared {
                        return Ok(());
                    } else {
                        target
                    };
                    let page = fixed.get_or_insert_with(|| {
                        let end = (file_offset + page_size).min(backing.len());
                        AlignedPage16K::from_slice(&backing.as_slice()[file_offset..end])
                    });
                    Arc::get_mut(page).unwrap().as_mut_slice()[offset..offset + 8]
                        .copy_from_slice(&value.to_le_bytes());
                    Ok(())
                })?;
        }
        Ok(fixed)
    }
}
