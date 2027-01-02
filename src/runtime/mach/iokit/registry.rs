//! The Phase 5 IOService plane. Entry IDs match io_registry_entry_get_registry_entry_id
//! and the sender IDs carried by HID event queues.
use super::*;
use crate::ipc::DisplayMode;
use crate::ipc::disk::Container;
use plist::{Dictionary, Value, XmlWriteOptions};
use std::path::Path;

pub(super) fn available(i: usize) -> bool {
    i < NODES.len() && (i != 7 || std::env::var_os("WSM_REIMS_DLL").is_some_and(|s| !s.is_empty()))
}

pub(super) fn node_name(i: usize) -> &'static str {
    NODES[i]
}

// IORegistryEntryCreateIterator can walk toward the providers. The disk
// service finds its own media by comparing the IDs of its ancestors.
pub(super) fn disk_relatives(i: usize, stage: u32, parents: bool, recursive: bool) -> Vec<usize> {
    let chain = [
        0,
        DISK_IMAGES,
        DISK_DEVICE,
        DISK_MEDIA,
        APFS_SCHEME,
        APFS_MEDIA,
        APFS_CONTAINER,
        APFS_VOLUME,
    ];
    let chain = &chain[..2 + stage.min(6) as usize];
    let Some(pos) = chain.iter().position(|&node| node == i) else {
        return vec![];
    };
    let limit = if recursive { chain.len() } else { 1 };
    if parents {
        chain[..pos].iter().rev().take(limit).copied().collect()
    } else {
        chain[pos + 1..].iter().take(limit).copied().collect()
    }
}

pub(super) fn conforms(i: usize, class: &str) -> bool {
    available(i)
        && (class == node_name(i)
            || matches!(class, "IORegistryEntry" | "OSObject")
            || (class == "IOService" && (SERVICES.contains(&i) || matches!(i, DISK_DEVICE..=APFS_VOLUME)))
            || (class == "IOTimeSyncService" && matches!(i, CLOCK_MANAGER | GPTP_MANAGER | LOCAL_CLOCK))
            || matches!(
                (i, class),
                (DISK_DEVICE, "IOBlockStorageDevice")
                    | (ETHERNET, "IONetworkController")
                    | (EN0, "IONetworkInterface")
                    | (APFS_MEDIA | APFS_VOLUME | DATA_VOLUME, "IOMedia")
                    | (APFS_SCHEME, "IOPartitionScheme")
                    | (1 | 2, "IOHIDEventService" | "IOHIDDevice")
                    | (
                        4,
                        "IOMobileFramebuffer"
                            | "IOFramebuffer"
                            | "AppleCLCD"
                            | "AppleCLCD2"
                            | "IOMobileFramebufferAP"
                    )
                    | (7, "IOAccelerator" | "IOAcceleratorES")
            ))
}

fn dict<const N: usize>(items: [(&str, Value); N]) -> Dictionary {
    items.into_iter().collect()
}

