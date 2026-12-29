//! The default boot profile restricts PID 1's view of the system jobs to
//! the core daemons. Each additional service needs a separate host worker.
//! Keep the registry and the fallback directory scan consistent, without
//! modifying the prepared firmware or the view seen by client processes.
use super::{EINVAL, GuestDirEntry, files::errno};
use crate::vfs::{GuestVfs, user_folder};
use plist::Value;
use std::fs::{self, File};
use std::io::{self, BufWriter, Cursor, Read, Seek, Write};

const REGISTRY: &str = "/System/Library/xpc/launchd.plist";
const NOTIFYD: &str = "com.apple.notifyd";
const NOTIFYD_PLIST: &str = "/System/Library/LaunchDaemons/com.apple.notifyd.plist";
const CFPREFSD_PLIST: &str = "/System/Library/LaunchDaemons/com.apple.cfprefsd.xpc.daemon.plist";
const LSD: &str = "com.apple.lsd";
#[cfg(test)]
const LSD_PLIST: &str = "/System/Library/LaunchDaemons/com.apple.lsd.plist";
const CORE: &[&str] = &[NOTIFYD, "com.apple.configd", "com.apple.opendirectoryd"];
const LAUNCH_SERVICES: &[&str] = &[
    "com.apple.coreservices.launchservicesd",
    "com.apple.coreservicesd",
    LSD,
    "com.apple.cfprefsd.xpc.daemon",
    "com.apple.distnoted.xpc.daemon",
];

// Use plist basenames in both launchd views, since e.g. the Dock's
// Label is com.apple.Dock.agent.
const GRAPHICS_DAEMONS: &[&str] = &[
    "com.apple.WindowServer",
    "com.apple.hidd",
    "com.apple.securityd",
    "com.apple.securityd.system",
    "com.apple.CoreAuthentication.daemon",
    "com.apple.LocalAuthentication.UIAgent.login",
    "com.apple.LocalAuthentication.userauthd",
    "com.apple.colorsyncd",
    "com.apple.colorsync.displayservices",
    "com.apple.clocksyncd",
    "com.apple.ctkd",
    "com.apple.biometrickitd",
    "com.apple.iconservices.iconservicesd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.coreservices.sharedfilelistd",
    "com.apple.AppSSODaemon",
    // LoginUIKit resolves the desktop image's volume synchronously.
    "com.apple.diskarbitrationd",
    "com.apple.storagekitd",
    "com.apple.logind",
    "com.apple.secinitd",
    "com.apple.trustd",
    "com.apple.trustdFileHelper",
    "com.apple.containermanagerd.system",
    "com.apple.mobile.usermanagerd",
    "com.apple.runningboardd",
    "com.apple.security.agent.login",
    "com.apple.security.authhost",
    "com.apple.loginwindow",
    "com.apple.softwareupdated",
    "com.apple.suhelperd",
    "com.apple.sessionlogoutd",
    "com.apple.coreservices.appleevents",
];

const GRAPHICS_AGENTS: &[&str] = &[
    "com.apple.UserEventAgent-LoginWindow",
    "com.apple.UserEventAgent-Aqua",
    "com.apple.MenuBarAgent",
    "com.apple.fontd.useragent", // Provides com.apple.fonts in Aqua.
    "com.apple.controlcenter.PreloginSystemBannerRenderer",
    "com.apple.accessibility.AXVisualSupportAgent",
    "com.apple.universalaccessd",
    "com.apple.imklaunchagent",
    "com.apple.distnoted.xpc.agent",
    "com.apple.cfprefsd.xpc.agent",
    "com.apple.lsd",
    "com.apple.pluginkit.pkd",
    "com.apple.secinitd",
    "com.apple.secd",
    "com.apple.trustd.agent",
    "com.apple.containermanagerd",
    "com.apple.CoreAuthentication.agent",
    "com.apple.pboard",
    "com.apple.WindowManager",
    "com.apple.SystemUIServer",
    "com.apple.Dock",
    "com.apple.Finder",
    "com.apple.wallpaper",
    "com.apple.security.agent",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.controlcenter",
    "com.apple.TextInputMenuAgent",
    "com.apple.talagent",
    "com.apple.coreservices.sharedfilelistd",
    "com.apple.coreservices.uiagent",
    "com.apple.pbs",
    "com.apple.uikitsystemapp",
    "com.apple.iconservices.iconservicesagent",
];

fn graphics_plist(dir: &str, file: &str) -> bool {
    let Some(name) = file.strip_suffix(".plist") else {
        return false;
    };
    match dir.rsplit('/').next() {
        Some("LaunchDaemons") => {
            CORE.contains(&name)
                || LAUNCH_SERVICES.contains(&name)
                || GRAPHICS_DAEMONS.contains(&name)
        }
        Some("LaunchAgents") => GRAPHICS_AGENTS.contains(&name),
        _ => false,
    }
}

pub(super) fn prepare_data(vfs: &GuestVfs) -> io::Result<()> {
    seed_directory(vfs)?;
    if std::env::var_os("WSM_PHASE5").as_deref() == Some("1".as_ref()) {
        make_dir(vfs, "/Users/wsm")?;
        make_dir(vfs, "/private/var/tmp")?;
        // cfprefsd atomically replaces plists through root's T/TemporaryItems.
        prepare_user(vfs, 0)?;
    }
    Ok(())
}

