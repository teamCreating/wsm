use super::*;
use socket2::{Domain, Socket as Host, Type};
use std::{cell::Cell, os::windows::io::AsRawSocket, rc::Rc, time::{Duration,Instant}};
use windows_sys::Win32::Networking::WinSock as ws;

const AGAIN:i32=35;
const IN_PROGRESS:i32=36;
const NOT_SOCKET:i32=38;
const NO_PROTO_OPT:i32=42;
const MAX_IO:usize=1024*1024;

fn errno(error:io::Error)->i32 {
    match error.raw_os_error().unwrap_or(0) {
        e @ (10004 | 10009 | 10013 | 10014 | 10022 | 10024 | 10035..=10066) => e-10000,
        _ => 5,
    }
}

#[derive(Debug,Clone)]
pub(in crate::runtime) struct Socket(Rc<State>);
#[derive(Debug)]
struct State {
    transport: Transport,
    family:u32,
    udp:bool,
    flags:Cell<u32>,
    connecting:Cell<bool>,
    error:Cell<i32>,
    nosigpipe:Cell<bool>,
    client_id:Cell<Option<[u8;16]>>,
    timeouts:[Cell<Option<Duration>>;2],
}

#[derive(Debug)]
enum Transport {
    Internet(Host),
    Local(dns::Local),
}
impl State {
    fn host(&self)->Result<&Host,i32>{match &self.transport {Transport::Internet(host)=>Ok(host),_=>Err(ENOTSUP)}}
}
impl Socket {
    fn open(family:u32, kind:u32, proto:u32)->Result<Self,i32> {
        if (family,kind,proto)==(1,1,0) {return Ok(Self::local(Default::default()));}
        let domain=match family {2=>Domain::IPV4,30=>Domain::IPV6,_=>return Err(47)};
        let ty=match (kind,proto) {(1,0|6)=>Type::STREAM,(2,0|17)=>Type::DGRAM,_=>return Err(43)};
        let host=Host::new(domain,ty,None).map_err(errno)?;
        host.set_nonblocking(true).map_err(errno)?;
        Ok(Self::new(Transport::Internet(host),family,kind==2))
    }
    fn local(local:dns::Local)->Self {Self::new(Transport::Local(local),1,false)}
    fn new(transport:Transport,family:u32,udp:bool)->Self {
        Self(Rc::new(State {transport,family,udp,flags:Cell::new(2),connecting:Cell::default(),error:Cell::default(),nosigpipe:Cell::default(),client_id:Cell::default(),timeouts:Default::default()}))
    }
    pub(in crate::runtime) fn flags(&self)->u32 {self.0.flags.get()}
    pub(in crate::runtime) fn set_flags(&self,v:u32){self.0.flags.set(v);}
    pub(in crate::runtime) fn ready(&self)->i16 {
        let s=&self.0;
        let host=match &s.transport{Transport::Internet(h)=>h,Transport::Local(local)=>return local.ready()};
        let mut item=ws::WSAPOLLFD {fd:host.as_raw_socket() as usize,events:ws::POLLRDNORM|ws::POLLWRNORM,revents:0};
        // SAFETY: The socket is borrowed through the synchronous, zero-time poll.
        if unsafe {ws::WSAPoll(&mut item,1,0)}<0 {return 8;}
        let bits=item.revents;
        let mut ready=0;
        if bits & ws::POLLRDNORM !=0 {ready|=1;}
        if bits & ws::POLLPRI !=0 {ready|=2;}
        if bits & ws::POLLWRNORM !=0 {ready|=4;}
        if bits & ws::POLLHUP !=0 {ready|=16;}
        if bits & ws::POLLERR !=0 {ready|=8;}
        if s.connecting.get() && ready & (4|8|16)!=0 {
            s.connecting.set(false);
            // Read SO_ERROR once. poll and kevent must not consume it.
            let err=match host.take_error(){Ok(None) if ready & 8!=0=>61, Ok(None)=>0, Ok(Some(e))|Err(e)=>errno(e)};
            s.error.set(err);
        }
        if s.error.get()!=0 {ready|=8|4;}
        ready
    }
    fn available(&self)->u32 {
        let host=match &self.0.transport{Transport::Internet(h)=>h,Transport::Local(local)=>return local.available()};
        let mut count=0;
        // SAFETY: FIONREAD writes a single u_long and the socket is live.
        unsafe { ws::ioctlsocket(host.as_raw_socket() as usize,ws::FIONREAD,&mut count); }
        count
    }
    // EVFILT_SOCK is how Network.framework observes connectx completion.
    // Query readiness first so SO_ERROR remains available to getsockopt.
    pub(in crate::runtime) fn connection_events(&self) -> (u32, i32) {
        let ready = self.ready();
        if self.0.connecting.get() {return (0, 0);}
        let err = self.0.error.get();
        if err != 0 {return (0x1000, err);}
        if self.0.host().is_ok_and(|s| s.peer_addr().is_ok()) {
            if !self.0.udp && ready & 1 != 0 && self.available() == 0 {
                return (0x1002, 0);
            }
            return (0x800, 0);
        }
        (0, 0)
    }
    pub(in crate::runtime) fn event(&self,write:bool)->(i64,bool) {
        let r=self.ready();
        if write {return (i64::from(r&4!=0),r&8!=0);}
        if r&1==0 {return (0,r&24!=0);}
        let n=self.available();
        if self.0.udp {(i64::from(n.max(1)),false)} else {(i64::from(n),n==0)}
    }
    fn connect(&self,dst:SocketAddr,retry:bool)->Result<u64,i32>{
        let s=&self.0;
        if retry || s.connecting.get() {
            self.ready();
            if s.connecting.get(){return Err(if retry {AGAIN}else{37});}
            let error=s.error.replace(0);
            return if error!=0 {Err(error)}else if retry {Ok(0)}else{Err(56)};
        }
        match s.host()?.connect(&dst.into()).map_err(errno) {
            Err(AGAIN|IN_PROGRESS)=>{
                s.connecting.set(true);
                Err(if self.flags()&4 != 0 {IN_PROGRESS}else{AGAIN})
            }
            r=>r.map(|_|0)
        }
    }
    fn option(&self,vm:&mut VmSpace,set:bool,level:u32,key:u32,p:u64,len:u64)->Result<u64,i32>{
        let s=&self.0;
        if (level,key)==(0xffff,0x1111) {
            if set {
                if len!=16 {return Err(EINVAL);}
                let mut id=[0;16];
                if !vm.guest_read_bytes(p,&mut id){return Err(EFAULT);}
                s.client_id.set(Some(id));
            }else{
                copy_out(vm,p,len,&s.client_id.get().unwrap_or_default())?;
            }
            return Ok(0);
        }
        if level==0xffff && matches!(key,0x1005|0x1006){
            let timeout=&s.timeouts[(key==0x1005) as usize];
            if set {
                if len<16{return Err(EINVAL)}
                let sec=vm.read_u64(p).ok_or(EFAULT)?;
                let us=vm.read_u32(p.checked_add(8).ok_or(EFAULT)?).ok_or(EFAULT)?;
                if sec>i32::MAX as u64 || us>=1_000_000 {return Err(EINVAL)}
                let t=Duration::new(sec,us*1000);
                timeout.set((!t.is_zero()).then_some(t));
            }else{
                let t=timeout.get().unwrap_or_default();
                let mut raw=[0;16];
                raw[..8].copy_from_slice(&t.as_secs().to_le_bytes());
                raw[8..12].copy_from_slice(&t.subsec_micros().to_le_bytes());
                copy_out(vm,p,len,&raw)?;
            }
            return Ok(0);
        }
        let val=if set {
            if len<4{return Err(EINVAL);}
            vm.read_u32(p).ok_or(EFAULT)?
        }else{0};
        let value=match (level,key){
            (0xffff,0x1007) if !set=>{self.ready();s.error.get() as u32},
            (0xffff,0x1008) if !set=>1+s.udp as u32,
            (0xffff,0x1022)=>{if set {s.nosigpipe.set(val!=0);} s.nosigpipe.get() as u32},
            (0xffff,0x1001|0x1002)=>{
                let host=s.host()?;
                if set && (val==0 || val>16*1024*1024){return Err(EINVAL);}
                if key==0x1001{
                    if set {host.set_send_buffer_size(val as usize).map_err(errno)?;}
                    host.send_buffer_size().map_err(errno)? as u32
                }else{
                    if set {host.set_recv_buffer_size(val as usize).map_err(errno)?;}
                    host.recv_buffer_size().map_err(errno)? as u32
                }
            }
            (0xffff,8)=>{let host=s.host()?;if set {host.set_keepalive(val!=0).map_err(errno)?;}host.keepalive().map_err(errno)? as u32},
            (6,1)=>{let host=s.host()?;if set {host.set_tcp_nodelay(val!=0).map_err(errno)?;}host.tcp_nodelay().map_err(errno)? as u32},
            (41,27)=>{let host=s.host()?;if set {host.set_only_v6(val!=0).map_err(errno)?;}host.only_v6().map_err(errno)? as u32},
            _=>return Err(NO_PROTO_OPT),
        };
        if !set {
            copy_out(vm,p,len,&value.to_le_bytes())?;
            if (level,key)==(0xffff,0x1007){s.error.set(0);}
        }
        Ok(0)
    }
}

