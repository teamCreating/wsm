use super::{GuestVfs, checked_child};
use std::fs;

pub(crate) struct LocalUser {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub generated_uid: Option<String>,
}

const ALPHABET: &[u8; 32] = b"0123456789_bcdfghjklmnpqrstvwxyz";

// Setup Assistant embeds the avatar in jpegphoto. Even a built-in image
// can exceed 1 MiB before the account fields are added. Keep a size limit
// on the complete record, which is parsed on Data ownership lookups.
const MAX_LOCAL_USER_PLIST_BYTES: u64 = 8 * 1024 * 1024;

// Installer-owned private homes. Match both the installed record and the
// fixed directory component before creating a home or deriving its owner.
const DB_HOMES: &[(u32, &str, &str)] = &[
    (92, "_securityagent", "securityagent"),
    (200, "_softwareupdate", "softwareupdate"),
    (205, "_locationd", "locationd"),
    (242, "_nsurlsessiond", "nsurlsessiond"),
    (260, "_applepay", "applepay"),
    (263, "_analyticsd", "analyticsd"),
    (271, "_diskimagesiod", "diskimagesiod"),
    (274, "_installcoordinationd", "installcoordinationd"),
    (278, "_accessoryupdater", "accessoryupdater"),
    (289, "_biome", "biome"),
    (294, "_audiomxd", "audiomxd"),
];

// Darwin's per-user directory is the generated UUID followed by a big-endian
// uid, encoded with dirhelper's base32 alphabet. The first two digits shard it.
pub(crate) fn user_folder(uuid: &str, uid: u32) -> Option<String> {
    if uuid.len() != 36
        || !uuid.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let uuid = u128::from_str_radix(&uuid.replace('-', ""), 16).ok()?;
    let mut path = String::from("/private/var/folders/");
    let mut bits = 0u16;
    let mut count = 0;
    for b in uuid.to_be_bytes().into_iter().chain(uid.to_be_bytes()) {
        bits = (bits << 8) | u16::from(b);
        count += 8;
        while count >= 5 {
            count -= 5;
            path.push(ALPHABET[usize::from((bits >> count) & 31)] as char);
        }
    }
    path.insert("/private/var/folders/".len() + 2, '/');
    Some(path)
}

impl GuestVfs {
    // The system container manager stages user-owned objects under root's
    // cache before publishing them. The NTFS stream follows the rename.
    pub(crate) fn container_owner_stream(
        path: &str,
        host: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        if !path.starts_with(
            "/private/var/root/Library/Caches/com.apple.containermanagerd/System/Staging/",
        ) && !path.starts_with("/private/var/containers/Data/")
        {
            return None;
        }
        let mut stream = host.as_os_str().to_owned();
        stream.push(":wsm.owner");
        Some(stream.into())
    }