fn snapshot(i: usize, mode: DisplayMode) -> Dictionary {
    let class = if matches!(i, 0 | 8..=10) {
        "IORegistryEntry"
    } else {
        node_name(i)
    };
    let mut d = dict([
        ("IOClass", class.into()),
        ("IOName", node_name(i).into()),
        ("IORegistryEntryID", (0x1_0000_0000u64 + i as u64).into()),
    ]);
    match i {
        ETHERNET => {
            d.insert("IOMACAddress".into(), Value::Data(crate::runtime::net::MAC.to_vec()));
            d.insert("IOLinkStatus".into(), 3.into());
            d.insert("IOLinkSpeed".into(), 1_000_000_000.into());
            d.insert("built-in".into(), Value::Data(vec![1]));
        }
        EN0 => {
            d.insert("IOProviderClass".into(), NODES[ETHERNET].into());
            d.insert("BSD Name".into(), "en0".into());
            d.insert("IOInterfaceNamePrefix".into(), "en".into());
            d.insert("IOInterfaceType".into(), 6.into());
            d.insert("IOInterfaceUnit".into(), 0.into());
            d.insert("IOInterfaceIndex".into(), crate::runtime::net::EN_INDEX.into());
            d.insert("IOBuiltin".into(), true.into());
            d.insert("IOPrimaryInterface".into(), true.into());
            d.insert("IOInterfaceFlags".into(), 0x8863.into());
        }
        IO_RESOURCES => {
            d.insert("IOKit".into(), true.into());
            d.insert("IOBSD".into(), true.into());
        }
        KEY_STORE => {
            d.insert("IOProviderClass".into(), NODES[IO_RESOURCES].into());
        }
        DISK_IMAGES => {
            d.insert(
                "IOUserClientClass".into(),
                "DIDeviceCreatorUserClient".into(),
            );
        }
        DISK_DEVICE | DATA_DEVICE => {
            let internal = i == DATA_DEVICE;
            d.insert("IOUnit".into(), if internal {1} else {3}.into());
            d.insert(
                "Protocol Characteristics".into(),
                dict([
                    ("Physical Interconnect", "Virtual Interface".into()),
                    ("Physical Interconnect Location", if internal {"Internal"} else {"File"}.into()),
                ])
                .into(),
            );
            d.insert(
                "Device Characteristics".into(),
                dict([("Product Name", if internal {"WSM Data"} else {"RAM Disk"}.into())]).into(),
            );
            if !internal {
                d.insert("DiskImageURL".into(), "ram://512m".into());
                d.insert("IOProviderClass".into(), "AppleDiskImagesController".into());
            }
        }
        DISK_MEDIA | APFS_MEDIA | APFS_VOLUME | DATA_VOLUME => {
            // Disk Arbitration requires the icon dictionary even for a
            // transient device without a mounted filesystem.
            d.insert(
                "IOMediaIcon".into(),
                dict([
                    ("CFBundleIdentifier", "com.apple.coretypes".into()),
                    ("IOBundleResourceFile", "SidebarExternalDisk.icns".into()),
                ])
                .into(),
            );
            d.insert("BSD Name".into(), "disk3".into());
            d.insert("BSD Major".into(), 1.into());
            d.insert("BSD Minor".into(), 3.into());
            d.insert("BSD Unit".into(), 3.into());
            d.insert("Size".into(), u64::from(crate::ipc::disk::CAPACITY).into());
            d.insert("Preferred Block Size".into(), 512.into());
            d.insert("Whole".into(), true.into());
            d.insert("Writable".into(), true.into());
            d.insert("Ejectable".into(), true.into());
            d.insert("Removable".into(), true.into());
            d.insert("Leaf".into(), true.into());
            d.insert("Content".into(), "".into());
            d.insert("Content Hint".into(), "".into());
            if matches!(i, APFS_VOLUME | DATA_VOLUME) {
                d.insert("BSD Name".into(), "disk4s1".into());
                d.insert("BSD Unit".into(), 4.into());
                d.insert("BSD Minor".into(), 5.into());
                d.insert("Preferred Block Size".into(), 4096.into());
                d.insert("Whole".into(), false.into());
                let content = "41504653-0000-11AA-AA11-00306543ECAC";
                d.insert("Content".into(), content.into());
                d.insert("Content Hint".into(), content.into());
                d.insert("Role".into(), Value::Array(vec![]));
                d.insert("RoleValue".into(), 0.into());
                d.insert("CaseSensitive".into(), false.into());
                d.insert("FSIndex".into(), 0.into());
                d.insert("Encrypted".into(), false.into());
                if i == DATA_VOLUME {
                    // ADMSystem checks the role of statfs(/private/var/db)'s
                    // source before looking up its Disk Arbitration mount.
                    d.insert("BSD Name".into(), "disk1s1".into());
                    d.insert("BSD Unit".into(), 1.into());
                    d.insert("BSD Minor".into(), 2.into());
                    d.insert("RoleValue".into(), 0x40.into());
                    d.insert("Role".into(), Value::Array(vec!["Data".into()]));
                    d.insert("VolName".into(), "Data".into());
                    d.insert("Size".into(), (GUEST_PAGE_SIZE * 1_000_000).into());
                    d.insert("Ejectable".into(), false.into());
                    d.insert("Removable".into(), false.into());
                }
            } else if i == APFS_MEDIA {
                d.insert("BSD Name".into(), "disk4".into());
                d.insert("BSD Unit".into(), 4.into());
                d.insert("BSD Minor".into(), 4.into());
                d.insert("Preferred Block Size".into(), 4096.into());
                // The synthesized whole disk has the APFS container media
                // type UUID. The physical store has its own content type.
                let content = "EF57347C-0000-11AA-AA11-00306543ECAC";
                d.insert("Content".into(), content.into());
                d.insert("Content Hint".into(), content.into());
                d.insert("Leaf".into(), false.into());
            }
        }
        LOCAL_CLOCK => {
            d.insert("ClockIdentifier".into(), 1u64.into());
        }
        1 | 2 => {
            let (usage, product) = if i == 1 {
                (2, "WSM Pointer")
            } else {
                (6, "WSM Keyboard")
            };
            d.insert("Transport".into(), "WSM".into());
            d.insert("HIDServiceSupport".into(), true.into());
            d.insert("Product".into(), product.into());
            d.insert("Manufacturer".into(), "WSM".into());
            d.insert("PrimaryUsagePage".into(), 1.into());
            d.insert("PrimaryUsage".into(), usage.into());
            let pair = dict([("DeviceUsagePage", 1.into()), ("DeviceUsage", usage.into())]);
            d.insert("DeviceUsagePairs".into(), Value::Array(vec![pair.into()]));
            d.insert("Built-In".into(), true.into());
            d.insert(
                "IOUserClientClass".into(),
                "IOHIDEventServiceUserClient".into(),
            );
        }
        3 => {
            d.insert("IOUserClientClass".into(), "IOSurfaceRootUserClient".into());
        }
        4 => {
            let (width, height) = mode.pixels();
            d.insert("width".into(), width.into());
            d.insert("height".into(), height.into());
            d.insert("bytes-per-row".into(), (width * 4).into());
            d.insert("planes".into(), 1.into());
            d.insert("pixel-format".into(), "BGRA".into());
            d.insert("IOFBTransform".into(), 0.into());
            d.insert("IOFBOnline".into(), true.into());
            d.insert("IOMobileFramebuffer".into(), true.into());
            d.insert("IOProviderClass".into(), "AppleARMIODevice".into());
            d.insert(
                "IOUserClientClass".into(),
                "IOMobileFramebufferUserClient".into(),
            );
            d.insert("IOMFBDisplayExternal".into(), false.into());
            // SkyLight reads the scale preference only for a paravirtual
            // display. The mode timings and the framebuffer remain in pixels.
            d.insert("IOClassNameOverride".into(), "AppleParavirtDisplay".into());
            d.insert(
                "ParavirtDisplayPrefs".into(),
                dict([("scaleFactor", mode.scale().into())]).into(),
            );
            d.insert("device_type".into(), Value::Data(b"display\0".to_vec()));
            // The refresh dictionary uses 32.32 seconds and absolute Mach
            // ticks. A fixed-rate panel has identical bounds and no steps.
            let hz = 60u64;
            let period = (1u64 << 32) / hz;
            let ticks = crate::commpage::APPLE_TIMEBASE_HZ / hz;
            d.insert(
                "IOMFBDisplayRefresh".into(),
                dict([
                    ("displayMinRefreshInterval", period.into()),
                    ("displayMaxRefreshInterval", period.into()),
                    ("displayMinRefreshIntervalMachTime", ticks.into()),
                    ("displayMaxRefreshIntervalMachTime", ticks.into()),
                    ("displayRefreshStep", 0.into()),
                    ("displayRefreshStepMachTime", 0.into()),
                ])
                .into(),
            );
            let uuid = "00000000-0000-0000-0000-000000000001";
            d.insert("IOMFBUUID".into(), uuid.into());
            d.insert("DisplayContainerID".into(), uuid.into());
            // The shim scans out one BGRA8 desktop plus the Win32 cursor.
            d.insert("CursorPlane".into(), 1.into());
            d.insert(
                "IOMFBNumLayers".into(),
                dict([
                    ("MaxNumLayers", 2.into()),
                    ("FullFrameRequired", false.into()),
                ])
                .into(),
            );
            d.insert("IOMFBRGBMultiPlaneSupportKey".into(), true.into());
            d.insert(
                "IOMFBMaxSrcPixels".into(),
                dict([
                    ("MaxSrcBufferWidth", 16384.into()),
                    ("MaxSrcBufferHeight", 16384.into()),
                    ("MaxSrcRectWidth", width.into()),
                    ("MaxSrcRectTotal", (width * height).into()),
                    ("IOMFBMaxCompressedSizeInBytes", 0.into()),
                ])
                .into(),
            );
            let [cm_w, cm_h] = mode.inches().map(|n| (n * 2.54).round() as u32);
            let product = dict([
                ("ManufacturerID", "WSM".into()),
                ("LegacyManufacturerID", 0x5e6d.into()),
                ("ProductID", 1.into()),
                ("ProductName", "WSM Display".into()),
                ("SerialNumber", 1.into()),
                // EDID uses whole centimetres. Selector 29 reports inches.
                ("MaxHorizontalImageSize", cm_w.into()),
                ("MaxVerticalImageSize", cm_h.into()),
            ]);
            let xy = |x: i32, y: i32| dict([("X", x.into()), ("Y", y.into())]).into();
            let colors = dict([
                ("Red", xy(41943, 21627)),
                ("Green", xy(19661, 39322)),
                ("Blue", xy(9830, 3932)),
            ]);
            d.insert(
                "DisplayAttributes".into(),
                dict([
                    ("ProductAttributes", product.into()),
                    ("DefaultColorSpaceIsSRGB", true.into()),
                    ("Chromaticity", colors.into()),
                    ("DefaultWhitePoint", xy(20493, 21561)),
                ])
                .into(),
            );
            let color = dict([
                ("ID", 1.into()),
                ("PixelEncoding", 0.into()),
                ("Depth", 8.into()),
                ("Colorimetry", 1.into()),
                ("EOTF", 0.into()),
                ("DynamicRange", 0.into()),
                ("Range", 0.into()),
                ("Score", 1.into()),
            ]);
            d.insert("ColorElements".into(), Value::Array(vec![color.into()]));
            let axis = |active: u32, total: u32| {
                dict([
                    ("Active", active.into()),
                    ("Total", total.into()),
                    ("PreciseSyncRate", (hz << 16).into()),
                    ("SyncRate", (hz << 16).into()),
                ])
            };
            let timing = dict([
                ("ID", 1.into()),
                ("Score", 1.into()),
                ("IsPreferred", true.into()),
                ("IsVirtual", false.into()),
                ("ColorModes", Value::Array(vec![1.into()])),
                ("HorizontalAttributes", axis(width, width + 280).into()),
                ("VerticalAttributes", axis(height, height + 45).into()),
            ]);
            d.insert("TimingElements".into(), Value::Array(vec![timing.into()]));
        }
        5 => {
            // WindowServer queries HIDParameters before the event server
            // starts. HIDClickTime is a nanosecond interval, encoded as data.
            let ns = wsm_display::double_click_time().as_nanos() as u64;
            let click = Value::Data(ns.to_le_bytes().to_vec());
            let space = Value::Array(wsm_display::double_click_space().map(Value::from).to_vec());
            let params = dict([("HIDClickTime", click), ("HIDClickSpace", space)]);
            d.insert("HIDParameters".into(), params.into());
        }
        6 => {
            d.insert("model".into(), Value::Data(b"MacBookAir10,1\0".to_vec()));
        }
        10 => {
            // MobileGestalt reads iBoot's SysCfg before consulting diagnostic
            // hardware. The virtual machine has no factory-specific records.
            let data =
                |words: &[u32]| Value::Data(words.iter().flat_map(|v| v.to_le_bytes()).collect());
            d.insert(
                "syscfg-v2-data".into(),
                data(&[u32::from_be_bytes(*b"SCfg"), 24, 24, 0x20002, 0, 0]),
            );
            d.insert("housing-color".into(), data(&[1, 0, 0, 2]));
            d.insert("display-scale".into(), data(&[mode.scale()]));
        }
        9 => {
            d.insert(
                "device_type".into(),
                Value::Data(b"display-subsystem\0".to_vec()),
            );
        }
        7 => {
            d.insert("IOMatchCategory".into(), "IOAccelerator".into());
            d.insert("MetalPluginName".into(), "reims-graphics".into());
            d.insert("MetalPluginClassName".into(), "RgfxMetalDevice".into());
            d.insert("DisplayPortCount".into(), 1.into());
        }
        _ => {}
    }
    d
}

