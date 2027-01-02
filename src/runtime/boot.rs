//! The default boot profile restricts PID 1's view of the system jobs to
//! the core daemons. Each additional service needs a separate host worker.
//! Keep the registry and the fallback directory scan consistent, without
//! modifying the prepared firmware or the view seen by client processes.
use super::{EINVAL, ENOENT, GuestDirEntry, files::errno};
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

// The original minimal profile is the control group. Match plist basenames
// within a domain, never Label (Dock's Label is com.apple.Dock.agent).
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
    "com.apple.pluginkit.pkd",
    "com.apple.secinitd",
    "com.apple.secd",
    "com.apple.trustd.agent",
    "com.apple.containermanagerd",
    "com.apple.CoreAuthentication.agent",
    "com.apple.WindowManager",
    "com.apple.SystemUIServer",
    "com.apple.Dock",
    "com.apple.Finder",
    "com.apple.security.agent",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.controlcenter",
    "com.apple.TextInputMenuAgent",
    "com.apple.talagent",
    "com.apple.coreservices.sharedfilelistd",
    "com.apple.coreservices.uiagent",
    "com.apple.uikitsystemapp",
    "com.apple.iconservices.iconservicesagent",
];

const DAEMONS: &str = "/System/Library/LaunchDaemons";
const AGENTS: &str = "/System/Library/LaunchAgents";

// These agents were already visible in MinimalGraphics. Only the system
// lsd is an eager dependency. The user lsd and wallpaper launch via Mach.
const MINIMAL_DEMAND_AGENTS: &[&str] = &[
    LSD,
    "com.apple.wallpaper",
    "com.apple.pboard",
    "com.apple.pbs",
];

