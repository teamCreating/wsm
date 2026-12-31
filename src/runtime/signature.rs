//! Read entitlement blobs from the running guest image's Mach-O slice.
//! These are guest metadata, never Windows permissions.
use super::*;
use sha2::{Digest, Sha256};
use wsm_fwprep::{manifest::PrepManifest, trust_cache::{self, Cryptex}};

const CS_OPS_STATUS: u32 = 0;
const CS_OPS_VALIDATION_CATEGORY: u32 = 17;
const CS_OPS_CDHASH: u32 = 5;
const CS_OPS_PIDOFFSET: u32 = 6;
const CS_OPS_CDHASH_WITH_INFO: u32 = 18;
const CS_OPS_BLOB: u32 = 10;
const CS_OPS_IDENTITY: u32 = 11;
const CS_OPS_TEAMID: u32 = 14;
const CS_CDHASH_LEN: usize = 20;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade0c02;
const CSSLOT_CODEDIRECTORY: u32 = 0;

struct CodeSignature<'a> {
    code: &'a [u8],
    blob: &'a [u8],
    directory: &'a [u8],
    identifier: &'a [u8],
    team: &'a [u8],
}

fn static_trust_cache(runtime: &std::path::Path) -> Option<Vec<u8>> {
    let manifest = PrepManifest::read_from_file(runtime.join("manifest.json")).ok()?;
    let expected = manifest.static_trust_cache_sha256?;
    let bytes = std::fs::read(runtime.join(trust_cache::FILENAME)).ok()?;
    trust_cache::verify_payload(&bytes, &expected).ok()?;
    Some(bytes)
}

fn cryptex_volume(path: &str) -> Option<Cryptex> {
    let relative = path.strip_prefix("/System/Volumes/Preboot/Cryptexes/")?;
    match relative.split_once('/')?.0 {
        "OS" => Some(Cryptex::System),
        "App" => Some(Cryptex::App),
        _ => None,
    }
}

fn cryptex_trust_cache(runtime: &std::path::Path, volume: Cryptex) -> Option<Vec<u8>> {
    let manifest = PrepManifest::read_from_file(runtime.join("manifest.json")).ok()?;
    let expected = manifest.cryptex_trust_cache_sha256.get(&volume)?;
    let bytes = std::fs::read(runtime.join(volume.filename())).ok()?;
    trust_cache::verify_payload(&bytes, expected).ok()?;
    Some(bytes)
}

// Only use platform metadata for a CodeDirectory listed in this firmware's
// matching cache. A path on the System volume alone does not establish identity.
fn platform_image(sig: &CodeSignature<'_>, cache: &[u8]) -> bool {
    let cd = sig.directory;
    if cd.len() < 44 || cd[36..38] != [32, 2] || !matches!(cd[39], 12 | 14) {
        return false;
    }
    let digest = Sha256::digest(cd);
    let entries = cache[24..].as_chunks::<24>().0;
    let Ok(i) = entries.binary_search_by(|e| e[..20].cmp(&digest[..20])) else {
        return false;
    };
    if entries[i][20] != cd[37] {
        return false;
    }
    let limit = be32(cd, 32).unwrap() as usize;
    let count = be32(cd, 28).unwrap() as usize;
    let page = 1usize << cd[39];
    let start = be32(cd, 16).unwrap() as usize;
    if limit == 0 || limit != sig.code.len() || count != limit.div_ceil(page) {
        return false;
    }
    let Some(hashes) = cd.get(start..start + count * 32) else {
        return false;
    };
    if !sig
        .code
        .chunks(page)
        .zip(hashes.chunks_exact(32))
        .all(|(bytes, hash)| Sha256::digest(bytes)[..] == *hash)
    {
        return false;
    }
    // Entitlements are outside the signed code pages. Their special slots
    // precede the code slots in reverse order.
    let slots = be32(cd, 24).unwrap() as usize;
    for (slot, magic) in [(5, 0xfade7171), (7, 0xfade7172)] {
        let actual = embedded_blob(sig.blob, slot, magic);
        if slots < slot as usize {
            if actual.is_some() {
                return false;
            }
            continue;
        }
        let Some(off) = start.checked_sub(slot as usize * 32) else {
            return false;
        };
        let Some(hash) = cd.get(off..off + 32) else {
            return false;
        };
        if let Some(bytes) = actual {
            if Sha256::digest(bytes)[..] != *hash {
                return false;
            }
        } else if hash != [0u8; 32] {
            return false;
        }
    }
    true
}

