use super::{GuestVfs, checked_child};
use std::fs;

pub(crate) struct LocalUser {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub generated_uid: Option<String>,
}

const ALPHABET: &[u8; 32] = b"0123456789_bcdfghjklmnpqrstvwxyz";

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
    pub(crate) fn installed_user(&self, uid: u32) -> Option<LocalUser> {
        let (name, home) = match uid {
            0 => ("root", "/var/root"),
            88 => ("_windowserver", "/var/empty"),
            92 => ("_securityagent", "/var/db/securityagent"),
            200 => ("_softwareupdate", "/var/db/softwareupdate"),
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
        (user.uid == uid && user.home == home).then_some(user)
    }

    fn local_user(&self, name: &str) -> Option<LocalUser> {
        if name.is_empty() || name.starts_with('.') || name.contains('/') {
            return None;
        }
        let rel = format!("private/var/db/dslocal/nodes/Default/users/{name}.plist");
        let file = fs::File::open(checked_child(&self.data_dir, &rel).ok()?).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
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
        if canonical == "/private/var/protected/trustd" {
            let user = self.installed_user(282)?;
            return Some((user.uid, 0));
        }
        if canonical == "/private/var/db/securityagent"
            || canonical.starts_with("/private/var/db/securityagent/")
        {
            let user = self.installed_user(92)?;
            return Some((user.uid, user.gid));
        }
        if canonical == "/private/var/db/softwareupdate"
            || canonical.starts_with("/private/var/db/softwareupdate/")
        {
            let user = self.installed_user(200)?;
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