fn copy_out(vm:&mut VmSpace,p:u64,len:u64,data:&[u8])->Result<(),i32>{
    let n=data.len().min(vm.read_u32(len).ok_or(EFAULT)? as usize);
    if (n!=0 && !vm.guest_write_bytes(p,&data[..n])) || !vm.write_u32(len,data.len() as u32){return Err(EFAULT);}
    Ok(())
}

fn destination(vm:&mut VmSpace,family:u32,p:u64,len:u64)->Result<SocketAddr,i32>{
    let mut buf=[0;28];
    let need=if family==2 {16}else{28};
    if len<need as u64 {return Err(EINVAL);}
    if !vm.guest_read_bytes(p,&mut buf[..need]) {return Err(EFAULT);}
    if buf[1] as u32!=family {return Err(47);}
    let port=u16::from_be_bytes([buf[2],buf[3]]);
    if family==2 {
        let ip=Ipv4Addr::new(buf[4],buf[5],buf[6],buf[7]);
        Ok((ip,port).into())
    }else{
        let octets:[u8;16]=buf[8..24].try_into().unwrap();
        if buf[24..]!=[0;4] {return Err(49);}
        Ok((Ipv6Addr::from(octets),port).into())
    }
}

impl DarwinProcess {
    pub(in crate::runtime) fn socket(&self,fd:i32)->Option<Socket>{
        match &self.fds.get(&fd)?.kind {FdKind::Socket(s)=>Some(s.clone()),_=>None}
    }
    pub(in crate::runtime) fn network_syscall(&mut self,num:u32,a:[u64;6]) {
        let (start,previous)=self.take_socket_wait().unwrap_or_else(||(Instant::now(),None));
        let fd=a[0] as i32;
        let socket=self.socket(fd);
        if let Some(old)=&previous && !socket.as_ref().is_some_and(|s|Rc::ptr_eq(&old.0,&s.0)) {
            return self.set_bsd_err(EBADF);
        }
        let result=match num {
            97=>Socket::open(a[0] as u32,a[1] as u32,a[2] as u32).map(|s| self.add_socket(s)),
            135 if a[0]==1 && matches!(a[1],1|2) && a[2]==0 => {
                let (left,right)=dns::Local::pair();
                let x=self.add_socket(Socket::local(left));
                let y=self.add_socket(Socket::local(right));
                if self.vm.write_u64(a[3],x | (y<<32)){Ok(0)}else{
                    self.fds.remove(&(x as i32));self.fds.remove(&(y as i32));Err(EFAULT)
                }
            }
            135=>Err(43),
            230|417=>self.poll_fds(a[0],a[1],a[2] as i32,start),
            _=>match &socket {
                None=>Err(if self.fds.contains_key(&fd){NOT_SOCKET}else{EBADF}),
                Some(s)=>self.socket_call(num,a,s,previous.is_some()),
            }
        };
        if result==Err(AGAIN){
            if matches!(num,230|417){return self.retry_socket(start,None);}
            if let Some(s)=socket {
                let writing=matches!(num,4|28|98|121|133|397|402|409|412|413|447);
                let dontwait=match num {27|28|401|402=>a[2],29|133|403|413=>a[3],_=>0} & 0x80 !=0;
                if !dontwait && s.flags()&4==0 && s.0.timeouts[writing as usize].get().is_none_or(|d|start.elapsed()<d){
                    return self.retry_socket(start,Some(s));
                }
            }
        }
        match result {Ok(n)=>self.set_bsd_ok(n), Err(e)=>self.set_bsd_err(e)}
    }
    fn add_socket(&mut self,s:Socket)->u64 {
        self.alloc_fd(FdEntry{kind:FdKind::Socket(s),flags:2,cloexec:true}) as u64
    }
    fn poll_fds(&mut self,p:u64,n:u64,timeout:i32,start:Instant)->Result<u64,i32>{
        if n>10240{return Err(EINVAL);}
        let mut data=vec![0;8*n as usize];
        if n>0 && !self.vm.guest_read_bytes(p,&mut data){return Err(EFAULT);}
        let mut count=0;
        for row in data.chunks_exact_mut(8){
            let fd=i32::from_le_bytes(row[..4].try_into().unwrap());
            let requested=i16::from_le_bytes(row[4..6].try_into().unwrap());
            let bits=match self.fds.get(&fd).map(|e|&e.kind){
                None if fd<0=>0,None=>32,
                Some(FdKind::Socket(s))=>s.ready(),
                Some(FdKind::KernelEvent(_))=>4,
                Some(FdKind::Necp(fd))=>i16::from(fd.ready()),
                Some(FdKind::Pipe(f)) if self.fds[&fd].flags&3==0=>match pipe::available(f){Some(0)=>0,Some(_)=>1,None=>16},
                Some(_)=>5,
            };
            let result=(bits | ((bits&1)<<6)) & (requested|8|16|32);
            row[6..].copy_from_slice(&result.to_le_bytes());
            count+=u64::from(result!=0);
        }
        if count==0 && (timeout<0 || start.elapsed()<Duration::from_millis(timeout as u64)){return Err(AGAIN);}
        if n>0 && !self.vm.guest_write_bytes(p,&data){return Err(EFAULT);}
        Ok(count)
    }
    fn socket_call(&mut self,num:u32,[_,p,len,flags,to,tolen]:[u64;6],s:&Socket,retry:bool)->Result<u64,i32>{
        let vm=&mut self.vm;
        match num {
            98|409 if s.0.family==1=>{
                let Transport::Local(local)=&s.0.transport else{return Err(ENOTSUP)};
                local.connect(vm,p,len)
            }
            98|409|447=>{
                let (p,len)=if num==447 {
                    // LP64 sa_endpoints_t. Only a destination, no initial data.
                    let mut endpoints=[0;40];
                    if !vm.guest_read_bytes(p,&mut endpoints){return Err(EFAULT);}
                    if tolen!=0 || endpoints[8..16]!=[0;8]{return Err(ENOTSUP);}
                    (u64::from_le_bytes(endpoints[24..32].try_into().unwrap()),u32::from_le_bytes(endpoints[32..36].try_into().unwrap()) as u64)
                }else{(p,len)};
                let dst=destination(vm,s.0.family,p,len)?;
                s.connect(dst,retry)
            }
            31|32=>{
                let host=s.0.host()?;
                let mut addr=if num==31 {host.peer_addr()} else {host.local_addr()}.map_err(errno)?.as_socket().ok_or(EINVAL)?;
                if num==32 && addr.is_ipv4() && !addr.ip().is_loopback() && !addr.ip().is_unspecified() {addr.set_ip(GUEST.into());}
                copy_out(vm,p,len,&sockaddr(addr))?;
                Ok(0)
            }
            54=>s.ioctl(vm,p as u32,len),
            105|118=>s.option(vm,num==105,p as u32,len as u32,flags,to),
            104=>{
                // No inbound forwarding. Never expose a listener on a host adapter.
                let mut addr=destination(vm,s.0.family,p,len)?;
                if addr.ip()==GUEST {addr.set_ip(Ipv4Addr::UNSPECIFIED.into());}
                if !addr.ip().is_loopback() && !addr.ip().is_unspecified(){return Err(49);}
                if !s.0.udp && addr.ip().is_unspecified(){return Err(49);}
                if s.0.udp && addr.ip().is_unspecified() && addr.port()!=0{return Err(49);}
                s.0.host()?.bind(&addr.into()).map_err(errno)?;
                Ok(0)
            }
            134=>{
                use std::net::Shutdown;
                s.0.host()?.shutdown(match p as u32 {0=>Shutdown::Read,1=>Shutdown::Write,2=>Shutdown::Both,_=>return Err(EINVAL)}).map_err(errno)?;
                Ok(0)
            }
            3|4|27..=29|120|121|133|396|397|401..=403|411..=413=>{
                let write=matches!(num,4|28|121|133|397|402|412|413);
                let mut msg=match num {
                    27|28|401|402=>Message::header(vm,p,len as u32)?,
                    120|121|411|412=>Message::vectors(vm,p,len)?,
                    _=>Message {buffers:vec![(p,len)],flags:if matches!(num,29|133|403|413){flags as u32}else{0},name:to,namelen:tolen,..Default::default()},
                };
                let status=if write && msg.header!=0 && vm.read_u32(p+40)!=Some(0) {
                    if vm.read_u32(p+40)!=Some(16) || s.0.family!=1{return Err(ENOTSUP);}
                    let mut rights=[0;16];
                    if !vm.guest_read_bytes(vm.read_u64(p+32).ok_or(EFAULT)?,&mut rights){return Err(EFAULT);}
                    if rights[..12]!=[16,0,0,0,255,255,0,0,1,0,0,0]{return Err(EINVAL);}
                    let fd=i32::from_le_bytes(rights[12..].try_into().unwrap());
                    let Some(FdEntry{kind:FdKind::Socket(status),..})=self.fds.get(&fd) else{return Err(EBADF)};
                    let Transport::Local(pair)=&status.0.transport else{return Err(EBADF)};
                    Some(pair)
                }else{None};
                msg.transfer(vm,s,write,status)
            }
            _=>Err(ENOTSUP),
        }
    }
}

