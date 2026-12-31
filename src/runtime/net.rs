//! Darwin networking following WSApple/WSUAP iNT/src/network. One virtual
//! uplink and a nonblocking Winsock socket per open description.
use super::*;
mod socket;
mod dns;
mod necp;
pub(super) use necp::Necp;
pub(super) use socket::Socket;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub(super) const MAC: [u8; 6] = [0x02, 0x57, 0x53, 0x4d, 0, 1];
pub(super) const EN_INDEX: u32 = 4;
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const SERVICE: &str = "FF4EA1B7-B7BA-4C70-8E65-020057534D01";
const SET: &str = "071D3D9C-8A64-4F2B-8F22-020057534D01";

// Bootstrap only an unconfigured desktop. configd owns subsequent edits.
pub(super) fn prepare_network(data: &std::path::Path) -> io::Result<()> {
    use plist::Value;
    use serde_json::json;
    let dir = data.join("Library/Preferences/SystemConfiguration");
    std::fs::create_dir_all(&dir)?;
    let inventory=dir.join("NetworkInterfaces.plist");
    if !inventory.try_exists()? {
        let mut en=plist::to_value(&json!({
            "Active":true,"BSD Name":"en0","IOBuiltin":true,
            "IOInterfaceNamePrefix":"en","IOInterfaceType":6,"IOInterfaceUnit":0,
            "IOPathMatch":"IOService:/IOEthernetController/IOEthernetInterface",
            "SCNetworkInterfaceInfo":{"UserDefinedName":"Ethernet"},
            "SCNetworkInterfaceType":"Ethernet"
        })).map_err(io::Error::other)?.into_dictionary().unwrap();
        en.insert("IOMACAddress".into(),Value::Data(MAC.to_vec()));
        let mut dict=plist::Dictionary::new();
        dict.insert("Interfaces".into(),Value::Array(vec![Value::Dictionary(en)]));
        dict.insert("Model".into(),"MacBookAir10,1".into());
        let mut temp=tempfile::NamedTempFile::new_in(&dir)?;
        Value::Dictionary(dict).to_writer_xml(&mut temp).map_err(io::Error::other)?;
        temp.persist_noclobber(inventory)?;
    }
    let path = dir.join("preferences.plist");
    let mut root = if path.try_exists()? {
        let Ok(Value::Dictionary(dict)) = Value::from_file(&path) else {return Ok(())};
        if dict.contains_key("NetworkServices") || dict.contains_key("Sets") || dict.contains_key("CurrentSet") {
            return Ok(());
        }
        dict
    } else { plist::Dictionary::new() };
    let mut config = json!({
        "CurrentSet": format!("/Sets/{SET}"),
        "NetworkServices": { (SERVICE): {
            "UserDefinedName":"Ethernet",
            "Interface":{"DeviceName":"en0", "Hardware":"Ethernet", "Type":"Ethernet", "UserDefinedName":"Ethernet"},
            "Ethernet":{},
            "IPv4":{"ConfigMethod":"Manual","Addresses":[GUEST],"SubnetMasks":[MASK],"Router":ROUTER},
            "IPv6":{"ConfigMethod":"LinkLocal"},
            "Proxies":{"FTPPassive":1}
        }},
        "Sets":{ (SET): {"UserDefinedName":"Automatic","Network":{
            "Global":{"IPv4":{"ServiceOrder":[SERVICE]}},
            "Service":{ (SERVICE):{"__LINK__":format!("/NetworkServices/{SERVICE}")} }
        }}},
        "__VERSION__":20191120
    });
    if let Some(server) = dns_server() {
        config["NetworkServices"][SERVICE]["DNS"]=json!({"ServerAddresses":[server]});
    }
    let config = plist::to_value(&config).map_err(io::Error::other)?;
    root.extend(config.into_dictionary().unwrap());
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    Value::Dictionary(root).to_writer_xml(&mut temp).map_err(io::Error::other)?;
    temp.persist(path)?;
    Ok(())
}

fn dns_server() -> Option<Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{FIXED_INFO_W2KSP1, GetNetworkParams};
    let mut len = 0;
    // SAFETY: IP Helper first reports a byte count. The backing array is
    // aligned for FIXED_INFO and remains live while reading its inline head.
    unsafe {
        GetNetworkParams(std::ptr::null_mut(), &mut len);
        if len < size_of::<FIXED_INFO_W2KSP1>() as u32 || len > 1024 * 1024 {return None;}
        let mut storage = vec![0u64; (len as usize).div_ceil(8)];
        let info = storage.as_mut_ptr().cast::<FIXED_INFO_W2KSP1>();
        if GetNetworkParams(info, &mut len) != 0 {return None;}
        let bytes = (*info).DnsServerList.IpAddress.String.map(|b| b as u8);
        std::str::from_utf8(&bytes).ok()?.trim_end_matches('\0').parse().ok()
    }
}