fn copy_token(vm: &mut VmSpace, addr: u64, len: usize, bytes: &[u8]) -> Result<(), i32> {
    // XNU csops_copy_token: a short read reports the required size in a
    // zero-magic header, including for identity and team ID requests.
    if len < 8 {
        return Err(ERANGE);
    }
    if len < bytes.len() {
        let mut header = [0u8; 8];
        header[4..].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
        if !vm.guest_write_bytes(addr, &header) {
            return Err(EFAULT);
        }
        return Err(ERANGE);
    }
    vm.guest_write_bytes(addr, bytes)
        .then_some(())
        .ok_or(EFAULT)
}

fn identity_blob(value: &[u8]) -> Option<Vec<u8>> {
    if value.is_empty() {
        return None;
    }
    let total = value.len().checked_add(9)?;
    let total_u32 = u32::try_from(total).ok()?;
    let mut output = vec![0u8; total];
    output[4..8].copy_from_slice(&total_u32.to_be_bytes());
    output[8..8 + value.len()].copy_from_slice(value);
    output[8 + value.len()] = 0;
    Some(output)
}

fn integer(bytes: &[u8], offset: usize) -> Option<[u8; 4]> {
    bytes.get(offset..offset + 4)?.try_into().ok()
}

fn blob(bytes: &[u8], expected: u32) -> Option<&[u8]> {
    let magic = u32::from_be_bytes(integer(bytes, 0)?);
    let size = u32::from_be_bytes(integer(bytes, 4)?) as usize;
    if magic != expected || size < 8 {
        return None;
    }
    bytes.get(..size)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn code_signature(data: &[u8]) -> Option<CodeSignature<'_>> {
    let (start, length) = crate::loader::select_arm64_slice(data).ok()?;
    let slice = data.get(start..start.checked_add(length)?)?;
    let ncmds = u32::from_le_bytes(slice.get(16..20)?.try_into().ok()?) as usize;
    let sizeofcmds = u32::from_le_bytes(slice.get(20..24)?.try_into().ok()?) as usize;
    let mut commands = slice.get(32usize..32usize.checked_add(sizeofcmds)?)?;
    for _ in 0..ncmds {
        let cmd = u32::from_le_bytes(commands.get(0..4)?.try_into().ok()?);
        let size = u32::from_le_bytes(commands.get(4..8)?.try_into().ok()?) as usize;
        if size < 8 || size > commands.len() {
            return None;
        }
        let command = &commands[..size];
        commands = &commands[size..];
        if cmd != crate::loader::LC_CODE_SIGNATURE {
            continue;
        }
        let offset = u32::from_le_bytes(command.get(8..12)?.try_into().ok()?) as usize;
        let length = u32::from_le_bytes(command.get(12..16)?.try_into().ok()?) as usize;
        let signature = blob(
            slice.get(offset..offset.checked_add(length)?)?,
            CSMAGIC_EMBEDDED_SIGNATURE,
        )?;
        let count = be32(signature, 8)? as usize;
        for index in 0..count {
            let at = 12usize.checked_add(index.checked_mul(8)?)?;
            if be32(signature, at)? != CSSLOT_CODEDIRECTORY {
                continue;
            }
            let directory_offset = be32(signature, at + 4)? as usize;
            let directory = blob(signature.get(directory_offset..)?, CSMAGIC_CODEDIRECTORY)?;
            let identifier_offset = be32(directory, 20)? as usize;
            let name = directory.get(identifier_offset..)?;
            let identifier = name.get(..name.iter().position(|&b| b == 0)?)?;
            let team = be32(directory, 48)
                .filter(|&offset| offset != 0 && be32(directory, 8) >= Some(0x20200))
                .and_then(|offset| directory.get(offset as usize..))
                .and_then(|bytes| bytes.get(..bytes.iter().position(|&b| b == 0)?))
                .unwrap_or(&[]);
            return Some(CodeSignature {
                code: &slice[..offset],
                blob: signature,
                directory,
                identifier,
                team,
            });
        }
    }
    None
}