impl Socket {
    fn ioctl(&self,vm:&mut VmSpace,req:u32,p:u64)->Result<u64,i32>{
        match req {
            0x8004667e=>{
                let on=vm.read_u32(p).ok_or(EFAULT)?!=0;
                self.set_flags((self.flags()&!4)|((on as u32)<<2));
                return Ok(0);
            }
            0x4004667f=>return vm.write_u32(p,self.available()).then_some(0).ok_or(EFAULT),
            _ if req&0xff00!=0x6900=>return Err(ENOTTY),
            _=>{}
        }
        let en=match vm.read_cstring(p,16).as_deref(){Some("lo0")=>false,Some("en0")=>true,Some(_)=>return Err(6),None=>return Err(EFAULT)};
        let val=match req {
            0xc0206911=>if en{0x8863u32}else{0x8049}.to_le_bytes().to_vec(),
            0xc0206917=>vec![0;4],
            0xc0206933=>if en{1500u32}else{16384}.to_le_bytes().to_vec(),
            0xc0206921=>sockaddr((if en{GUEST}else{Ipv4Addr::LOCALHOST},0).into()),
            0xc0206923 if en=>sockaddr((Ipv4Addr::new(10,0,2,255),0).into()),
            0xc0206925=>sockaddr((if en{MASK}else{Ipv4Addr::new(255,0,0,0)},0).into()),
            0xc02c6938|0xc02c6948 if en=>{
                // ifmediareq is packed to 4 bytes. One active 1000baseT mode.
                let mut input=[0u8;44];
                if !vm.guest_read_bytes(p,&mut input){return Err(EFAULT);}
                let media=0x0010_0030u32;
                let list=u64::from_le_bytes(input[36..44].try_into().unwrap());
                if list!=0 && input[32..36]!=[0;4] && !vm.write_u32(list,media){return Err(EFAULT);}
                [media,0,3,media,1].into_iter().flat_map(u32::to_le_bytes).collect()
            }
            _=>return Err(ENOTTY),
        };
        vm.guest_write_bytes(p.checked_add(16).ok_or(EFAULT)?,&val).then_some(0).ok_or(EFAULT)
    }
}