fn any(v: &Value, check: impl Fn(&Value) -> bool) -> bool {
    match v {
        Value::Array(values) => values.iter().any(check),
        _ => check(v),
    }
}

fn current_properties(
    i: usize,
    container: Option<&Container>,
    mode: DisplayMode,
    data_dir: &Path,
) -> Dictionary {
    let mut props = snapshot(i, mode);
    if i == DATA_VOLUME {
        let uuid = wsm_fwprep::cache::dsc::format_uuid(&data_volume_uuid(data_dir));
        props.insert("UUID".into(), uuid.to_ascii_uppercase().into());
    }
    if let Some(container) = container {
        if i == DISK_MEDIA {
            props.insert("Content".into(), "Apple_APFS".into());
            props.insert("Leaf".into(), false.into());
        } else if matches!(i, APFS_MEDIA | APFS_CONTAINER) {
            props.insert("UUID".into(), container.uuid.clone().into());
        } else if i == APFS_VOLUME
            && let Some(volume) = &container.volume
        {
            let uuid = wsm_fwprep::cache::dsc::format_uuid(&volume.uuid).to_ascii_uppercase();
            props.insert("UUID".into(), uuid.into());
            props.insert("VolName".into(), volume.name.clone().into());
        }
    }
    props
}

pub(super) fn accepts_with_container(
    i: usize,
    query: &Dictionary,
    container: &impl Fn() -> Option<Container>,
    mode: DisplayMode,
    data_dir: &Path,
) -> bool {
    // Service discovery usually only checks class and name. Avoid building
    // full timing and colour dictionaries for those queries.
    let props = std::cell::LazyCell::new(|| {
        if matches!(i, DISK_MEDIA..=APFS_VOLUME) {
            current_properties(i, container().as_ref(), mode, data_dir)
        } else {
            current_properties(i, None, mode, data_dir)
        }
    });
    query.iter().all(|(key, v)| match key.as_str() {
        "IOProviderClass" | "IOClass" => v.as_string().is_some_and(|class| conforms(i, class)),
        "IONameMatch" => any(v, |s| {
            s.as_string().is_some_and(|name| {
                name == node_name(i)
                    || (i == 4 && matches!(name, "disp0" | "display0" | "IOMobileFramebuffer"))
            })
        }),
        "IOPathMatch" if nested_path(i).is_some() => v.as_string() == nested_path(i),
        "IOPathMatch" => {
            v.as_string().and_then(|s| s.strip_prefix("IOService:/")) == Some(node_name(i))
        }
        "IOParentMatch" => {
            i != 0
                && v.as_dictionary().is_some_and(|parent| {
                    accepts_with_container(
                        match i {
                            DISK_DEVICE..=APFS_VOLUME => i - 1,
                            KEY_STORE => IO_RESOURCES,
                            EN0 => ETHERNET,
                            DATA_VOLUME => DATA_CONTAINER,
                            DATA_CONTAINER => DATA_DEVICE,
                            _ => 0,
                        },
                        parent,
                        container,
                        mode,
                        data_dir,
                    )
                })
        }
        "IOPropertyMatch" => any(v, |p| {
            p.as_dictionary()
                .is_some_and(|d| d.iter().all(|(k, expected)| props.get(k) == Some(expected)))
        }),
        "IOPropertyExistsMatch" => any(v, |s| s.as_string().is_some_and(|k| props.contains_key(k))),
        "IOProbeScore" | "IOKitDebug" | "IONameMatched" => true,
        _ => props.get(key) == Some(v),
    })
}

