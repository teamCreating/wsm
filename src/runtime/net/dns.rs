//! Guest-only AF_UNIX streams for libinfo, following WSApple's DNS-SD
//! framing (iNT/src/network/dnssd.hpp). Never open a host Unix path or
//! pass a Windows handle as SCM_RIGHTS.
use super::*;
use std::{cell::RefCell, collections::VecDeque, net::ToSocketAddrs, rc::{Rc, Weak},sync::{atomic::{AtomicUsize,Ordering},mpsc}};

type Inbox=RefCell<VecDeque<u8>>;
type Context=[u8;8];
const CAP:usize=65536;
const UNSUPPORTED:i32=-65544;
const INVALID:i32=-65540;
static ACTIVE:AtomicUsize=AtomicUsize::new(0);

#[derive(Debug, Default)]
pub(super) struct Local {
    inbox:Rc<Inbox>,
    peer:Option<Weak<Inbox>>,
    dns:RefCell<Option<Connection>>,
}
#[derive(Debug,Default)]
struct Connection {
    frame:Vec<u8>,
    started:bool,
    jobs:BTreeMap<Context,mpsc::Receiver<Vec<u8>>>,
}
impl Local {
    pub(super) fn pair()->(Self,Self){
        let mut a=Self::default();let mut b=Self::default();
        a.peer=Some(Rc::downgrade(&b.inbox));b.peer=Some(Rc::downgrade(&a.inbox));(a,b)
    }
    pub(super) fn connect(&self,vm:&mut VmSpace,p:u64,n:u64)->Result<u64,i32>{
        if self.peer.is_some() || self.dns.borrow().is_some(){return Err(56);}
        if !(3..=106).contains(&n){return Err(EINVAL);}
        let mut addr=vec![0;n as usize];
        if !vm.guest_read_bytes(p,&mut addr){return Err(EFAULT);}
        if addr[1]!=1{return Err(47);}
        if addr[2..].split(|&b|b==0).next()!=Some(b"/var/run/mDNSResponder".as_slice()){return Err(ENOENT);}
        *self.dns.borrow_mut()=Some(Connection::default());Ok(0)
    }
    pub(super) fn available(&self)->u32 {
        let mut inbox=self.inbox.borrow_mut();
        if let Some(dns)=self.dns.borrow_mut().as_mut(){
            dns.jobs.retain(|_,rx|{
                if inbox.len()>CAP/2{return true;}
                match rx.try_recv(){Ok(bytes)=>{inbox.extend(bytes);false},Err(mpsc::TryRecvError::Empty)=>true,Err(_)=>false}
            });
        }
        inbox.len() as u32
    }
    pub(super) fn ready(&self)->i16 {
        let read=i16::from(self.available()!=0);
        read|match &self.peer {
            Some(peer)=>match peer.upgrade(){None=>16,Some(q) if q.borrow().len()>=CAP=>0,_=>4},
            None if self.dns.borrow().is_some()=>4,
            None=>0,
        }
    }
    pub(super) fn receive(&self,out:&mut Vec<u8>,limit:usize,peek:bool)->Result<(),i32>{
        let n=limit.min(self.available() as usize);
        if n==0 && self.ready()&16==0{return Err(35);}
        let mut q=self.inbox.borrow_mut();
        if peek{out.extend(q.iter().take(n));}else{out.extend(q.drain(..n));}
        Ok(())
    }
    pub(super) fn send(&self,data:&[u8],status:Option<&Self>)->Result<u64,i32>{
        if let Some(peer)=&self.peer {
            if status.is_some(){return Err(ENOTSUP);}
            let inbox=peer.upgrade().ok_or(32)?;
            let mut q=inbox.borrow_mut();
            let n=data.len().min(CAP.saturating_sub(q.len()));
            if n==0{return Err(35);}
            q.extend(&data[..n]);return Ok(n as u64);
        }
        let mut dns=self.dns.borrow_mut();
        let conn=dns.as_mut().ok_or(57)?;
        let receiver=if let Some(s)=status{Some(s.peer.as_ref().and_then(Weak::upgrade).ok_or(EBADF)?)}else{None};
        if receiver.as_ref().is_some_and(|q|q.borrow().len()>CAP-4){return Err(35);}
        if conn.frame.len()+data.len()>4096{return Err(EINVAL);}
        conn.frame.extend(data);
        if conn.frame.len()<28 || conn.frame.len()<28+word(&conn.frame,4) as usize {
            return if receiver.is_some(){Err(EINVAL)}else{Ok(data.len() as u64)};
        }
        let frame=std::mem::take(&mut conn.frame);
        if word(&frame,0)!=1 || frame.len()!=28+word(&frame,4) as usize{return Err(EINVAL);}
        let id=frame[16..24].try_into().unwrap();
        match (word(&frame,12),receiver){
            (1,None) if !conn.started && frame.len()==28=>{
                conn.started=true;self.inbox.borrow_mut().extend([0;4]);
            }
            (63,None)=>{conn.jobs.remove(&id);}
            (op,Some(out)) if conn.started=>{
                let code=conn.query(op,id,&frame[28..]).err().unwrap_or(0);
                out.borrow_mut().extend(code.to_be_bytes());
            }
            _=>return Err(ENOTSUP),
        }
        Ok(data.len() as u64)
    }
}
fn word(data:&[u8],i:usize)->u32 {u32::from_be_bytes(data[i..i+4].try_into().unwrap())}
impl Connection {
    fn query(&mut self,op:u32,id:Context,body:&[u8])->Result<(),i32>{
        if !matches!(op,8|15){return Err(UNSUPPORTED);}
        if body.len()<15 || body[0]!=0 {return Err(INVALID);}
        let index=word(body,5);
        let start=if op==15 {13}else{9};
        let end=start+body[start..].iter().position(|&b|b==0).ok_or(INVALID)?;
        let name=std::str::from_utf8(&body[start..end]).map_err(|_|INVALID)?.trim_end_matches('.').to_ascii_lowercase();
        if name.len()>253 || name.split('.').any(|l|l.is_empty() || l.len()>63 || !l.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'-'||c==b'_')){return Err(INVALID);}
        let mut tail=&body[end+1..];
        let families=if op==15 {match word(body,9){0=>3,n @ 1..=3=>n,_=>return Err(UNSUPPORTED)}} else {
            if tail.len()<4{return Err(INVALID);}
            let rr=word(tail,0);tail=&tail[4..];
            match rr{0x10001=>1,0x1c0001=>2,_=>return Err(UNSUPPORTED)}
        };
        while !tail.is_empty(){
            if tail.len()<8 || !matches!((word(tail,0),word(tail,4)),(0x40004,0|1)|(0x30004|0x60004,0)){return Err(UNSUPPORTED);}
            tail=&tail[8..];
        }
        let local=name=="localhost" || name.ends_with(".localhost");
        if (!local && (index!=0 || word(body,1)&0x28000000!=0)) || (local && index==EN_INDEX) {return Err(UNSUPPORTED);}
        if self.jobs.contains_key(&id) {return Err(-65547);}
        if self.jobs.len()>=32 || ACTIVE.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|(n<32).then_some(n+1)).is_err(){return Err(-65539);}
        let (tx,rx)=mpsc::channel();
        // Blocking name lookup is isolated from the emulated CPU. Dropping a
        // query's receiver cancels delivery even if the context ID is reused.
        if std::thread::Builder::new().spawn(move || {
            let mut addresses=Vec::new();
            if local {addresses.extend([IpAddr::V4(Ipv4Addr::LOCALHOST),IpAddr::V6(Ipv6Addr::LOCALHOST)]);}
            else if !name.ends_with(".invalid") && !name.ends_with(".local") && let Ok(answers)=(name.as_str(),0).to_socket_addrs(){
                for a in answers.take(32){if !addresses.contains(&a.ip()){addresses.push(a.ip());}}
            }
            let _=tx.send(reply(id,op,&name,families,addresses));
            ACTIVE.fetch_sub(1,Ordering::Relaxed);
        }).is_err(){ACTIVE.fetch_sub(1,Ordering::Relaxed);return Err(-65539);}
        self.jobs.insert(id,rx);
        Ok(())
    }
}
fn reply(id:Context,op:u32,name:&str,families:u32,addresses:Vec<IpAddr>)->Vec<u8>{
    let mut records=vec![];
    for (bit,rr) in [(1,1u16),(2,28)] {
        if bit&families==0 {continue;}
        let before=records.len();
        for ip in &addresses {
            if ip.is_ipv4()!=(bit==1){continue;}
            let bytes=match ip {IpAddr::V4(ip)=>ip.octets().to_vec(),IpAddr::V6(ip)=>ip.octets().to_vec()};
            records.push((rr,bytes,u32::from(ip.is_loopback())));
        }
        if records.len()==before {records.push((rr,vec![],0));}
    }
    let mut out=vec![];
    for (i,(rr,data,index)) in records.iter().enumerate(){
        let flags=2+u32::from(i+1<records.len());
        let error=if data.is_empty(){-65554i32}else{0};
        for v in [1u32,(24+name.len()+data.len()) as u32,0,if op==15 {72}else{68}]{out.extend(v.to_be_bytes());}
        out.extend(id);
        for v in [0,flags,*index,error as u32]{out.extend(v.to_be_bytes());}
        out.extend(name.as_bytes());out.extend(b".\0");
        for v in [*rr,1,data.len() as u16]{out.extend(v.to_be_bytes());}
        out.extend(data);out.extend((if error==0{60u32}else{0}).to_be_bytes());
    }
    out
}