fn sockaddr(addr: SocketAddr) -> Vec<u8> {
    let mut out = match addr {
        SocketAddr::V4(a) => {
            let mut b = vec![0;16];
            b[..2].copy_from_slice(&[16,2]);
            b[4..8].copy_from_slice(&a.ip().octets());
            b
        }
        SocketAddr::V6(a) => {
            let mut b = vec![0;28];
            b[..2].copy_from_slice(&[28,30]);
            b[8..24].copy_from_slice(&a.ip().octets());
            b[24..].copy_from_slice(&a.scope_id().to_le_bytes());
            b
        }
    };
    out[2..4].copy_from_slice(&addr.port().to_be_bytes());
    out
}

// Darwin LP64 routing messages use 4-byte aligned sockaddrs.
pub(super) fn interfaces(family: i32, wide: bool, index: i32) -> Vec<u8> {
    let mut out = vec![];
    for (id, name, kind, flags, mtu) in [(1u32,b"lo0",24,0x8049u32,16384u32),(EN_INDEX,b"en0",6,0x8863,1500)] {
        if index != 0 && index != id as i32 {continue;}
        let header = |size: usize, msg: u8, addrs:u8, flags:u32| {
            let mut b=vec![0;size];
            b[0..2].copy_from_slice(&(size as u16).to_le_bytes());
            b[2..5].copy_from_slice(&[5,msg,addrs]);
            b[8..12].copy_from_slice(&flags.to_le_bytes());
            b[12..14].copy_from_slice(&(id as u16).to_le_bytes());
            b
        };
        let (size, msg, start) = if wide {(160,0x12,32)} else {(112,0x0e,16)};
        let mut info=header(size+24,msg,0x10,flags);
        info[start]=kind;
        info[start+8..start+12].copy_from_slice(&mtu.to_le_bytes());
        let link=&mut info[size..];
        link[..6].copy_from_slice(&[24,18,id as u8,0,kind,3]);
        link[8..11].copy_from_slice(name);
        if id==EN_INDEX {
            link[6]=6;
            link[11..17].copy_from_slice(&MAC);
            info[start+2..start+4].copy_from_slice(&[6,14]);
        }
        out.extend(info);
        let mut address=|ip:IpAddr,mask:IpAddr,bcast:IpAddr| {
            let addr = sockaddr((ip,0).into());
            if family != 0 && family != addr[1] as i32 {return;}
            let mut row=header(20+addr.len()*3,0x0c,0xa4,0);
            let mut fields=row[20..].chunks_exact_mut(addr.len());
            fields.next().unwrap().copy_from_slice(&sockaddr((mask,0).into()));
            fields.next().unwrap().copy_from_slice(&addr);
            fields.next().unwrap().copy_from_slice(&sockaddr((bcast,0).into()));
            out.extend(row);
        };
        if id==EN_INDEX {
            address(GUEST.into(),MASK.into(),Ipv4Addr::new(10,0,2,255).into());
        } else {
            address(Ipv4Addr::LOCALHOST.into(),Ipv4Addr::new(255,0,0,0).into(),Ipv4Addr::LOCALHOST.into());
            address(Ipv6Addr::LOCALHOST.into(),Ipv6Addr::from(u128::MAX).into(),Ipv6Addr::LOCALHOST.into());
        }
    }
    out
}

// Publish the virtual link to the firmware dynamic store, including clients
// already subscribed to link and primary-service notifications.
pub(crate) fn publish(mut cmd: std::process::Command) -> io::Result<()> {
    let mut script=format!("open
d.init
d.add DeviceName en0
d.add Hardware Ethernet
d.add Type Ethernet
d.add UserDefinedName Ethernet
set Setup:/Network/Service/{SERVICE}/Interface
d.init
d.add ServiceOrder * {SERVICE}
set Setup:/Network/Global/IPv4
d.init
d.add ConfigMethod Manual
d.add Addresses * {GUEST}
d.add SubnetMasks * {MASK}
d.add Router {ROUTER}
set Setup:/Network/Service/{SERVICE}/IPv4
d.init
d.add Interfaces * lo0 en0
set State:/Network/Interface
d.init
d.add Active ? TRUE
set State:/Network/Interface/en0/Link
set State:/Network/Service/{SERVICE}/Link
d.init
d.add Addresses * {GUEST}
d.add SubnetMasks * {MASK}
d.add BroadcastAddresses * 10.0.2.255
set State:/Network/Interface/en0/IPv4
d.add InterfaceName en0
d.add Router {ROUTER}
set State:/Network/Service/{SERVICE}/IPv4
d.init
d.add PrimaryInterface en0
d.add PrimaryService {SERVICE}
d.add Router {ROUTER}
set State:/Network/Global/IPv4
");
    if let Some(dns)=dns_server(){script.push_str(&format!("d.init\nd.add ServerAddresses * {dns}\nset State:/Network/Service/{SERVICE}/DNS\nset State:/Network/Global/DNS\n"));}
    // SCNetworkInterfaceCopyAll waits for InterfaceNamer to quiesce.
    script.push_str("d.init\nd.add *QUIET* ? TRUE\nset Plugin:InterfaceNamer\nshow Plugin:InterfaceNamer\nshow State:/Network/Global/IPv4\nquit\n");
    let mut child=cmd.spawn()?;
    child.stdin.take().unwrap().write_all(script.as_bytes())?;
    let result=child.wait_with_output()?;
    eprintln!("[wsm] scutil {} {}",result.status,String::from_utf8_lossy(&result.stdout));
    Ok(())
}