fn make_dir(vfs: &GuestVfs, path: &str) -> io::Result<()> {
    let dest = vfs
        .data_overlay_host_path(path)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    fs::create_dir_all(dest)
}

// Provision only the account entering service, even with the full firmware
// registry. Existing home files and user preferences stay untouched.
pub(super) fn prepare_user(vfs: &GuestVfs, uid: u32) -> io::Result<Option<String>> {
    let Some(user) = vfs.installed_user(uid) else {
        return Ok(None);
    };
    match uid {
        0 => {
            make_dir(vfs, "/private/var/root/Library/Preferences")?;
            for kind in ["Containers", "Group Containers"] {
                make_dir(vfs, &format!("/private/var/root/Library/{kind}"))?;
            }
        }
        282 => {
            make_dir(vfs, "/private/var/empty")?;
            // System trustd stores its databases here. Leave each per-user
            // private/<UUID> directory and all trust data to the guest.
            make_dir(vfs, "/private/var/protected/trustd/private")?;
        }
        501.. => {
            // loginwindow and Setup Assistant expect the standard per-user
            // Library roots to exist before they hand off to Aqua. Windows
            // Data volumes do not carry the macOS home skeleton by default.
            for kind in [
                "Application Support",
                "Autosave Information",
                "Caches",
                "Containers",
                "Group Containers",
                "Preferences",
                "Saved Application State",
            ] {
                make_dir(vfs, &format!("{}/Library/{kind}", user.home))?;
            }
        }
        // installed_user matched an exact fixed service home. The extracted
        // system volume lacks these directories on the writable volume.
        _ => make_dir(vfs, &format!("/private{}", user.home))?,
    }
    if let Some(folder) = user
        .generated_uid
        .as_deref()
        .and_then(|uuid| user_folder(uuid, uid))
    {
        for kind in ["0", "T", "C"] {
            make_dir(vfs, &format!("{folder}/{kind}"))?;
        }
    }
    Ok(Some(user.home))
}