    pub(super) fn data_owner(&self, path: &str, host: &std::path::Path) -> Result<(u32, u32), i32> {
        use std::io::Read;
        if let Some(stream) = Self::container_owner_stream(path, host) {
            match fs::File::open(stream) {
                Ok(mut file) => {
                    let mut bytes = [0; 8];
                    file.read_exact(&mut bytes).map_err(|_| 5)?;
                    return Ok((
                        u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                        u32::from_le_bytes(bytes[4..].try_into().unwrap()),
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(13),
            }
        }
        Ok(self.home_owner(path).unwrap_or_default())
    }

    pub(crate) fn installed_user(&self, uid: u32) -> Option<LocalUser> {
        if let Some(&(_, name, dir)) = DB_HOMES.iter().find(|&&(id, ..)| id == uid) {
            let user = self.local_user(name)?;
            return (user.uid == uid && user.home == format!("/var/db/{dir}")).then_some(user);
        }
        let (name, home) = match uid {
            0 => ("root", "/var/root"),
            65 => ("_mdnsresponder", "/var/empty"),
            88 => ("_windowserver", "/var/empty"),
            247 => ("_gamecontrollerd", "/var/empty"),
            248 => ("_mbsetupuser", "/var/setup"),
            282 => ("_trustd", "/var/empty"),
            501.. => {
                // Only consider existing local homes. A login should never create
                // an arbitrary directory from the contents of a directory record.
                let homes = fs::read_dir(self.data_overlay_host_path("/Users")?).ok()?;
                return homes.flatten().find_map(|entry| {
                    let name = entry.file_name();
                    let name = name.to_str()?;
                    if name.eq_ignore_ascii_case("Shared") || !entry.file_type().ok()?.is_dir() {
                        return None;
                    }
                    let user = self.local_user(name)?;
                    (user.uid == uid && user.home == format!("/Users/{name}")).then_some(user)
                });
            }
            _ => return None,
        };
        let user = self.local_user(name)?;
        (user.uid == uid && user.home == home && (uid != 248 || user.gid == 248)).then_some(user)
    }

    fn local_user(&self, name: &str) -> Option<LocalUser> {
        if name.is_empty() || name.starts_with('.') || name.contains('/') {
            return None;
        }
        let rel = format!("private/var/db/dslocal/nodes/Default/users/{name}.plist");
        let file = fs::File::open(checked_child(&self.data_dir, &rel).ok()?).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_LOCAL_USER_PLIST_BYTES {
            return None;
        }
        let record = plist::Value::from_reader(std::io::BufReader::new(file)).ok()?;
        let fields = record.as_dictionary()?;
        let field = |key: &str| fields.get(key)?.as_array()?.first()?.as_string();
        if field("name")? != name {
            return None;
        }
        let id = |key| {
            let raw = field(key)?;
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            raw.parse::<u32>().ok().filter(|&n| n != u32::MAX)
        };
        Some(LocalUser {
            uid: id("uid")?,
            gid: id("gid")?,
            home: field("home")?.to_owned(),
            generated_uid: field("generateduid").map(str::to_owned),
        })
    }

    // Windows Data files lack guest ownership. Verify the exact installed
    // record and home. Never use a plist field to construct a host path.
    pub(super) fn home_owner(&self, canonical: &str) -> Option<(u32, u32)> {
        if canonical == "/private/var/setup" || canonical.starts_with("/private/var/setup/") {
            let user = self.installed_user(248)?;
            return Some((user.uid, user.gid));
        }
        if canonical == "/private/var/protected/trustd" {
            let user = self.installed_user(282)?;
            return Some((user.uid, 0));
        }
        if let Some(path) = canonical.strip_prefix("/private/var/db/") {
            let component = path.split('/').next()?;
            let &(uid, ..) = DB_HOMES.iter().find(|&&(_, _, dir)| dir == component)?;
            let user = self.installed_user(uid)?;
            return Some((user.uid, user.gid));
        }
        if let Some(path) = canonical.strip_prefix("/private/var/folders/") {
            // The final seven digits include the 32-bit uid. Treat it as
            // a lookup hint and require the entire UUID-derived path to match.
            let (shard, rest) = path.split_once('/')?;
            let key = rest.split('/').next()?;
            if shard.len() != 2 || key.len() != 30 {
                return None;
            }
            let mut uid = 0u32;
            for b in &key.as_bytes()[23..] {
                uid = (uid << 5) | ALPHABET.iter().position(|x| x == b)? as u32;
            }
            if uid == 0 {
                return None;
            }
            let user = self.installed_user(uid)?;
            let expected = user_folder(user.generated_uid.as_deref()?, uid)?;
            return canonical.starts_with(&expected).then_some((uid, user.gid));
        }
        let name = canonical.strip_prefix("/Users/")?.split('/').next()?;
        if name.eq_ignore_ascii_case("Shared") {
            return None;
        }
        let user = self.local_user(name)?;
        (user.home == format!("/Users/{name}")).then_some((user.uid, user.gid))
    }
}