fn embedded_blob(signature: &[u8], slot: u32, magic: u32) -> Option<&[u8]> {
    let count = be32(signature, 8)? as usize;
    for item in signature.get(12..12 + 8 * count)?.chunks_exact(8) {
        if be32(item, 0)? == slot {
            return blob(signature.get(be32(item, 4)? as usize..)?, magic);
        }
    }
    None
}

fn entitlements(data: &[u8], der: bool) -> Option<&[u8]> {
    let sig = code_signature(data)?;
    let (slot, magic) = if der {
        (7, 0xfade7172)
    } else {
        (5, 0xfade7171)
    };
    embedded_blob(sig.blob, slot, magic)
}

// Bind grants before the first instruction of each image. Only an immutable
// System executable can qualify. Do not resolve guest symlinks again here.
pub(super) fn storage_classes(vfs: &mut GuestVfs, image: &LoadedImage) -> Vec<String> {
    let path = &image.canonical_exe_path;
    if vfs.data_overlay_host_path(path).is_some() || crate::vfs::vault_root(path).is_some() {
        return vec![];
    }
    let Ok(st) = vfs.stat_canonical(path) else {
        return vec![];
    };
    if st.dev != crate::vfs::GUEST_DEV_ROOTFS || st.size > 128 << 20 {
        return vec![];
    }
    let Some(file) = st.host_path.and_then(|p| std::fs::read(p).ok()) else {
        return vec![];
    };
    let Some(sig) = code_signature(&file) else {
        return vec![];
    };
    let Some(xml) = embedded_blob(sig.blob, 5, 0xfade7171) else {
        return vec![];
    };
    let Ok(plist::Value::Dictionary(fields)) = plist::Value::from_reader_xml(&xml[8..]) else {
        return vec![];
    };
    let grants: Vec<_> = fields
        .iter()
        .filter_map(|(key, value)| {
            let class = key.strip_prefix("com.apple.rootless.storage.")?;
            (value.as_boolean() == Some(true)
                && class.ends_with(".dv")
                && class.len() < 256
                && class
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')))
            .then(|| class.to_owned())
        })
        .collect();
    if !grants.is_empty()
        && static_trust_cache(&vfs.runtime_dir).is_some_and(|c| platform_image(&sig, &c))
    {
        grants
    } else {
        vec![]
    }
}

impl DarwinProcess {
    // Cryptex executables are indexed firmware too. Their canonical paths
    // reside on Preboot, even when launched through /System/Library. Read
    // the original metadata without inferring platform trust from the mount.
    fn signature_image(&mut self, pid: u32) -> Result<(Option<Cryptex>, Vec<u8>), i32> {
        let (image, _, _) = self.ipc.image(pid).ok_or(3)?;
        let st = self.vfs.stat("/", &image, true)?;
        let volume = match st.dev {
            crate::vfs::GUEST_DEV_ROOTFS => None,
            crate::vfs::GUEST_DEV_PREBOOT => Some(cryptex_volume(&st.canonical_path).ok_or(ENOENT)?),
            _ => return Err(ENOENT),
        };
        if st.size > 128 << 20 {
            return Err(ENOENT);
        }
        let bytes = std::fs::read(st.host_path.ok_or(ENOENT)?).map_err(files::errno)?;
        Ok((volume, bytes))
    }

    /// Only the current, verified guest image can authorize a task-token
    /// conversion. Never consult a caller-supplied path or Data overlay.
    pub(super) fn can_resolve_control_token(&mut self) -> bool {
        let Ok(st) = self.vfs.stat("/", &self.loaded.canonical_exe_path, true) else {
            return false;
        };
        if st.dev != crate::vfs::GUEST_DEV_ROOTFS || st.size > 128 << 20 {
            return false;
        }
        let Some(file) = st.host_path.and_then(|p| std::fs::read(p).ok()) else {
            return false;
        };
        let Some(sig) = code_signature(&file) else {
            return false;
        };
        let Some(cache) = self
            .static_trust
            .get_or_init(|| static_trust_cache(&self.vfs.runtime_dir))
        else {
            return false;
        };
        if !platform_image(&sig, cache) {
            return false;
        }
        let Some(xml) = embedded_blob(sig.blob, 5, 0xfade7171) else {
            return false;
        };
        plist::Value::from_reader_xml(&xml[8..]).ok().and_then(|v| {
            v.as_dictionary()?
                .get("com.apple.system-task-ports.token.control")?
                .as_boolean()
        }) == Some(true)
    }

    /// Copy the requested guest code-signing metadata.
    pub(super) fn copy_signature_info(
        &mut self,
        pid: u32,
        op: u32,
        addr: u64,
        len: usize,
    ) -> Result<(), i32> {
        let pid = if pid == 0 { self.ipc.pid() } else { pid };
        let (volume, file) = self.signature_image(pid)?;
        if op == CS_OPS_PIDOFFSET {
            if len < 8 {
                return Err(ERANGE);
            }
            let (start, _) = crate::loader::select_arm64_slice(&file).map_err(|_| ENOENT)?;
            return self
                .vm
                .guest_write_bytes(addr, &(start as u64).to_le_bytes())
                .then_some(())
                .ok_or(EFAULT);
        }
        let sig = code_signature(&file);
        if matches!(op, CS_OPS_STATUS | CS_OPS_VALIDATION_CATEGORY) {
            if addr == 0 && len == 0 {
                return Ok(());
            }
            if len < 4 {
                return Err(ERANGE);
            }
            let platform = sig.as_ref().is_some_and(|sig| {
                if let Some(volume) = volume {
                    cryptex_trust_cache(&self.vfs.runtime_dir, volume)
                        .is_some_and(|cache| platform_image(sig, &cache))
                } else {
                    self.static_trust
                        .get_or_init(|| static_trust_cache(&self.vfs.runtime_dir))
                        .as_ref().is_some_and(|cache| platform_image(sig, cache))
                }
            });
            let value = if op == CS_OPS_VALIDATION_CATEGORY {
                if platform { 1 } else { 0 } // PLATFORM / INVALID
            } else if platform {
                // CS_VALID | CS_SIGNED | CS_PLATFORM_BINARY
                0x2400_0001 | (be32(sig.as_ref().unwrap().directory, 12).unwrap() & 0x3ff02)
            } else {
                0
            };
            return self.vm.write_u32(addr, value).then_some(()).ok_or(EFAULT);
        }
        let Some(signature) = sig else {
            return Err(ENOENT);
        };
        let (output, partial) = match op {
            CS_OPS_CDHASH | CS_OPS_CDHASH_WITH_INFO => {
                if op == CS_OPS_CDHASH_WITH_INFO && len != CS_CDHASH_LEN + 1 {
                    return Err(EINVAL);
                }
                if len < CS_CDHASH_LEN {
                    return Err(ERANGE);
                }
                let kind = *signature.directory.get(37).ok_or(EINVAL)?;
                let mut hash = match kind {
                    2 | 3 => Sha256::digest(signature.directory)[..CS_CDHASH_LEN].to_vec(),
                    4 => sha2::Sha384::digest(signature.directory)[..CS_CDHASH_LEN].to_vec(),
                    _ => return Err(EINVAL),
                };
                if op == CS_OPS_CDHASH_WITH_INFO {
                    hash.push(kind);
                }
                (hash, false)
            }
            CS_OPS_BLOB => (signature.blob.to_vec(), true),
            CS_OPS_IDENTITY | CS_OPS_TEAMID => {
                // XNU returns these as a cs_blob-style identity object. The
                // first word is reserved and the second is a big-endian
                // total length, followed by the NUL-terminated identifier.
                // Returning only the string makes secinitd reject an
                // otherwise valid CodeDirectory with OSStatus 100022.
                let value = if op == CS_OPS_IDENTITY {
                    signature.identifier
                } else {
                    signature.team
                };
                (identity_blob(value).ok_or(ENOENT)?, true)
            }
            _ => return Err(EINVAL),
        };
        if partial {
            return copy_token(&mut self.vm, addr, len, &output);
        }
        self.vm
            .guest_write_bytes(addr, &output)
            .then_some(())
            .ok_or(EFAULT)
    }

    pub(super) fn copy_entitlements(
        &mut self,
        pid: u32,
        der: bool,
        addr: u64,
        len: usize,
    ) -> Result<(), i32> {
        if len < 8 {
            return Err(ERANGE);
        }
        let pid = if pid == 0 { self.ipc.pid() } else { pid };
        let (volume, file) = self.signature_image(pid)?;
        let blob = entitlements(&file, der);
        if let (Some(volume), Some(_)) = (volume, blob) {
            // Older prepared runtimes can lack one or both Cryptex caches.
            // Never return unverified Preboot entitlements to guest services.
            let sig = code_signature(&file).ok_or(ENOENT)?;
            let cache = cryptex_trust_cache(&self.vfs.runtime_dir, volume).ok_or(ENOENT)?;
            if !platform_image(&sig, &cache) {
                return Err(ENOENT);
            }
        }
        let bytes = blob.unwrap_or(&[0; 8]);
        if self.trace_syscalls {
            eprintln!(
                "[wsm] csops pid={pid} der={der} bytes={} capacity={len}",
                bytes.len()
            );
        }
        copy_token(&mut self.vm, addr, len, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_probe_reports_network_size_without_overwriting_payload() {
        let mut vm = VmSpace::new();
        let addr = crate::vm::GUEST_VA_MIN;
        vm.map_anon_fixed(addr, 16384, 3, 3).unwrap();
        let token = identity_blob(b"com.example.agent").unwrap();
        assert!(vm.guest_write_bytes(addr, &[0xab; 32]));
        assert_eq!(copy_token(&mut vm, addr, 7, &token), Err(ERANGE));
        assert_eq!(vm.read_u64(addr), Some(0xabababababababab));
        assert_eq!(copy_token(&mut vm, addr, 8, &token), Err(ERANGE));
        assert_eq!(vm.read_u32(addr), Some(0));
        assert_eq!(vm.read_u32(addr + 4).unwrap().to_be(), token.len() as u32);
        assert_eq!(vm.read_u32(addr + 8), Some(0xabababab));
        assert_eq!(copy_token(&mut vm, 0, 8, &token), Err(EFAULT));
        copy_token(&mut vm, addr, token.len(), &token).unwrap();
        assert_eq!(
            vm.read_cstring(addr + 8, 32).as_deref(),
            Some("com.example.agent")
        );
    }

    #[test]
    fn platform_requires_matching_cache_code_pages_and_entitlements() {
        let code = [11u8; 4097];
        let mut cd = vec![0u8; 64 + 7 * 32 + 2 * 32];
        cd[16..20].copy_from_slice(&(64u32 + 7 * 32).to_be_bytes());
        cd[24..28].copy_from_slice(&7u32.to_be_bytes());
        cd[28..32].copy_from_slice(&2u32.to_be_bytes());
        cd[32..36].copy_from_slice(&(code.len() as u32).to_be_bytes());
        cd[36..40].copy_from_slice(&[32, 2, 27, 12]);
        let mut blob = vec![0; 29];
        blob[8..12].copy_from_slice(&1u32.to_be_bytes());
        blob[12..16].copy_from_slice(&7u32.to_be_bytes());
        blob[16..20].copy_from_slice(&20u32.to_be_bytes());
        blob[20..24].copy_from_slice(&0xfade7172u32.to_be_bytes());
        blob[24..28].copy_from_slice(&9u32.to_be_bytes());
        cd[64..96].copy_from_slice(&Sha256::digest(&blob[20..]));
        cd[288..320].copy_from_slice(&Sha256::digest(&code[..4096]));
        cd[320..].copy_from_slice(&Sha256::digest(&code[4096..]));
        let mut cache = vec![0u8; 48];
        cache[24..44].copy_from_slice(&Sha256::digest(&cd)[..20]);
        cache[44] = 2;
        let verify = |code: &[u8], blob: &[u8], cache: &[u8]| {
            platform_image(
                &CodeSignature {
                    code,
                    blob,
                    directory: &cd,
                    identifier: b"example",
                    team: &[],
                },
                cache,
            )
        };
        assert!(verify(&code, &blob, &cache));
        let mut changed = code;
        changed[4096] ^= 1;
        assert!(!verify(&changed, &blob, &cache));
        let mut damaged = blob.clone();
        damaged[28] ^= 1;
        assert!(!verify(&code, &damaged, &cache));
        cache[24] ^= 1;
        assert!(!verify(&code, &blob, &cache));
    }

    #[test]
    #[ignore = "requires a prepared macOS runtime with a matching StaticTrustCache"]
    fn firmware_login_helpers_match_trust_cache() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let dir = std::path::Path::new(&runtime);
        let cache = static_trust_cache(dir).expect("missing or invalid StaticTrustCache");
        for path in [
            "sbin/launchd",
            "usr/libexec/secinitd",
            "System/Library/CoreServices/MenuBarAgent.app/Contents/MacOS/MenuBarAgent",
            "System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            "System/Library/PrivateFrameworks/AmbientDisplay.framework/Versions/A/XPCServices/com.apple.AmbientDisplayAgent.xpc/Contents/MacOS/com.apple.AmbientDisplayAgent",
        ] {
            let file = std::fs::read(dir.join("rootfs").join(path)).unwrap();
            assert!(
                platform_image(&code_signature(&file).unwrap(), &cache),
                "{path}"
            );
        }
    }

    #[test]
    #[ignore = "requires a local runtime with the OS and App cryptex trust caches"]
    fn firmware_cryptex_helpers_match_only_their_volume() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let dir = std::path::Path::new(&runtime);
        let mut vfs = GuestVfs::open(dir).unwrap();
        let paths = [
            "/Applications/Safari.app/Contents/MacOS/Safari",
            "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.Networking.xpc/Contents/MacOS/com.apple.WebKit.Networking",
        ];
        let files = paths.map(|path| vfs.stat("/", path, true).unwrap());
        for (i, st) in files.iter().enumerate() {
            assert_eq!(st.dev, crate::vfs::GUEST_DEV_PREBOOT);
            let file = std::fs::read(st.host_path.as_ref().unwrap()).unwrap();
            let sig = code_signature(&file).unwrap();
            assert!(entitlements(&file, true).is_some());
            for (j, target) in files.iter().enumerate() {
                let volume = cryptex_volume(&target.canonical_path).unwrap();
                let cache = cryptex_trust_cache(dir, volume).unwrap();
                assert_eq!(platform_image(&sig, &cache), i == j, "{}", paths[i]);
            }
        }
    }

    #[test]
    fn identity_blob_has_codesign_header_and_network_length() {
        let blob = super::identity_blob(b"com.example.test").unwrap();
        assert_eq!(&blob[..4], &[0; 4]);
        assert_eq!(
            u32::from_be_bytes(blob[4..8].try_into().unwrap()) as usize,
            blob.len()
        );
        assert_eq!(&blob[8..], b"com.example.test\0");
        assert!(super::identity_blob(b"").is_none());
    }

    #[test]
    fn rejects_malformed_signature() {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(&crate::loader::MH_MAGIC_64.to_le_bytes());
        b[16..20].copy_from_slice(&1u32.to_le_bytes());
        b[20..24].copy_from_slice(&16u32.to_le_bytes());
        b[32..36].copy_from_slice(&crate::loader::LC_CODE_SIGNATURE.to_le_bytes());
        b[36..40].copy_from_slice(&16u32.to_le_bytes());
        b[40..44].fill(255);
        b[44..48].fill(255);
        assert!(super::entitlements(&b, true).is_none());
    }
}