// The normal OS installer populates the local directory node. An extracted
// System volume only contains its template. Never merge into a populated
// node, as records may have been deliberately changed or removed.
fn seed_directory(vfs: &GuestVfs) -> io::Result<()> {
    // The unlocked search policies are read from the writable volume.
    let prefs = vfs
        .data_dir
        .join("Library/Preferences/OpenDirectory/Configurations");
    fs::create_dir_all(&prefs)?;
    for name in ["Search.plist", "Contacts.plist"] {
        let src = vfs
            .rootfs_dir
            .join("System/Library/OpenDirectory/Configurations")
            .join(name);
        if src.is_file() && !prefs.join(name).try_exists()? {
            std::io::copy(
                &mut File::open(src)?,
                &mut File::create_new(prefs.join(name))?,
            )?;
        }
    }
    let db = vfs.data_dir.join("private/var/db");
    fs::create_dir_all(db.join("timezone"))?;
    let local = db.join("dslocal/nodes/Default");
    let template = vfs
        .rootfs_dir
        .join("System/Library/DirectoryServices/DefaultLocalDB/Default");
    let kinds = ["users", "groups"];
    let mut populated = false;
    for kind in kinds {
        fs::create_dir_all(local.join(kind))?;
        populated |= fs::read_dir(local.join(kind))?
            .next()
            .transpose()?
            .is_some();
    }
    if populated {
        return Ok(());
    }
    if !template.is_dir() {
        return Ok(());
    }
    for kind in kinds {
        for entry in fs::read_dir(template.join(kind))? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|ext| ext == "plist")
            {
                let mut dest = File::create_new(local.join(kind).join(entry.file_name()))?;
                std::io::copy(&mut File::open(entry.path())?, &mut dest)?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Profile {
    Core,
    LaunchServicesProbe,
    MinimalGraphics,
    FullGraphics,
    Unfiltered,
}

impl Profile {
    pub(super) fn for_process(pid: u32, executable: &str) -> Self {
        if pid != 1 || executable != "/sbin/launchd" {
            return Self::Unfiltered;
        }
        let enabled = |name| std::env::var_os(name).as_deref() == Some("1".as_ref());
        Self::select(
            enabled("WSM_PHASE5"),
            std::env::var_os("WSM_REIMS_DLL").is_some(),
            enabled("WSM_LAUNCHSERVICES_PROBE"),
            enabled("WSM_GRAPHICS_PROBE"),
        )
    }

    fn select(full: bool, graphics: bool, launch_services: bool, minimal: bool) -> Self {
        if !full {
            Self::Core
        } else if graphics && minimal {
            Self::MinimalGraphics
        } else if graphics {
            Self::FullGraphics
        } else if launch_services {
            Self::LaunchServicesProbe
        } else {
            Self::Unfiltered
        }
    }

    pub(super) fn filter_directory(self, path: &str, entries: &mut Vec<GuestDirEntry>) {
        if self == Self::MinimalGraphics
            && (path.ends_with("/LaunchAgents") || path.ends_with("/LaunchDaemons"))
        {
            entries
                .retain(|e| matches!(e.name.as_str(), "." | "..") || graphics_plist(path, &e.name));
        } else if !matches!(self, Self::Unfiltered | Self::FullGraphics)
            && path.ends_with("/LaunchDaemons")
        {
            entries.retain(|e| {
                matches!(e.name.as_str(), "." | "..")
                    || e.name
                        .strip_suffix(".plist")
                        .is_some_and(|label| self.include(label))
            });
        }
    }

    fn include(self, label: &str) -> bool {
        CORE.contains(&label)
            || (self == Self::LaunchServicesProbe && LAUNCH_SERVICES.contains(&label))
    }

    pub(super) fn open(self, path: &str, file: File, size: &mut u64) -> Result<File, i32> {
        let graphical = matches!(self, Self::FullGraphics | Self::MinimalGraphics);
        if self == Self::Unfiltered
            || (path != REGISTRY
                && !(self == Self::Core && path == NOTIFYD_PLIST)
                && !(graphical
                    && (eager_graphics_job(path) || graphics_retry_backoff(path).is_some())))
        {
            return Ok(file);
        }
        // The binary registry has thousands of offset-based objects. Seek
        // through the bytes in memory instead of issuing a file I/O per field.
        let mut bytes = Vec::new();
        (&file).read_to_end(&mut bytes).map_err(errno)?;
        let mut plist = Value::from_reader(Cursor::new(bytes)).map_err(|_| EINVAL)?;
        let root = plist.as_dictionary_mut().ok_or(EINVAL)?;
        if path == REGISTRY {
            let jobs = root
                .get_mut("LaunchDaemons")
                .and_then(Value::as_dictionary_mut)
                .ok_or(EINVAL)?;
            jobs.retain(|path, job| match self {
                Self::MinimalGraphics => path
                    .rsplit_once('/')
                    .is_some_and(|(dir, file)| graphics_plist(dir, file)),
                Self::Core => job.as_dictionary_mut().is_some_and(core_job),
                Self::LaunchServicesProbe => job
                    .as_dictionary()
                    .and_then(|dict| dict.get("Label"))
                    .and_then(Value::as_string)
                    .is_some_and(|label| self.include(label)),
                Self::Unfiltered | Self::FullGraphics => true,
            });
            if graphical {
                for (path, job) in jobs.iter_mut() {
                    if let Some(job) = job.as_dictionary_mut() {
                        configure_graphics_job(path, job);
                    }
                }
            }
        } else if graphical {
            configure_graphics_job(path, root);
        } else if !core_job(root) {
            return Err(EINVAL);
        }
        plist_view(&plist, size)
    }
}

fn plist_view(plist: &Value, size: &mut u64) -> Result<File, i32> {
    let mut view = tempfile::tempfile().map_err(errno)?;
    let mut writer = BufWriter::new(&mut view);
    plist.to_writer_binary(&mut writer).map_err(|_| EINVAL)?;
    writer.flush().map_err(errno)?;
    drop(writer);
    *size = view.stream_position().map_err(errno)?;
    view.rewind().map_err(errno)?;
    Ok(view)
}

fn configure_graphics_job(path: &str, job: &mut plist::Dictionary) {
    if eager_graphics_job(path) {
        job.insert("RunAtLoad".into(), true.into());
    }
    // WindowServer and loginwindow both make synchronous preference calls.
    // If the daemon exits during bootstrap, allow prompt recovery without
    // replacing an explicit firmware policy or disabling launchd throttling.
    if path == CFPREFSD_PLIST && !job.contains_key("ThrottleInterval") {
        job.insert("ThrottleInterval".into(), 3u64.into());
    }
    // On 26C62 these jobs repeatedly exit during boot. Keep the initial
    // launch, endpoints and KeepAlive, but space out subsequent launches.
    // Do not shorten a longer interval supplied by the firmware.
    if let Some(minimum) = graphics_retry_backoff(path)
        && job
            .get("ThrottleInterval")
            .is_none_or(|v| v.as_unsigned_integer().is_some_and(|s| s < minimum))
    {
        job.insert("ThrottleInterval".into(), minimum.into());
    }
}

fn graphics_retry_backoff(path: &str) -> Option<u64> {
    // The registry's LaunchDaemons dictionary also contains GUI agents.
    // Only space out jobs with repeated nonzero exits on 26C62. Keep the
    // firmware interval for successful, short-lived on-demand helpers.
    match path.strip_prefix("/System/Library/")?.split_once('/')? {
        (
            "LaunchAgents",
            "com.apple.suggestd.plist"
            | "com.apple.AMPDeviceDiscoveryAgent.plist"
            | "com.apple.triald.plist"
            | "com.apple.corespotlightd.plist"
            | "com.apple.siriactionsd.plist"
            | "com.apple.FileProvider.plist"
            | "com.apple.pluginkit.pkd.plist"
            | "com.apple.nsurlsessiond.plist"
            | "com.apple.cloudd.plist",
        ) => Some(60),
        (
            "LaunchDaemons",
            "com.apple.audiomxd.plist"
            | "com.apple.security.xprotectd.plist"
            | "com.apple.Kerberos.digest-service.plist"
            | "com.apple.mobileactivationd.plist"
            | "com.apple.seld.plist"
            | "com.apple.GameController.gamecontrollerd.plist"
            | "com.apple.installcoordinationd.plist"
            | "com.apple.endpointsecurity.endpointsecurityd.plist",
        ) => Some(60),
        (
            "LaunchDaemons",
            "com.apple.locationd.plist"
            | "com.apple.uarpd.plist"
            | "com.apple.uarpassetmanagerd.plist"
            | "com.apple.sysextd.plist"
            | "com.apple.KernelEventAgent.plist"
            | "com.apple.revisiond.plist"
            | "com.apple.metadata.mds.plist"
            | "com.apple.watchdogd.plist"
            | "com.apple.UserEventAgent-System.plist"
            | "com.apple.analyticsd.plist"
            | "com.apple.biomed.plist"
            | "com.apple.cloudd.plist"
            | "com.apple.nsurlsessiond.plist"
            | "com.apple.mDNSResponder.plist",
        ) => Some(30),
        _ => None,
    }
}

fn eager_graphics_job(path: &str) -> bool {
    // Overlap LaunchServices, display and login dependencies that would
    // otherwise start serially on synchronous XPC requests. Only PID 1's
    // graphical profile sets RunAtLoad.
    matches!(
        path.strip_prefix("/System/Library/LaunchDaemons/"),
        Some(
            "com.apple.lsd.plist"
                | "com.apple.coreservicesd.plist"
                | "com.apple.cfprefsd.xpc.daemon.plist"
                | "com.apple.trustd.plist"
                | "com.apple.secinitd.plist"
                | "com.apple.clocksyncd.plist"
                | "com.apple.colorsync.displayservices.plist"
                | "com.apple.colorsyncd.plist"
                | "com.apple.coreservices.appleevents.plist"
                | "com.apple.storagekitd.plist"
                | "com.apple.coreservices.sharedfilelistd.plist"
                | "com.apple.CoreAuthentication.daemon.plist"
                | "com.apple.biometrickitd.plist"
                | "com.apple.ctkd.plist"
                | "com.apple.WindowServer.plist"
                | "com.apple.hidd.plist"
                | "com.apple.runningboardd.plist"
                | "com.apple.AppSSODaemon.plist"
        )
    )
}

fn core_job(job: &mut plist::Dictionary) -> bool {
    match job.get("Label").and_then(Value::as_string) {
        // Start this normally demand-driven job even on a headless boot.
        Some(NOTIFYD) => {
            job.insert("RunAtLoad".into(), true.into());
            true
        }
        Some(label) => CORE.contains(&label),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::Dictionary;

    #[test]
    fn retries_preserve_the_agent_domain_and_successful_helpers() {
        let mut job = Dictionary::new();
        job.insert("ThrottleInterval".into(), 3u64.into());
        for path in [
            "/System/Library/LaunchDaemons/com.apple.suggestd.plist",
            "/System/Library/LaunchDaemons/com.apple.triald.system.plist",
            "/Library/LaunchAgents/com.apple.suggestd.plist",
        ] {
            configure_graphics_job(path, &mut job);
            assert_eq!(job["ThrottleInterval"].as_unsigned_integer(), Some(3));
        }
        configure_graphics_job(
            "/System/Library/LaunchAgents/com.apple.suggestd.plist",
            &mut job,
        );
        assert_eq!(job["ThrottleInterval"].as_unsigned_integer(), Some(60));
    }

    #[test]
    fn directory_names_use_the_installed_uuid_and_uid() {
        for (uid, uuid, suffix) in [
            (
                0,
                "FFFFEEEE-DDDD-CCCC-BBBB-AAAA00000000",
                "zz/zyxvpxvq6csfxvn_n0000000000000",
            ),
            (
                88,
                "FFFFEEEE-DDDD-CCCC-BBBB-AAAA00000058",
                "zz/zyxvpxvq6csfxvn_n00000b000002r",
            ),
            (
                92,
                "FFFFEEEE-DDDD-CCCC-BBBB-AAAA0000005C",
                "zz/zyxvpxvq6csfxvn_n00000bh00002w",
            ),
            (
                501,
                "ede86e60-533f-42d7-bfbc-568b89038a9b",
                "xq/m6wr2l7x1dggxw_t5rk0w_lc0000gn",
            ),
        ] {
            assert_eq!(
                user_folder(uuid, uid).unwrap(),
                format!("/private/var/folders/{suffix}")
            );
        }
        for uuid in [
            "",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA0000000Z",
            "FFFFEEEE/DDDD-CCCC-BBBB-AAAA00000000",
        ] {
            assert!(user_folder(uuid, 0).is_none());
        }
    }

    #[test]
    fn provision_only_requested_local_accounts_without_replacing_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(tmp.path());
        let users = vfs
            .data_dir
            .join("private/var/db/dslocal/nodes/Default/users");
        fs::create_dir_all(&users).unwrap();
        let write = |name: &str, home: &str, uid: &str, uuid: &str| {
            let mut record = Dictionary::new();
            for (key, value) in [
                ("name", name),
                ("home", home),
                ("uid", uid),
                ("gid", uid),
                ("generateduid", uuid),
            ] {
                record.insert(key.into(), Value::Array(vec![value.into()]));
            }
            Value::Dictionary(record)
                .to_file_binary(users.join(format!("{name}.plist")))
                .unwrap();
        };
        write(
            "root",
            "/var/root",
            "0",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA00000000",
        );
        write(
            "_securityagent",
            "/var/db/securityagent",
            "92",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA0000005C",
        );
        write(
            "_softwareupdate",
            "/var/db/softwareupdate",
            "200",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA000000C8",
        );
        let services = [
            (
                205,
                "_locationd",
                "locationd",
                "zyxvpxvq6csfxvn_n00000sm00006d",
            ),
            (
                263,
                "_analyticsd",
                "analyticsd",
                "zyxvpxvq6csfxvn_n000010w000087",
            ),
            (289, "_biome", "biome", "zyxvpxvq6csfxvn_n0000144000091"),
            (
                242,
                "_nsurlsessiond",
                "nsurlsessiond",
                "zyxvpxvq6csfxvn_n00000y800007k",
            ),
            (
                260,
                "_applepay",
                "applepay",
                "zyxvpxvq6csfxvn_n000010h000084",
            ),
            (
                274,
                "_installcoordinationd",
                "installcoordinationd",
                "zyxvpxvq6csfxvn_n000012800008k",
            ),
            (
                278,
                "_accessoryupdater",
                "accessoryupdater",
                "zyxvpxvq6csfxvn_n000012r00008p",
            ),
            (
                294,
                "_audiomxd",
                "audiomxd",
                "zyxvpxvq6csfxvn_n000014r000096",
            ),
        ];
        for (uid, name, home, _) in services {
            write(
                name,
                &format!("/var/db/{home}"),
                &uid.to_string(),
                &format!("FFFFEEEE-DDDD-CCCC-BBBB-AAAA{uid:08X}"),
            );
        }
        write(
            "_trustd",
            "/var/empty",
            "282",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA0000011A",
        );
        write(
            "lee",
            "/Users/lee",
            "501",
            "EDE86E60-533F-42D7-BFBC-568B89038A9B",
        );
        let folders = vfs.data_dir.join("private/var/folders");
        prepare_user(&vfs, 0).unwrap();
        assert!(
            vfs.data_dir
                .join("private/var/root/Library/Preferences")
                .is_dir()
        );
        assert!(folders.join("zz/zyxvpxvq6csfxvn_n0000000000000/T").is_dir());
        assert!(!folders.join("zz/zyxvpxvq6csfxvn_n00000bh00002w").exists());
        assert!(!vfs.data_dir.join("private/var/db/securityagent").exists());
        assert!(!vfs.data_dir.join("private/var/db/softwareupdate").exists());
        let trust = vfs.data_dir.join("private/var/protected/trustd/private");
        assert!(!trust.exists());
        assert_eq!(
            prepare_user(&vfs, 282).unwrap().as_deref(),
            Some("/var/empty")
        );
        assert!(vfs.data_dir.join("private/var/empty").is_dir());
        assert!(trust.is_dir());
        assert!(fs::read_dir(&trust).unwrap().next().is_none());
        for (path, expected) in [
            ("/var/protected/trustd", (282, 0, 0o755)),
            ("/var/protected/trustd/private", (0, 0, 0o777)),
            ("/var/root/Library/Containers", (0, 0, 0o700)),
        ] {
            let dir = vfs.stat("/", path, true).unwrap();
            assert_eq!((dir.uid, dir.gid, dir.mode & 0o777), expected);
        }
        let cache = vfs
            .stat(
                "/",
                "/var/folders/zz/zyxvpxvq6csfxvn_n000013800008t/C",
                true,
            )
            .unwrap();
        assert_eq!((cache.uid, cache.gid), (282, 282));
        assert_eq!(
            prepare_user(&vfs, 92).unwrap().as_deref(),
            Some("/var/db/securityagent")
        );
        let home = vfs.stat("/", "/var/db/securityagent", true).unwrap();
        assert_eq!((home.uid, home.gid), (92, 92));
        for kind in ["0", "C", "T"] {
            let path = format!("/var/folders/zz/zyxvpxvq6csfxvn_n00000bh00002w/{kind}");
            let dir = vfs.stat("/", &path, true).unwrap();
            assert_eq!((dir.uid, dir.gid), (92, 92));
        }
        assert_eq!(
            prepare_user(&vfs, 200).unwrap().as_deref(),
            Some("/var/db/softwareupdate")
        );
        let home = vfs.stat("/", "/var/db/softwareupdate", true).unwrap();
        assert_eq!((home.uid, home.gid), (200, 200));
        for kind in ["0", "C", "T"] {
            let path = format!("/var/folders/zz/zyxvpxvq6csfxvn_n00000s0000068/{kind}");
            let dir = vfs.stat("/", &path, true).unwrap();
            assert_eq!((dir.uid, dir.gid), (200, 200));
        }
        for (uid, _, home, key) in services {
            let path = format!("/var/db/{home}");
            assert!(!vfs.data_dir.join(format!("private{path}")).exists());
            assert_eq!(prepare_user(&vfs, uid).unwrap().as_ref(), Some(&path));
            let dir = vfs.stat("/", &path, true).unwrap();
            assert_eq!((dir.uid, dir.gid), (uid, uid));
            for kind in ["0", "T", "C"] {
                let path = format!("/var/folders/zz/{key}/{kind}");
                let dir = vfs.stat("/", &path, true).unwrap();
                assert_eq!((dir.uid, dir.gid), (uid, uid));
            }
        }
        // A matching uid suffix on a different UUID is insufficient.
        let unrelated = "zz/ayxvpxvq6csfxvn_n00000bh00002w/T";
        fs::create_dir_all(folders.join(unrelated)).unwrap();
        let dir = vfs
            .stat("/", &format!("/var/folders/{unrelated}"), true)
            .unwrap();
        assert_eq!((dir.uid, dir.gid), (0, 0));
        assert!(prepare_user(&vfs, 501).unwrap().is_none());
        assert!(!vfs.data_dir.join("Users/lee").exists());
        fs::create_dir_all(vfs.data_dir.join("Users/lee")).unwrap();
        prepare_user(&vfs, 501).unwrap();
        for kind in ["Containers", "Group Containers"] {
            let dir = vfs
                .stat("/", &format!("/Users/lee/Library/{kind}"), true)
                .unwrap();
            assert_eq!((dir.uid, dir.gid, dir.mode & 0o777), (501, 501, 0o700));
        }
        let existing = folders.join("xq/m6wr2l7x1dggxw_t5rk0w_lc0000gn/C/saved");
        fs::write(&existing, b"keep").unwrap();
        let saved = vfs
            .stat(
                "/",
                "/var/folders/xq/m6wr2l7x1dggxw_t5rk0w_lc0000gn/C/saved",
                true,
            )
            .unwrap();
        assert_eq!((saved.uid, saved.gid), (501, 501));
        prepare_user(&vfs, 501).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"keep");
        write(
            "_securityagent",
            "/var/db/elsewhere",
            "92",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA0000005C",
        );
        assert!(prepare_user(&vfs, 92).unwrap().is_none());
        assert!(!vfs.data_dir.join("private/var/db/elsewhere").exists());
    }

    fn view(path: &str, source: &Value) -> Value {
        let original = tempfile::NamedTempFile::new().unwrap();
        source.to_file_binary(original.path()).unwrap();
        let mut size = 0;
        let file = Profile::Core
            .open(path, original.reopen().unwrap(), &mut size)
            .unwrap();
        assert_eq!(file.metadata().unwrap().len(), size);
        assert_eq!(Value::from_file(original.path()).unwrap(), *source);
        Value::from_reader(file).unwrap()
    }

    #[test]
    fn search_policy_is_visible_in_guest_and_preserves_edits() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let mut vfs = crate::vfs::GuestVfs::empty_at(tmp.path());
        let dir = vfs
            .rootfs_dir
            .join("System/Library/OpenDirectory/Configurations");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Search.plist"), b"default").unwrap();
        prepare_data(&vfs).unwrap();
        let policy = vfs
            .stat(
                "/",
                "/Library/Preferences/OpenDirectory/Configurations//Search.plist",
                true,
            )
            .unwrap()
            .host_path
            .unwrap();
        assert_eq!(fs::read(&policy).unwrap(), b"default");
        fs::write(&policy, b"edited").unwrap();
        prepare_data(&vfs).unwrap();
        assert_eq!(fs::read(&policy).unwrap(), b"edited");
        assert_eq!(fs::read(dir.join("Search.plist")).unwrap(), b"default");
    }

    #[test]
    fn seed_empty_directory_node_only_once() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let vfs = crate::vfs::GuestVfs::empty_at(tmp.path());
        let template = vfs
            .rootfs_dir
            .join("System/Library/DirectoryServices/DefaultLocalDB/Default");
        for kind in ["users", "groups"] {
            fs::create_dir_all(template.join(kind)).unwrap();
            fs::write(template.join(kind).join("test.plist"), b"default").unwrap();
        }
        prepare_data(&vfs).unwrap();
        let node = vfs.data_dir.join("private/var/db/dslocal/nodes/Default");
        let user = node.join("users/test.plist");
        let group = node.join("groups/test.plist");
        assert_eq!(fs::read(&user).unwrap(), b"default");
        fs::write(&user, b"edited").unwrap();
        fs::remove_file(&group).unwrap();
        prepare_data(&vfs).unwrap();
        assert_eq!(fs::read(&user).unwrap(), b"edited");
        assert!(!group.exists());
    }

    #[test]
    fn core_registry_matches_directory_and_preserves_other_settings() {
        let mut jobs = Dictionary::new();
        let mut entries = Vec::new();
        for label in CORE.iter().copied().chain(["com.apple.extra"]) {
            let name = format!("{label}.plist");
            let mut job = Dictionary::new();
            job.insert("Label".into(), label.into());
            jobs.insert(name.clone(), job.into());
            entries.push(GuestDirEntry {
                name,
                ino: 1,
                d_type: crate::vfs::DT_REG,
            });
        }
        let notifyd = view(NOTIFYD_PLIST, &jobs["com.apple.notifyd.plist"]);
        let mut registry = Dictionary::new();
        registry.insert("LaunchDaemons".into(), jobs.into());
        registry.insert("Other".into(), "untouched".into());
        let filtered = view(REGISTRY, &registry.into());
        let filtered = filtered.as_dictionary().unwrap();
        assert_eq!(filtered["Other"].as_string(), Some("untouched"));
        let jobs = filtered["LaunchDaemons"].as_dictionary().unwrap();
        Profile::Core.filter_directory("/System/Library/LaunchDaemons", &mut entries);
        assert_eq!(jobs.len(), CORE.len());
        assert_eq!(entries.len(), jobs.len());
        for entry in entries {
            let job = &jobs[&entry.name];
            if entry.name == "com.apple.notifyd.plist" {
                assert_eq!(job, &notifyd);
                assert_eq!(
                    job.as_dictionary().unwrap()["RunAtLoad"].as_boolean(),
                    Some(true)
                );
            } else {
                assert!(!job.as_dictionary().unwrap().contains_key("RunAtLoad"));
            }
        }
    }

    #[test]
    fn only_the_init_image_gets_the_boot_profile() {
        for ls in [false, true] {
            assert_eq!(Profile::select(false, false, ls, false), Profile::Core);
            assert_eq!(Profile::select(false, true, ls, false), Profile::Core);
            assert_eq!(
                Profile::select(true, true, ls, false),
                Profile::FullGraphics
            );
        }
        assert_eq!(
            Profile::select(true, false, true, false),
            Profile::LaunchServicesProbe
        );
        assert_eq!(
            Profile::select(true, false, false, false),
            Profile::Unfiltered
        );
        assert_eq!(
            Profile::for_process(101, "/sbin/launchd"),
            Profile::Unfiltered
        );
        assert_eq!(Profile::for_process(1, "/bin/sh"), Profile::Unfiltered);
    }

    #[test]
    fn full_graphics_preserves_all_daemons_and_agents_in_both_views() {
        let mut jobs = Dictionary::new();
        for (dir, label) in [
            ("LaunchAgents", "com.apple.unlisted"),
            ("LaunchAgents", "com.apple.mbuseragent"),
            ("LaunchDaemons", "com.apple.powerd"),
            ("LaunchDaemons", "com.apple.mbusertrampoline"),
        ] {
            let name = format!("{label}.plist");
            let path = format!("/System/Library/{dir}");
            let mut job = Dictionary::new();
            job.insert("Label".into(), label.into());
            jobs.insert(format!("{path}/{name}"), job.into());
            let mut entries = vec![GuestDirEntry {
                name,
                ino: 1,
                d_type: crate::vfs::DT_REG,
            }];
            Profile::FullGraphics.filter_directory(&path, &mut entries);
            assert_eq!(entries.len(), 1);
        }
        let mut registry = Dictionary::new();
        registry.insert("LaunchDaemons".into(), jobs.into());
        let registry = Value::Dictionary(registry);
        let original = tempfile::NamedTempFile::new().unwrap();
        registry.to_file_binary(original.path()).unwrap();
        let mut size = 0;
        let file = Profile::FullGraphics
            .open(REGISTRY, original.reopen().unwrap(), &mut size)
            .unwrap();
        assert_eq!(file.metadata().unwrap().len(), size);
        assert_eq!(Value::from_reader(file).unwrap(), registry);
    }

    #[test]
    fn graphical_retry_limits_preserve_jobs_and_longer_intervals() {
        let path = "/System/Library/LaunchDaemons/com.apple.locationd.plist";
        for interval in [None, Some(3u64), Some(90)] {
            let mut job = Dictionary::new();
            job.insert("Label".into(), "com.apple.locationd".into());
            job.insert("KeepAlive".into(), true.into());
            if let Some(s) = interval {
                job.insert("ThrottleInterval".into(), s.into());
            }
            let original = tempfile::NamedTempFile::new().unwrap();
            Value::Dictionary(job.clone())
                .to_file_binary(original.path())
                .unwrap();
            for profile in [Profile::FullGraphics, Profile::Unfiltered] {
                let mut size = 0;
                let file = profile
                    .open(path, original.reopen().unwrap(), &mut size)
                    .unwrap();
                let mut expected = job.clone();
                if profile == Profile::FullGraphics {
                    expected.insert(
                        "ThrottleInterval".into(),
                        interval.unwrap_or(0).max(30).into(),
                    );
                }
                assert_eq!(
                    Value::from_reader(file).unwrap(),
                    Value::Dictionary(expected)
                );
            }
        }
    }

    #[test]
    #[ignore = "requires the prepared firmware registry"]
    fn graphical_registry_keeps_every_firmware_job_and_endpoint() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let source = std::path::PathBuf::from(runtime)
            .join("rootfs")
            .join(&REGISTRY[1..]);
        let mut size = 0;
        let file = Profile::FullGraphics
            .open(REGISTRY, File::open(&source).unwrap(), &mut size)
            .unwrap();
        let mut actual = Value::from_reader(file).unwrap();
        let expected = Value::from_file(&source).unwrap();
        let jobs = actual
            .as_dictionary_mut()
            .unwrap()
            .get_mut("LaunchDaemons")
            .unwrap()
            .as_dictionary_mut()
            .unwrap();
        let original = expected.as_dictionary().unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap();
        let mut changed = 0;
        for (path, job) in jobs.iter_mut() {
            let prior = &original[path];
            if prior == job {
                continue;
            }
            changed += 1;
            let dict = job.as_dictionary_mut().unwrap();
            if path == CFPREFSD_PLIST
                && !prior
                    .as_dictionary()
                    .unwrap()
                    .contains_key("ThrottleInterval")
            {
                assert_eq!(
                    dict.remove("ThrottleInterval")
                        .unwrap()
                        .as_unsigned_integer(),
                    Some(3)
                );
            }
            let key = if eager_graphics_job(path) {
                assert_eq!(dict["RunAtLoad"].as_boolean(), Some(true));
                "RunAtLoad"
            } else {
                let minimum = graphics_retry_backoff(path).expect("unexpected job change");
                assert_eq!(
                    dict["ThrottleInterval"].as_unsigned_integer(),
                    Some(minimum)
                );
                "ThrottleInterval"
            };
            match prior.as_dictionary().unwrap().get(key) {
                Some(v) => {
                    dict.insert(key.into(), v.clone());
                }
                None => {
                    dict.remove(key);
                }
            }
            assert_eq!(&*job, prior, "{path}");
        }
        eprintln!(
            "graphics registry checked {} jobs, {changed} scheduling changes",
            jobs.len()
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn only_graphical_boots_start_login_dependencies_early() {
        use std::io::Read;
        const WINDOW_SERVER: &str = "/System/Library/LaunchDaemons/com.apple.WindowServer.plist";
        let mut jobs = Dictionary::new();
        for label in CORE.iter().chain(LAUNCH_SERVICES).copied().chain([
            "com.apple.WindowServer",
            "com.apple.hidd",
            "com.apple.runningboardd",
            "com.apple.AppSSODaemon",
            "other",
        ]) {
            let mut job = Dictionary::new();
            job.insert("Label".into(), label.into());
            job.insert("KeepAlive".into(), true.into());
            jobs.insert(
                format!("/System/Library/LaunchDaemons/{label}.plist"),
                job.into(),
            );
        }
        let mut registry = Dictionary::new();
        registry.insert("LaunchDaemons".into(), jobs.clone().into());
        for (path, source) in [
            (REGISTRY, Value::Dictionary(registry)),
            (NOTIFYD_PLIST, jobs[NOTIFYD_PLIST].clone()),
            (LSD_PLIST, jobs[LSD_PLIST].clone()),
            (WINDOW_SERVER, jobs[WINDOW_SERVER].clone()),
        ] {
            let original = tempfile::NamedTempFile::new().unwrap();
            source.to_file_binary(original.path()).unwrap();
            let bytes = std::fs::read(original.path()).unwrap();
            for profile in [
                Profile::Unfiltered,
                Profile::FullGraphics,
                Profile::LaunchServicesProbe,
            ] {
                let mut size = bytes.len() as u64;
                let mut file = profile
                    .open(path, original.reopen().unwrap(), &mut size)
                    .unwrap();
                let mut view = Vec::new();
                file.read_to_end(&mut view).unwrap();
                assert_eq!(size, view.len() as u64);
                let graphical = profile == Profile::FullGraphics;
                if matches!(path, LSD_PLIST | WINDOW_SERVER) && graphical {
                    let mut expected = jobs[path].clone();
                    expected
                        .as_dictionary_mut()
                        .unwrap()
                        .insert("RunAtLoad".into(), true.into());
                    assert_eq!(
                        Value::from_reader(std::io::Cursor::new(view)).unwrap(),
                        expected
                    );
                } else if path == REGISTRY && profile != Profile::Unfiltered {
                    let plist = Value::from_reader(std::io::Cursor::new(view)).unwrap();
                    let kept = plist.as_dictionary().unwrap()["LaunchDaemons"]
                        .as_dictionary()
                        .unwrap();
                    let mut entries: Vec<_> = jobs
                        .keys()
                        .map(|name| GuestDirEntry {
                            name: name.rsplit('/').next().unwrap().to_owned(),
                            ino: 1,
                            d_type: crate::vfs::DT_REG,
                        })
                        .collect();
                    profile.filter_directory("/System/Library/LaunchDaemons", &mut entries);
                    let count = if profile == Profile::FullGraphics {
                        jobs.len()
                    } else {
                        CORE.len() + LAUNCH_SERVICES.len()
                    };
                    assert_eq!(kept.len(), count);
                    assert_eq!(entries.len(), kept.len());
                    for label in CORE.iter().chain(LAUNCH_SERVICES) {
                        let filename = format!("{label}.plist");
                        assert!(
                            kept.contains_key(&format!("/System/Library/LaunchDaemons/{filename}"))
                        );
                        assert!(entries.iter().any(|e| e.name == filename));
                    }
                    for (key, job) in kept {
                        let mut expected = jobs[key].clone();
                        if graphical
                            && key
                                == "/System/Library/LaunchDaemons/com.apple.cfprefsd.xpc.daemon.plist"
                        {
                            expected
                                .as_dictionary_mut()
                                .unwrap()
                                .insert("ThrottleInterval".into(), 3u64.into());
                        }
                        if graphical
                            && matches!(
                                job.as_dictionary().unwrap()["Label"].as_string().unwrap(),
                                LSD | "com.apple.coreservicesd"
                                    | "com.apple.cfprefsd.xpc.daemon"
                                    | "com.apple.WindowServer"
                                    | "com.apple.hidd"
                                    | "com.apple.runningboardd"
                                    | "com.apple.AppSSODaemon"
                            )
                        {
                            expected
                                .as_dictionary_mut()
                                .unwrap()
                                .insert("RunAtLoad".into(), true.into());
                        }
                        assert_eq!(job, &expected);
                    }
                } else {
                    assert_eq!(view, bytes);
                }
            }
        }
    }
}