// The ARM64 msghdr contains guest pointers. Gather one bounded datagram or
// stream segment, then scatter only the bytes actually received.
#[derive(Default)]
struct Message {
    buffers:Vec<(u64,u64)>, flags:u32,name:u64,namelen:u64,header:u64,
}
impl Message {
    fn vectors(vm:&mut VmSpace,p:u64,n:u64)->Result<Self,i32>{
        if n>1024{return Err(EINVAL);}
        let mut raw=vec![0;n as usize*16];
        if n!=0 && !vm.guest_read_bytes(p,&mut raw){return Err(EFAULT);}
        let buffers=raw.chunks_exact(16).map(|v|(u64::from_le_bytes(v[..8].try_into().unwrap()),u64::from_le_bytes(v[8..].try_into().unwrap()))).collect();
        Ok(Self{buffers,..Default::default()})
    }
    fn header(vm:&mut VmSpace,p:u64,flags:u32)->Result<Self,i32>{
        let mut b=[0;48];
        if !vm.guest_read_bytes(p,&mut b){return Err(EFAULT);}
        let q=|off:usize|u64::from_le_bytes(b[off..off+8].try_into().unwrap());
        let mut msg=Self::vectors(vm,q(16),q(24) as u32 as u64)?;
        msg.name=q(0);msg.namelen=q(8) as u32 as u64;msg.flags=flags;msg.header=p;
        Ok(msg)
    }
    fn transfer(&mut self,vm:&mut VmSpace,s:&Socket,write:bool,status:Option<&dns::Local>)->Result<u64,i32>{
        let mut total=0;
        for (ptr,len) in &mut self.buffers {
            if *len>(MAX_IO-total) as u64 && s.0.udp{return Err(40);}
            *len=(*len).min((MAX_IO-total) as u64);
            if !write && *len!=0 {
                let base=align_down_16k(*ptr);
                let end=crate::vm::align_up_16k(ptr.checked_add(*len).filter(|&n|n<=crate::vm::GUEST_VA_MAX).ok_or(EFAULT)?);
                if vm.entry_protection(base,end-base).unwrap_or(0)&PROT_WRITE==0{return Err(EFAULT);}
            }
            total+=*len as usize;
        }
        if total==0 && !s.0.udp {return Ok(0);}
        if write {
            let mut buf=vec![0;total];
            let mut offset=0;
            for &(p,n) in &self.buffers {
                let end=offset+n as usize;
                if n!=0 && !vm.guest_read_bytes(p,&mut buf[offset..end]){return Err(EFAULT);}
                offset=end;
            }
            if let Transport::Local(local)=&s.0.transport{return local.send(&buf,status);}
            let host=s.0.host()?;
            let count=if self.name==0 {host.send(&buf)}else{
                let addr=destination(vm,s.0.family,self.name,self.namelen)?;
                host.send_to(&buf,&addr.into())
            };
            return count.map(|n|n as u64).map_err(errno);
        }
        let mut buf=Vec::<u8>::with_capacity(total);
        if let Transport::Local(local)=&s.0.transport {
            local.receive(&mut buf,total,self.flags&2!=0)?;
        }else{
        let host=s.0.host()?;
        let flags=(self.flags&2) as i32; // MSG_PEEK
        let dst=&mut buf.spare_capacity_mut()[..total];
        let count=if self.name!=0 && s.0.udp {
            let (count,from)=host.recv_from_with_flags(dst,flags).map_err(errno)?;
            let len=if self.header==0 {self.namelen}else{self.header+8};
            copy_out(vm,self.name,len,&sockaddr(from.as_socket().ok_or(EINVAL)?))?;
            count
        }else{host.recv_with_flags(dst,flags).map_err(errno)?};
        // SAFETY: Winsock initialized exactly the returned prefix of dst.
        unsafe {buf.set_len(count);}
        }
        let count=buf.len();
        let mut offset=0;
        for &(p,n) in &self.buffers {
            let end=count.min(offset+n as usize);
            if end!=offset && !vm.guest_write_bytes(p,&buf[offset..end]){return Err(EFAULT);}
            offset=end;
        }
        if self.header!=0 && !vm.guest_write_bytes(self.header+40,&[0;8]){return Err(EFAULT);}
        Ok(count as u64)
    }
}