pub(super) fn matching_services(
    query: &Dictionary,
    mode: DisplayMode,
    data_dir: &Path,
) -> Vec<usize> {
    SERVICES
        .into_iter()
        .filter(|&i| available(i) && accepts_with_container(i, query, &|| None, mode, data_dir))
        .collect()
}

/// OSSerializeBinary tags carry a last-member bit in each collection. Dictionary
/// keys are NUL-terminated symbols. OSString lengths exclude a terminator.
fn write_object(out: &mut Vec<u8>, value: &Value, last: bool) -> Result<(), u32> {
    let end = if last { 1u32 << 31 } else { 0 };
    let tag = |out: &mut Vec<u8>, kind: u32, len: usize| {
        out.extend((end | (kind << 24) | len as u32).to_le_bytes());
    };
    match value {
        Value::Dictionary(d) => {
            tag(out, 1, d.len());
            for (idx, (k, v)) in d.iter().enumerate() {
                out.extend((0x0800_0000 | (k.len() + 1) as u32).to_le_bytes());
                out.extend(k.as_bytes());
                out.resize((out.len() + 1).next_multiple_of(4), 0);
                write_object(out, v, idx + 1 == d.len())?;
            }
        }
        Value::Array(a) => {
            tag(out, 2, a.len());
            for (idx, v) in a.iter().enumerate() {
                write_object(out, v, idx + 1 == a.len())?;
            }
        }
        Value::Integer(i) => {
            let n = i.as_unsigned().ok_or(BAD)?;
            tag(out, 4, if n > u32::MAX as u64 { 64 } else { 32 });
            out.extend(n.to_le_bytes());
        }
        Value::String(s) => {
            tag(out, 9, s.len());
            out.extend(s.as_bytes());
        }
        Value::Data(data) => {
            tag(out, 10, data.len());
            out.extend(data);
        }
        Value::Boolean(b) => tag(out, 11, *b as usize),
        _ => return Err(BAD),
    }
    out.resize(out.len().next_multiple_of(4), 0);
    Ok(())
}