// Admit additional app dependencies in batches. Even a Mach-only job
// can have clients during login. See docs/phase5-login-services.md.
const DEMAND_DAEMONS: &[&str] = &[
    "com.apple.SCHelper",
    "com.apple.mDNSResponder",
    "com.apple.ContainerMigrationService",
    "com.apple.installandsetup.systemmigrationd",
    "com.apple.bsd.dirhelper",
    "com.apple.xpc.roleaccountd",
    "com.apple.diskimagesiod.ram",
    // Setup Assistant connects during first boot. Without this endpoint
    // its suspended NSXPCConnection is released after 60 seconds.
    "com.apple.InstallerProgress",
    "com.apple.mbsystemadministration",
    "com.apple.mbusertrampoline",
    "com.apple.FileCoordination",
    "com.apple.audio.AudioComponentRegistrar.daemon",
    "com.apple.printtool.daemon",
];
const DEMAND_AGENTS: &[&str] = &[
    // libsystem_secinit asks for migration on first creation of a sandbox
    // container. Keep the firmware's per-user session restrictions intact.
    "com.apple.ContainerMigrationService",
    "com.apple.mbbackgrounduseragent",
    "com.apple.mbfloagent",
    "com.apple.mbuseragent",
    // AuthKit requests com.apple.ak.auth.xpc from the new Aqua session
    // even if the user chooses to set up their Apple Account later.
    "com.apple.akd",
    "com.apple.FontRegistryUIAgent",
    "com.apple.FontValidator",
    "com.apple.FontWorker",
    "com.apple.applespell",
    "com.apple.audio.AudioComponentRegistrar",
    "com.apple.colorsync.useragent",
    "com.apple.helpd",
    "com.apple.printtool.agent",
    "com.apple.printuitool.agent",
    "com.apple.quicklook",
    "com.apple.quicklook.ThumbnailsAgent",
    "com.apple.quicklook.ui.helper",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphicsJob {
    Core,
    OnDemand,
    Disabled,
}

impl GraphicsJob {
    fn configure(self, path: &str, job: &mut plist::Dictionary) -> bool {
        match self {
            Self::Core => configure_graphics_job(path, job),
            Self::OnDemand => {
                // Keep the Mach dictionary (including endpoint options),
                // session limits and firmware disable conditions intact.
                // Never pass through the eager graphics scheduler.
                for key in [
                    "RunAtLoad",
                    "KeepAlive",
                    "OnDemand",
                    "LaunchEvents",
                    "PublishesEvents",
                    "StartInterval",
                    "StartCalendarInterval",
                    "StartOnMount",
                    "WatchPaths",
                    "QueueDirectories",
                ] {
                    job.remove(key);
                }
            }
            Self::Disabled => return false,
        }
        true
    }
}

pub(super) fn prepare_data(vfs: &GuestVfs) -> io::Result<()> {
    seed_directory(vfs)?;
    if crate::system_services_enabled() {
        if std::env::var_os("WSM_REIMS_DLL").is_some() {
            super::net::prepare_network(&vfs.data_dir)?;
        }
        for path in [
            "/Users",
            "/private/var/log",
            "/private/var/run",
            "/private/var/tmp",
            "/private/tmp",
            "/private/var/root/Library/Caches",
        ] {
            make_dir(vfs, path)?;
        }
        if std::env::var_os("WSM_REIMS_DLL").is_some()
            && !vfs.data_dir.join("private/var/db/.AppleSetupDone").try_exists()?
        {
            prepare_user(vfs, 248)?;
        }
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
        248 | 501.. => {
            // loginwindow and Setup Assistant expect the standard per-user
            // Library roots to exist before they hand off to Aqua. Windows
            // Data volumes do not carry the macOS home skeleton by default.
            let home = if uid == 248 {
                "/private/var/setup"
            } else {
                &user.home
            };
            for kind in [
                "Application Support",
                "Autosave Information",
                "Caches",
                "Containers",
                "Group Containers",
                "Preferences",
                "Saved Application State",
            ] {
                make_dir(vfs, &format!("{home}/Library/{kind}"))?;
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
    TieredGraphics,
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
            crate::system_services_enabled(),
            std::env::var_os("WSM_REIMS_DLL").is_some(),
            enabled("WSM_LAUNCHSERVICES_PROBE"),
            std::env::var("WSM_GRAPHICS_SERVICES").ok().as_deref(),
            std::env::var("WSM_GRAPHICS_PROBE").ok().as_deref(),
        )
    }

    fn select(
        full: bool,
        graphics: bool,
        launch_services: bool,
        services: Option<&str>,
        legacy_probe: Option<&str>,
    ) -> Self {
        if !full {
            Self::Core
        } else if graphics {
            match (services, legacy_probe) {
                (Some("minimal"), _) | (None, Some("1")) => Self::MinimalGraphics,
                (Some("full"), _) | (None, Some("0")) => Self::FullGraphics,
                _ => Self::TieredGraphics,
            }
        } else if launch_services {
            Self::LaunchServicesProbe
        } else {
            Self::Unfiltered
        }
    }

    fn graphics_job(self, dir: &str, file: &str) -> GraphicsJob {
        use GraphicsJob::*;
        let Some(name) = file.strip_suffix(".plist") else {
            return Disabled;
        };
        let tiered = self == Self::TieredGraphics;
        match dir {
            // No IOWatchdog provider in WSM. Never expose its registration
            // ports or let the fallback scan restart it on unsuccessful exit.
            DAEMONS if name == "com.apple.watchdogd" => Disabled,
            DAEMONS
                if CORE.contains(&name)
                    || LAUNCH_SERVICES.contains(&name)
                    || GRAPHICS_DAEMONS.contains(&name) =>
            {
                Core
            }
            AGENTS if GRAPHICS_AGENTS.contains(&name) => Core,
            AGENTS if MINIMAL_DEMAND_AGENTS.contains(&name) => {
                if tiered {
                    OnDemand
                } else {
                    Core
                }
            }
            DAEMONS if tiered && DEMAND_DAEMONS.contains(&name) => OnDemand,
            AGENTS if tiered && DEMAND_AGENTS.contains(&name) => OnDemand,
            // Unreviewed jobs (in particular syslogd) stay outside this
            // profile until the impact of their login-time clients is known.
            _ => Disabled,
        }
    }

    fn filters_graphics_dir(self, path: &str) -> bool {
        matches!(self, Self::MinimalGraphics | Self::TieredGraphics)
            && matches!(
                path.rsplit('/').next(),
                Some("LaunchAgents" | "LaunchDaemons" | "LaunchAngels")
            )
    }

    pub(super) fn filter_directory(self, path: &str, entries: &mut Vec<GuestDirEntry>) {
        if self.filters_graphics_dir(path) {
            entries.retain(|e| {
                matches!(e.name.as_str(), "." | "..")
                    || self.graphics_job(path, &e.name) != GraphicsJob::Disabled
            });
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

    // None means this is not a managed job file. In particular, a plist
    // supplied by an application outside the launch directories is untouched.
    fn direct_job(self, path: &str) -> Option<GraphicsJob> {
        let (dir, name) = path.rsplit_once('/')?;
        if self.filters_graphics_dir(dir) && name.ends_with(".plist") {
            Some(self.graphics_job(dir, name))
        } else if self == Self::FullGraphics {
            Some(GraphicsJob::Core)
        } else {
            None
        }
    }

    pub(super) fn open(self, path: &str, file: File, size: &mut u64) -> Result<File, i32> {
        if self == Self::Unfiltered {
            return Ok(file);
        }
        let direct = self.direct_job(path);
        if path != REGISTRY && !(self == Self::Core && path == NOTIFYD_PLIST) {
            match direct {
                Some(GraphicsJob::Disabled) => return Err(ENOENT),
                Some(GraphicsJob::OnDemand) => {}
                Some(GraphicsJob::Core)
                    if eager_graphics_job(path) || graphics_retry_backoff(path).is_some() => {}
                _ => return Ok(file),
            }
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
                Self::MinimalGraphics | Self::TieredGraphics => {
                    self.direct_job(path).is_some_and(|policy| {
                        job.as_dictionary_mut()
                            .is_some_and(|job| policy.configure(path, job))
                    })
                }
                Self::Core => job.as_dictionary_mut().is_some_and(core_job),
                Self::LaunchServicesProbe => job
                    .as_dictionary()
                    .and_then(|dict| dict.get("Label"))
                    .and_then(Value::as_string)
                    .is_some_and(|label| self.include(label)),
                Self::FullGraphics => {
                    if let Some(job) = job.as_dictionary_mut() {
                        configure_graphics_job(path, job);
                    }
                    true
                }
                Self::Unfiltered => unreachable!(),
            });
        } else if let Some(direct) = direct {
            direct.configure(path, root);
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
    fn setup_account_with_a_large_avatar_gets_user_owned_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(tmp.path());
        let users = vfs
            .data_dir
            .join("private/var/db/dslocal/nodes/Default/users");
        fs::create_dir_all(&users).unwrap();
        fs::create_dir_all(vfs.data_dir.join("Users/lee")).unwrap();

        // Setup Assistant on 26C62 wrote a 1,052,006-byte jpegphoto for
        // the eight-ball avatar. The VFS must not need to decode the image.
        let mut record = Dictionary::new();
        record.insert(
            "jpegphoto".into(),
            Value::Array(vec![Value::Data(vec![0; 1_052_006])]),
        );
        for (key, value) in [
            ("name", "lee"),
            ("home", "/Users/lee"),
            ("uid", "501"),
            ("gid", "20"),
            ("generateduid", "EDE86E60-533F-42D7-BFBC-568B89038A9B"),
        ] {
            record.insert(key.into(), Value::Array(vec![value.into()]));
        }
        let path = users.join("lee.plist");
        Value::Dictionary(record).to_file_binary(&path).unwrap();
        let original = fs::read(&path).unwrap();
        assert!(original.len() > 1024 * 1024);

        assert_eq!(
            prepare_user(&vfs, 501).unwrap().as_deref(),
            Some("/Users/lee")
        );
        for dir in [
            "/Users/lee",
            "/Users/lee/Library/Containers",
            "/Users/lee/Library/Group Containers",
            "/var/folders/xq/m6wr2l7x1dggxw_t5rk0w_lc0000gn/T",
            "/var/folders/xq/m6wr2l7x1dggxw_t5rk0w_lc0000gn/C",
        ] {
            let st = vfs.stat("/", dir, true).unwrap();
            assert_eq!((st.uid, st.gid), (501, 20), "{dir}");
        }
        assert!(fs::read(&path).unwrap() == original);
        assert!(!vfs.data_dir.join("private/var/db/.AppleSetupDone").exists());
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
        write(
            "_mbsetupuser",
            "/var/setup",
            "248",
            "FFFFEEEE-DDDD-CCCC-BBBB-AAAA000000F8",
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
        assert_eq!(prepare_user(&vfs, 248).unwrap().as_deref(), Some("/var/setup"));
        for path in ["/var/setup", "/var/setup/Library/Preferences", "/var/setup/Library/Containers"] {
            let dir = vfs.stat("/", path, true).unwrap();
            assert_eq!((dir.uid, dir.gid), (248, 248));
        }
        assert!(!vfs.data_dir.join("private/var/db/.AppleSetupDone").exists());
        assert!(!vfs.data_dir.join("Users").exists());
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
        profile_view(Profile::Core, path, source).unwrap()
    }

    fn profile_view(profile: Profile, path: &str, source: &Value) -> Result<Value, i32> {
        let original = tempfile::NamedTempFile::new().unwrap();
        source.to_file_binary(original.path()).unwrap();
        let mut size = original.as_file().metadata().unwrap().len();
        let file = profile.open(path, original.reopen().unwrap(), &mut size);
        assert_eq!(Value::from_file(original.path()).unwrap(), *source);
        let file = file?;
        assert_eq!(file.metadata().unwrap().len(), size);
        Ok(Value::from_reader(file).unwrap())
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
            for (services, legacy, expected) in [
                (None, None, Profile::TieredGraphics),
                (None, Some("1"), Profile::MinimalGraphics),
                (None, Some("0"), Profile::FullGraphics),
                (Some("tiered"), Some("1"), Profile::TieredGraphics),
                (Some("minimal"), Some("0"), Profile::MinimalGraphics),
                (Some("full"), Some("1"), Profile::FullGraphics),
            ] {
                assert_eq!(
                    Profile::select(false, false, ls, services, legacy),
                    Profile::Core
                );
                assert_eq!(
                    Profile::select(false, true, ls, services, legacy),
                    Profile::Core
                );
                assert_eq!(Profile::select(true, true, ls, services, legacy), expected);
                assert_eq!(
                    Profile::select(true, false, ls, services, legacy),
                    if ls {
                        Profile::LaunchServicesProbe
                    } else {
                        Profile::Unfiltered
                    }
                );
            }
        }
        assert_eq!(
            Profile::for_process(101, "/sbin/launchd"),
            Profile::Unfiltered
        );
        assert_eq!(Profile::for_process(1, "/bin/sh"), Profile::Unfiltered);
    }

    #[test]
    fn tiered_jobs_keep_only_requested_triggers_in_all_three_views() {
        let mut options = Dictionary::new();
        options.insert("ResetAtClose".into(), true.into());
        let mut endpoints = Dictionary::new();
        endpoints.insert("test.endpoint".into(), options.into());
        let mut demand = Dictionary::new();
        demand.insert("Label".into(), "com.apple.wallpaper.agent".into());
        demand.insert("MachServices".into(), endpoints.into());
        demand.insert("LimitLoadToSessionType".into(), "Aqua".into());
        demand.insert("ThrottleInterval".into(), 75u64.into());
        demand.insert("Disabled".into(), false.into());
        demand.insert("Program".into(), "/bin/example".into());
        let expected = Value::Dictionary(demand.clone());
        for key in [
            "RunAtLoad",
            "KeepAlive",
            "LaunchEvents",
            "PublishesEvents",
            "OnDemand",
            "StartOnMount",
            "StartCalendarInterval",
            "StartInterval",
            "WatchPaths",
            "QueueDirectories",
        ] {
            demand.insert(key.into(), true.into());
        }
        let source = Value::Dictionary(demand);
        let mut jobs = Dictionary::new();
        let profile = Profile::TieredGraphics;
        for (dir, name, visible) in [
            (AGENTS, "com.apple.wallpaper", true),
            (AGENTS, "com.apple.akd", true),
            (DAEMONS, "com.apple.akd", false),
            (AGENTS, "com.apple.quicklook.ThumbnailsAgent", true),
            (DAEMONS, "com.apple.InstallerProgress", true),
            (DAEMONS, "com.apple.FileCoordination", true),
            (DAEMONS, "com.apple.watchdogd", false),
            (DAEMONS, "com.apple.syslogd", false),
            (DAEMONS, "com.apple.wallpaper", false),
            (AGENTS, "com.apple.unknown", false),
        ] {
            let file = format!("{name}.plist");
            let path = format!("{dir}/{file}");
            jobs.insert(path.clone(), source.clone());
            let mut entries = [".", "..", &file]
                .map(|name| GuestDirEntry {
                    name: name.into(),
                    ino: 1,
                    d_type: crate::vfs::DT_REG,
                })
                .to_vec();
            profile.filter_directory(dir, &mut entries);
            assert_eq!(entries.len(), 2 + usize::from(visible), "{path}");
            let actual = profile_view(profile, &path, &source);
            assert_eq!(
                actual,
                visible.then(|| expected.clone()).ok_or(ENOENT),
                "{path}"
            );
        }
        let mut registry = Dictionary::new();
        registry.insert("LaunchDaemons".into(), jobs.into());
        let registry = profile_view(profile, REGISTRY, &registry.into()).unwrap();
        let jobs = registry.as_dictionary().unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap();
        assert_eq!(jobs.len(), 5);
        for (path, job) in jobs {
            assert_eq!(job, &expected, "{path}");
            assert_eq!(job, &profile_view(profile, path, &source).unwrap());
        }
        let wallpaper = format!("{AGENTS}/com.apple.wallpaper.plist");
        assert_eq!(
            profile_view(Profile::MinimalGraphics, &wallpaper, &source).unwrap(),
            source
        );
        assert_eq!(
            profile_view(
                Profile::MinimalGraphics,
                &format!("{DAEMONS}/com.apple.FileCoordination.plist"),
                &source
            ),
            Err(ENOENT)
        );
        assert_eq!(
            profile_view(profile, "/Library/Preferences/org.wsm.probe.plist", &source).unwrap(),
            source
        );
    }

    #[test]
    fn tiered_scheduling_distinguishes_domains_and_preserves_the_dock() {
        let profile = Profile::TieredGraphics;
        let mut job = Dictionary::new();
        job.insert("Label".into(), LSD.into());
        job.insert("KeepAlive".into(), true.into());
        let mut mach = Dictionary::new();
        mach.insert("com.apple.lsd.mapdb".into(), true.into());
        job.insert("MachServices".into(), mach.into());
        let user = format!("{AGENTS}/{LSD}.plist");
        let original = Value::Dictionary(job.clone());
        let agent = profile_view(profile, &user, &original).unwrap();
        let daemon = profile_view(profile, LSD_PLIST, &original).unwrap();
        job.remove("KeepAlive");
        assert_eq!(agent, Value::Dictionary(job.clone()));
        job.insert("KeepAlive".into(), true.into());
        job.insert("RunAtLoad".into(), true.into());
        assert_eq!(daemon, Value::Dictionary(job.clone()));
        job.insert("Label".into(), "com.apple.Dock.agent".into());
        let original = Value::Dictionary(job);
        let dock = format!("{AGENTS}/com.apple.Dock.plist");
        assert_eq!(profile_view(profile, &dock, &original).unwrap(), original);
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
    fn tiered_firmware_matches_the_scan_and_preserves_all_demand_endpoints() {
        let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
        let root = std::path::PathBuf::from(runtime).join("rootfs");
        let profile = Profile::TieredGraphics;
        let source = Value::from_file(root.join(&REGISTRY[1..])).unwrap();
        let baseline = profile_view(Profile::MinimalGraphics, REGISTRY, &source).unwrap();
        let tiered = profile_view(profile, REGISTRY, &source).unwrap();
        let jobs = tiered.as_dictionary().unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap();
        let minimal = baseline.as_dictionary().unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap();
        let original = source.as_dictionary().unwrap()["LaunchDaemons"]
            .as_dictionary()
            .unwrap();
        let mut scanned = 0;
        for dir in [DAEMONS, AGENTS, "/System/Library/LaunchAngels"] {
            let mut entries: Vec<_> = fs::read_dir(root.join(&dir[1..]))
                .unwrap()
                .map(|entry| GuestDirEntry {
                    name: entry.unwrap().file_name().into_string().unwrap(),
                    ino: 1,
                    d_type: crate::vfs::DT_REG,
                })
                .collect();
            profile.filter_directory(dir, &mut entries);
            for entry in entries {
                let path = format!("{dir}/{}", entry.name);
                let file = File::open(root.join(&path[1..])).unwrap();
                let mut size = file.metadata().unwrap().len();
                let file = profile.open(&path, file, &mut size).unwrap();
                assert_eq!(file.metadata().unwrap().len(), size);
                assert_eq!(Value::from_reader(file).unwrap(), jobs[&path], "{path}");
                scanned += 1;
            }
        }
        assert_eq!(scanned, jobs.len());
        assert!(minimal.keys().all(|path| jobs.contains_key(path)));
        assert_eq!(
            jobs.len() - minimal.len(),
            DEMAND_DAEMONS.len() + DEMAND_AGENTS.len()
        );
        let mut demand = 0;
        for (path, job) in jobs {
            if profile.direct_job(path) != Some(GraphicsJob::OnDemand) {
                assert_eq!(job, &minimal[path], "changed core job {path}");
                continue;
            }
            demand += 1;
            let job = job.as_dictionary().unwrap();
            let prior = original[path].as_dictionary().unwrap();
            for key in [
                "Label",
                "MachServices",
                "LimitLoadToSessionType",
                "Disabled",
            ] {
                assert_eq!(job.get(key), prior.get(key), "{path}: {key}");
            }
            let mach = job["MachServices"].as_dictionary().unwrap();
            assert!(
                mach.values().any(|v| v.as_boolean() == Some(true)
                    || v.as_dictionary()
                        .is_some_and(|opts| !opts.contains_key("HideUntilCheckIn")
                            && !opts.contains_key("_ExperimentalNonLaunching"))),
                "no usable Mach endpoint: {path}"
            );
            assert!(!job.contains_key("RunAtLoad") && !job.contains_key("KeepAlive"));
            assert!(!job.contains_key("LaunchEvents") && !job.contains_key("PublishesEvents"));
            eprintln!(
                "{path} {:?} {:?} {:?}",
                job["Label"],
                job.get("LimitLoadToSessionType"),
                mach.keys().collect::<Vec<_>>()
            );
        }
        assert_eq!(
            demand,
            MINIMAL_DEMAND_AGENTS.len() + DEMAND_DAEMONS.len() + DEMAND_AGENTS.len()
        );
        eprintln!(
            "{} minimal, {} tiered, {demand} on demand",
            minimal.len(),
            jobs.len()
        );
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
