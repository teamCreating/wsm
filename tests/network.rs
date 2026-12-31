//! Exercise the Darwin ABI with local peers. No firmware or WAN is needed.
#![cfg(all(windows, target_arch = "x86_64"))]
mod support;
use std::{io::{Read,Write},net::{TcpListener,UdpSocket}, time::Duration};
use support::{Fixture,trap};

#[test]
fn necp_loopback_results_are_scoped_and_consumed_once() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let id = p.ctx.sp - 1024;
    let buf = id + 64;
    let fd = trap(&mut p, 501, &[0]) as u64;
    let other = trap(&mut p, 501, &[0]) as u64;
    let dup = trap(&mut p, 41, &[fd]) as u64;
    assert!(p.vm.guest_write_bytes(buf, &[201, 16, 0, 0, 0]));
    assert!(p.vm.guest_write_bytes(buf + 5, &localhost(80)));
    let add = [fd, 1, id, 16, buf, 21];
    assert_eq!(trap(&mut p, 502, &[fd, 1, id, 16, buf, 20]), 22);
    assert_eq!(trap(&mut p, 502, &add), 0);
    assert_eq!(trap(&mut p, 502, &[other, 4, id, 16, buf, 256]), 2);
    let poll = id + 512;
    assert!(p.vm.write_u64(poll, fd | (1 << 32)));
    assert_eq!(trap(&mut p, 230, &[poll, 1, 0]), 1);
    assert_eq!(trap(&mut p, 502, &[fd, 4, id, 16, buf, 1]), 22);
    assert_eq!(trap(&mut p, 502, &[dup, 16, id, 16, buf, 256]), 70);
    assert_eq!(p.vm.read_u32(buf + 5), Some(0x2f));
    assert_eq!(p.vm.read_u32(buf + 44), Some(1));
    assert_eq!(trap(&mut p, 230, &[poll, 1, 0]), 0);
    assert_eq!(trap(&mut p, 502, &[fd, 16, id, 16, buf, 256]), 0);
    assert!(p.vm.guest_write_bytes(buf, &[0; 36]));
    assert_eq!(trap(&mut p, 502, &[fd, 17, id, 16, buf, 36]), 0);
    assert_eq!(trap(&mut p, 502, &[dup, 18, buf + 16, 16, 0, 0]), 0);
    assert_eq!(trap(&mut p, 502, &[dup, 18, buf + 16, 16, 0, 0]), 2);
    assert_eq!(trap(&mut p, 502, &[fd, 2, id, 16, 0, 0]), 0);
    assert_eq!(trap(&mut p, 502, &[dup, 4, id, 16, buf, 256]), 2);
}

#[test]
fn socket_filter_signals_connection_and_accepts_deferred_delete() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let fd = trap(&mut p, 97, &[2, 1, 6]) as u64;
    let queue = trap(&mut p, 362, &[]) as u64;
    let change = p.ctx.sp - 512;
    let out = change + 64;
    let timeout = change + 128;
    let addr = change + 192;
    assert!(p.vm.guest_write_bytes(change, &[0; 256]));
    assert!(p.vm.write_u64(change, fd));
    assert!(p.vm.write_u32(change + 8, 0x03a5_fff3));
    assert!(p.vm.write_u32(change + 12, 0x180f));
    assert!(p.vm.write_u64(change + 24, 42));
    assert!(p.vm.guest_write_bytes(addr, &localhost(listener.local_addr().unwrap().port())));
    let apply = [queue, change, 1, out, 1, timeout];
    assert_eq!(trap(&mut p, 363, &apply), 0);
    assert_eq!(trap(&mut p, 92, &[fd, 4, 4]), 0);
    assert!(matches!(trap(&mut p, 98, &[fd, addr, 16]), 0 | 36));
    let (_peer, _) = listener.accept().unwrap();
    assert_eq!(trap(&mut p, 363, &[queue, 0, 0, out, 1, timeout]), 1);
    assert_eq!(p.vm.read_u32(out + 12), Some(0x800));
    assert_eq!(trap(&mut p, 6, &[fd]), 0);
    assert!(p.vm.write_u32(change + 8, 0x01a6_fff3));
    assert_eq!(trap(&mut p, 363, &apply), 0);
}