#[cfg(test)]
pub(super) fn properties(i: usize, key: Option<&str>, binary: bool) -> Result<Vec<u8>, u32> {
    entry_properties(
        i,
        key,
        binary,
        None,
        DisplayMode::default(),
        Path::new("Data"),
    )
}

pub(super) fn entry_properties(
    i: usize,
    key: Option<&str>,
    binary: bool,
    container: Option<&Container>,
    mode: DisplayMode,
    data_dir: &Path,
) -> Result<Vec<u8>, u32> {
    if !available(i) {
        return Err(NOT_FOUND);
    }
    let mut props = current_properties(i, container, mode, data_dir);
    let value = match key {
        None => Value::Dictionary(props),
        Some(k) => props.remove(k).ok_or(NOT_FOUND)?,
    };
    let mut out = Vec::new();
    if binary {
        out.extend(0xd3u32.to_le_bytes());
        write_object(&mut out, &value, true)?;
    } else {
        value
            .to_writer_xml_with_options(&mut out, &XmlWriteOptions::default().root_element(false))
            .map_err(|_| BAD)?;
        out.push(0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(query: &Dictionary) -> Vec<usize> {
        matching_services(query, DisplayMode::default(), Path::new("Data"))
    }

    fn accepts(i: usize, query: &Dictionary) -> bool {
        accepts_with_container(
            i,
            query,
            &|| None,
            DisplayMode::default(),
            Path::new("Data"),
        )
    }

    #[test]
    fn persistent_data_slice_has_a_separate_internal_container() {
        let provider = dict([("IOProviderClass", "IOBlockStorageDevice".into())]);
        let container = dict([
            ("IOProviderClass", "AppleAPFSContainer".into()),
            ("IOParentMatch", provider.into()),
        ]);
        let query = dict([
            ("BSD Name", "disk1s1".into()),
            ("IOProviderClass", "IOMedia".into()),
            ("IOParentMatch", container.into()),
            ("IOPathMatch", DATA_PATH.into()),
        ]);
        assert_eq!(matches(&query), [DATA_VOLUME]);
        assert!(!accepts(APFS_VOLUME, &query));
        let props = snapshot(DATA_VOLUME, DisplayMode::default());
        assert_eq!(props["RoleValue"].as_unsigned_integer(), Some(0x40));
        assert_eq!(props["BSD Minor"].as_unsigned_integer(), Some(2));
        assert_eq!(props["Removable"].as_boolean(), Some(false));
        assert_eq!(props["Encrypted"].as_boolean(), Some(false));
        assert!(!snapshot(DATA_DEVICE, DisplayMode::default()).contains_key("DiskImageURL"));
        let data = properties(DATA_VOLUME, None, true).unwrap();
        let props = codec::dictionary(&data).unwrap();
        let query = dict([("UUID", props["UUID"].clone())]);
        assert_eq!(matches(&query), [DATA_VOLUME]);
        assert!(matching_services(&query, DisplayMode::default(), Path::new("Other")).is_empty());
    }

    #[test]
    fn ethernet_has_a_builtin_interface_and_a_controller() {
        let parent = dict([("IOProviderClass", "IONetworkController".into())]);
        let query = dict([
            ("IOProviderClass", "IONetworkInterface".into()),
            ("IOParentMatch", parent.into()),
            ("IOPathMatch", EN0_PATH.into()),
            ("BSD Name", "en0".into()),
            ("IOBuiltin", true.into()),
        ]);
        assert_eq!(matches(&query), [EN0]);
        assert_eq!(snapshot(ETHERNET, DisplayMode::default())["IOMACAddress"].as_data(), Some(crate::runtime::net::MAC.as_slice()));
    }

    #[test]
    fn apfs_property_matching_uses_the_same_values_as_registry_reads() {
        let uuid = || {
            Some(Container {
                uuid: "test-container".to_owned(),
                volume: None,
            })
        };
        let formatted = dict([("Content", "Apple_APFS".into()), ("Leaf", false.into())]);
        let query = dict([("IOPropertyMatch", formatted.into())]);
        assert!(!accepts(DISK_MEDIA, &query));
        let data = Path::new("Data");
        let mode = DisplayMode::default();
        assert!(accepts_with_container(
            DISK_MEDIA, &query, &uuid, mode, data
        ));
        let parent = dict([("UUID", "test-container".into())]);
        let query = dict([("IOParentMatch", parent.into())]);
        assert!(accepts_with_container(
            APFS_CONTAINER,
            &query,
            &uuid,
            mode,
            data
        ));
        assert!(!accepts(APFS_CONTAINER, &query));
        let container = uuid().unwrap();
        let media = current_properties(APFS_MEDIA, Some(&container), mode, data);
        assert_eq!(media["UUID"].as_string(), Some("test-container"));
        assert_eq!(media["Whole"].as_boolean(), Some(true));
        assert_eq!(media["Leaf"].as_boolean(), Some(false));
        assert_eq!(
            media["Content"].as_string(),
            Some("EF57347C-0000-11AA-AA11-00306543ECAC")
        );
        assert_eq!(
            disk_relatives(APFS_CONTAINER, 6, false, false),
            [APFS_VOLUME]
        );
        assert!(conforms(APFS_VOLUME, "IOMedia"));
    }

    #[test]
    fn disk_images_walks_from_media_to_its_provider() {
        assert!(disk_relatives(DISK_IMAGES, 0, false, true).is_empty());
        assert_eq!(disk_relatives(DISK_IMAGES, 1, false, true), [DISK_DEVICE]);
        assert_eq!(disk_relatives(DISK_DEVICE, 2, false, false), [DISK_MEDIA]);
        assert_eq!(
            disk_relatives(DISK_MEDIA, 2, true, true),
            [DISK_DEVICE, DISK_IMAGES, 0]
        );
        assert!(conforms(DISK_DEVICE, "IOBlockStorageDevice"));
        assert!(accepts(DISK_MEDIA, &dict([("BSD Name", "disk3".into())])));
        assert!(
            snapshot(DISK_MEDIA, DisplayMode::default())["IOMediaIcon"]
                .as_dictionary()
                .is_some()
        );
    }

    #[test]
    fn framebuffer_properties_and_matches_use_the_same_mode() {
        for (text, w, h, scale) in [
            ("1373x911@1", 1373u32, 911u32, 1u32),
            ("1440x900@2", 2880, 1800, 2),
            ("3840x2160@1", 3840, 2160, 1),
        ] {
            let mode = DisplayMode::parse(text).unwrap();
            let query = dict([(
                "IOPropertyMatch",
                dict([("width", w.into()), ("height", h.into())]).into(),
            )]);
            let dir = Path::new("Data");
            assert_eq!(matching_services(&query, mode, dir), [4]);
            assert!(matches(&query).is_empty());
            for binary in [false, true] {
                let data = entry_properties(4, None, binary, None, mode, dir).unwrap();
                let props = codec::dictionary(&data).unwrap();
                assert_eq!(props["bytes-per-row"], Value::from(w * 4));
                assert_eq!(
                    props["ParavirtDisplayPrefs"].as_dictionary().unwrap()["scaleFactor"],
                    Value::from(scale)
                );
                let timings = props["TimingElements"].as_array().unwrap();
                assert_eq!(timings.len(), 1);
                let timing = timings[0].as_dictionary().unwrap();
                assert_eq!(timing["IsPreferred"], Value::from(true));
                for (axis, pixels) in [("HorizontalAttributes", w), ("VerticalAttributes", h)] {
                    let fields = timing[axis].as_dictionary().unwrap();
                    assert_eq!(fields["Active"], Value::from(pixels));
                    assert!(fields["Total"].as_unsigned_integer().unwrap() > u64::from(pixels));
                }
                let chosen = entry_properties(10, None, binary, None, mode, dir).unwrap();
                assert_eq!(
                    codec::dictionary(&chosen).unwrap()["display-scale"],
                    Value::Data(scale.to_le_bytes().to_vec())
                );
            }
        }
        for invalid in [
            "",
            "1920x1080",
            "1920x1080@0",
            "1920x1080@3",
            "1920x1081@2",
            "1023x768@1",
            "3841x2160@1",
            "4294967295x720@2",
            "+1280x720@1",
        ] {
            assert_eq!(DisplayMode::parse(invalid), None);
        }
    }

    #[test]
    fn clcd_match_exposes_one_preferred_bgra_mode() {
        for class in [
            "AppleCLCD",
            "AppleCLCD2",
            "IOMobileFramebufferAP",
            "IOMobileFramebuffer",
        ] {
            assert_eq!(matches(&dict([("IOProviderClass", class.into())])), [4]);
        }
        for binary in [false, true] {
            let props = codec::dictionary(&properties(4, None, binary).unwrap()).unwrap();
            assert_eq!(props["IOMFBUUID"], props["DisplayContainerID"]);
            assert_eq!(props["IOMFBDisplayExternal"].as_boolean(), Some(false));
            assert_eq!(props["CursorPlane"].as_unsigned_integer(), Some(1));
            assert_eq!(
                props["IOClassNameOverride"].as_string(),
                Some("AppleParavirtDisplay")
            );
            let prefs = props["ParavirtDisplayPrefs"].as_dictionary().unwrap();
            assert_eq!(prefs["scaleFactor"].as_unsigned_integer(), Some(1));
            let refresh = props["IOMFBDisplayRefresh"].as_dictionary().unwrap();
            assert_eq!(
                refresh["displayMinRefreshIntervalMachTime"].as_unsigned_integer(),
                Some(400_000)
            );
            assert_eq!(
                refresh["displayMaxRefreshInterval"].as_unsigned_integer(),
                Some((1u64 << 32) / 60)
            );
            let modes = props["TimingElements"].as_array().unwrap();
            assert_eq!(modes.len(), 1);
            let mode = modes[0].as_dictionary().unwrap();
            assert_eq!(mode["IsPreferred"].as_boolean(), Some(true));
            let colors = props["ColorElements"].as_array().unwrap();
            let first = colors[0].as_dictionary().unwrap();
            assert_eq!(mode["ColorModes"].as_array().unwrap()[0], first["ID"]);
            assert_eq!(first["Depth"].as_unsigned_integer(), Some(8));
            for (axis, dimension) in [
                ("HorizontalAttributes", "width"),
                ("VerticalAttributes", "height"),
            ] {
                let fields = mode[axis].as_dictionary().unwrap();
                assert_eq!(fields["Active"], props[dimension]);
                assert_eq!(fields["SyncRate"].as_unsigned_integer(), Some(60 << 16));
            }
        }
    }

    #[test]
    fn service_classes_ids_and_filters() {
        assert!(!conforms(0, "IOService"));
        assert!(conforms(0, "IORegistryEntry"));
        let hid = dict([
            ("IOProviderClass", "IOService".into()),
            (
                "IOPropertyMatch",
                dict([("HIDServiceSupport", true.into())]).into(),
            ),
        ]);
        assert_eq!(matches(&hid), [1, 2]);
        let service_plugin = dict([("HIDServiceSupport", true.into())]);
        assert!(accepts(1, &service_plugin));
        assert!(accepts(2, &service_plugin));
        assert!(!accepts(5, &service_plugin));
        assert!(!accepts(1, &dict([("GameControllerSupport", true.into())])));
        let mut q = dict([("IOProviderClass", "IOHIDEventService".into())]);
        assert_eq!(matches(&q), [1, 2]);
        q.insert(
            "IOPropertyMatch".into(),
            dict([("PrimaryUsage", 6.into())]).into(),
        );
        assert_eq!(matches(&q), [2]);
        q.insert("IORegistryEntryID".into(), 0x1_0000_0001u64.into());
        assert!(matches(&q).is_empty());
        let q = dict([
            (
                "IONameMatch",
                Value::Array(vec!["missing".into(), "display0".into()]),
            ),
            ("IOClass", "IOMobileFramebuffer".into()),
            ("IOPropertyExistsMatch", "TimingElements".into()),
        ]);
        assert_eq!(matches(&q), [4]);
        assert!(matches(&dict([("IOPropertyMatch", 0.into())])).is_empty());
        let gpu = matches(&dict([("IOProviderClass", "IOAccelerator".into())]));
        assert_eq!(gpu, if available(7) { vec![7] } else { vec![] });
    }

    #[test]
    fn hid_click_interval_is_a_nanosecond_data_property() {
        for binary in [true, false] {
            let params = properties(5, Some("HIDParameters"), binary).unwrap();
            let fields = codec::dictionary(&params).unwrap();
            let data = fields["HIDClickTime"].as_data().unwrap();
            let ns = u64::from_le_bytes(data.try_into().unwrap());
            assert_eq!(u128::from(ns), wsm_display::double_click_time().as_nanos());
            assert_eq!(
                fields["HIDClickSpace"].as_array().unwrap().as_slice(),
                wsm_display::double_click_space().map(Value::from)
            );
        }
    }

    #[test]
    fn xml_and_osserialize_roundtrip() {
        for i in (0..NODES.len()).filter(|&i| available(i)) {
            for binary in [false, true] {
                let data = properties(i, None, binary).unwrap();
                assert_eq!(
                    codec::dictionary(&data).unwrap(),
                    current_properties(i, None, DisplayMode::default(), Path::new("Data"))
                );
            }
        }
        let data = properties(2, Some("IORegistryEntryID"), true).unwrap();
        assert_eq!(
            data,
            [0xd3u32, 0x8400_0040, 2, 1]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(properties(1, Some("absent"), false), Err(NOT_FOUND));
        assert_eq!(properties(usize::MAX, None, true), Err(NOT_FOUND));
    }
}