fn localhost(port:u16)->[u8;16]{
    let [hi,lo]=port.to_be_bytes();
    [16,2,hi,lo,127,0,0,1,0,0,0,0,0,0,0,0]
}

#[test]
fn tcp_connect_poll_and_dup_share_an_open_description(){
    let fixture=Fixture::new();
    let mut p=fixture.spawn("/").unwrap();
    let ptr=p.ctx.sp-512;
    let listener=TcpListener::bind(("127.0.0.1",0)).unwrap();
    assert!(p.vm.guest_write_bytes(ptr,&localhost(listener.local_addr().unwrap().port())));
    let fd=trap(&mut p,97,&[2,1,6]) as u64;
    let dup=trap(&mut p,41,&[fd]) as u64;
    assert_eq!(trap(&mut p,92,&[dup,4,4]),0);
    assert_eq!(trap(&mut p,92,&[fd,3]),6);
    assert!(matches!(trap(&mut p,98,&[fd,ptr,16]),0|36));
    assert!(p.vm.write_u64(ptr+24,fd | (4<<32)));
    assert_eq!(trap(&mut p,230,&[ptr+24,1,3000]),1);
    assert_eq!(p.vm.read_u32(ptr+28),Some(4|(4<<16)));
    assert!(p.vm.write_u32(ptr+32,4));
    assert_eq!(trap(&mut p,118,&[dup,0xffff,0x1007,ptr+36,ptr+32]),0);
    assert_eq!(p.vm.read_u32(ptr+36),Some(0));
    assert_eq!(trap(&mut p,6,&[fd]),0);
    let (mut peer,_)=listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    assert!(p.vm.guest_write_bytes(ptr,b"ping"));
    assert_eq!(trap(&mut p,4,&[dup,ptr,4]),4);
    let mut b=[0;4];peer.read_exact(&mut b).unwrap();assert_eq!(&b,b"ping");
    peer.write_all(b"pong").unwrap();
    assert!(p.vm.write_u64(ptr+24,dup | (1<<32)));
    assert_eq!(trap(&mut p,417,&[ptr+24,1,3000]),1);
    assert_eq!(trap(&mut p,3,&[dup,ptr,4]),4);
    assert!(p.vm.read_bytes(ptr,&mut b));assert_eq!(&b,b"pong");
    assert_eq!(trap(&mut p,134,&[dup,1]),0);
    assert_eq!(peer.read(&mut b).unwrap(),0);
}

#[test]
fn udp_round_trip_returns_a_darwin_source_address(){
    let fixture=Fixture::new();
    let mut p=fixture.spawn("/").unwrap();
    let ptr=p.ctx.sp-512;
    let peer=UdpSocket::bind(("127.0.0.1",0)).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let addr=localhost(peer.local_addr().unwrap().port());
    assert!(p.vm.guest_write_bytes(ptr,&addr));
    let fd=trap(&mut p,97,&[2,2,0]) as u64;
    assert!(p.vm.guest_write_bytes(ptr+32,b"hello"));
    assert_eq!(trap(&mut p,133,&[fd,ptr+32,5,0,ptr,16]),5);
    let mut bytes=[0;16];
    let (n,source)=peer.recv_from(&mut bytes).unwrap();
    assert_eq!(&bytes[..n],b"hello");
    peer.send_to(b"world",source).unwrap();
    assert!(p.vm.write_u32(ptr+60,16));
    assert_eq!(trap(&mut p,403,&[fd,ptr+32,10,0,ptr+64,ptr+60]),5);
    assert!(p.vm.read_bytes(ptr+32,&mut bytes));assert_eq!(&bytes[..5],b"world");
    assert_eq!(p.vm.read_u32(ptr+60),Some(16));
    assert!(p.vm.read_bytes(ptr+64,&mut bytes));assert_eq!(bytes,addr);
    assert_eq!(trap(&mut p,29,&[fd,ptr+32,10,0x80,0,0]),35);
}
