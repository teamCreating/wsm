//! Process-private libpthread wait queues. Userland reserves tickets before
//! entering the kernel, so a matching unlock or signal can arrive first.
use super::*;

const INC: u32 = 0x100;
const COUNT: u32 = 0xffff_ff00;
const MUTEX_GRANT: u32 = 3; // exclusive + kernel-managed
const CV_CLEAR: u32 = 1;
const CV_PREPOST: u32 = 2;
const EBUSY: i32 = 16;
const RW_KERNEL: u32 = 1;
const RW_EXCLUSIVE: u32 = 2;
const RW_WRITERS: u32 = 4;
const RW_OVERLAP: u32 = 0x40;
const RW_RESET: u32 = 0x80;
const RW_SAVED_WRITER: u32 = 4;

pub(super) enum Prepost {
    Mutex { addr: u64, ticket: u32 },
    Cond { addr: u64, through: u32, count: u32 },
}

#[derive(Clone, Copy)]
struct RwHandoff {
    through: u32,
    unlocked: u32,
    sequence: u32,
}

#[derive(Default)]
pub(super) struct RwWaitQueue {
    handoff: Option<RwHandoff>,
    last_unlock: Option<u32>,
    readers_through: Option<u32>,
    reset_seen: bool,
}

fn newer(a: u32, b: u32) -> bool {
    ((a & COUNT).wrapping_sub(b & COUNT) as i32) > 0
}

fn first_fit(flags: u32) -> bool {
    flags & 0x1c0 == 0x80
}

impl DarwinProcess {
    pub(in crate::runtime) fn sys_psynch(&mut self, num: u32, indirect: bool) {
        let start = usize::from(indirect);
        let args = self.ctx.x[start..start + 8].try_into().unwrap();
        match self.threads.psynch(&mut self.ctx, num, args) {
            Ok(value) => self.set_bsd_ok(value.into()),
            Err(errno) => self.set_bsd_err(errno),
        }
    }
}

impl Threads {
    fn park_psynch(
        &mut self,
        context: &mut ThreadContext,
        kind: WaitKind,
        deadline: Option<Instant>,
    ) {
        let mut context = std::mem::take(context);
        context.nzcv &= !(1 << 29);
        context.x[0] = 0;
        self.waiting.push_back(Waiter {
            kind,
            deadline,
            no_errno: false,
            thread: std::mem::take(&mut self.current),
            context,
        });
        self.discard = true;
    }

    fn mutex_high(&self, addr: u64, ticket: u32) -> u32 {
        self.waiting.iter().fold(ticket, |high, w| match w.kind {
            WaitKind::Mutex(a, seq) if a == addr && newer(seq, high) => seq,
            _ => high,
        })
    }

    fn mutex_drop(&mut self, addr: u64, l: u32, u: u32, flags: u32) {
        let fifo = first_fit(flags);
        let ticket = if fifo {
            l & COUNT
        } else {
            (u & COUNT).wrapping_add(INC)
        };
        if let Some(index) = self.waiting.iter().position(
            |w| matches!(w.kind, WaitKind::Mutex(a, seq) if a == addr && (fifo || seq == ticket)),
        ) {
            let mut w = self.waiting.remove(index).unwrap();
            let WaitKind::Mutex(_, seq) = w.kind else {
                unreachable!()
            };
            w.context.x[0] = (self.mutex_high(addr, seq) | MUTEX_GRANT).into();
            self.ready.push_back((w.thread, w.context));
        } else {
            self.preposts.push(Prepost::Mutex { addr, ticket });
        }
    }

    fn cv_bits(&self, addr: u64) -> u32 {
        if self
            .waiting
            .iter()
            .any(|w| matches!(w.kind, WaitKind::Cond(a, _) if a == addr))
        {
            0
        } else if self
            .preposts
            .iter()
            .any(|p| matches!(p, Prepost::Cond {addr: a, ..} if *a == addr))
        {
            CV_PREPOST
        } else {
            CV_CLEAR
        }
    }

    fn cv_signal(
        &mut self,
        addr: u64,
        l: u32,
        s: u32,
        u: u32,
        broadcast: bool,
        port: u32,
    ) -> Result<u32, i32> {
        if newer(s, l) || (port == 0 && !newer(l, u)) {
            return Err(EINVAL);
        }
        let thread_port = |t: &Thread| {
            if t.id == 0 {
                MACH_PORT_THREAD_SELF
            } else {
                t.port
            }
        };
        if port != 0
            && !std::iter::once(&self.current)
                .chain(self.ready.iter().map(|(t, _)| t))
                .chain(&self.parked)
                .chain(self.waiting.iter().map(|w| &w.thread))
                .any(|t| thread_port(t) == port)
        {
            return Err(3); // ESRCH
        }
        // Ticket order can differ from scheduler arrival order. Prefer the
        // oldest eligible ticket at or after U+1. If only earlier waiters
        // remain, or the named thread moved on, Darwin broadcasts to avoid
        // stranding a waiter whose own signal may already have been spent.
        let eligible =
            |w: &Waiter| matches!(w.kind, WaitKind::Cond(a, seq) if a == addr && !newer(seq, l));
        let next = self
            .waiting
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                let WaitKind::Cond(_, seq) = w.kind else {
                    return None;
                };
                (eligible(w) && newer(seq, u) && (port == 0 || thread_port(&w.thread) == port))
                    .then_some((seq.wrapping_sub(u), i))
            })
            .min()
            .map(|(_, i)| i);
        let broadcast =
            broadcast || (next.is_none() && (port != 0 || self.waiting.iter().any(eligible)));
        let mut woke = 0;
        for i in 0..self.waiting.len() {
            let w = self.waiting.pop_front().unwrap();
            if eligible(&w) && (broadcast || next == Some(i)) {
                self.ready.push_back((w.thread, w.context));
                woke += INC;
            } else {
                self.waiting.push_back(w);
            }
        }
        // A normal wake is charged against S by the signalling thread. A
        // preposted wake is charged later by the thread consuming the post.
        let pending = l.wrapping_sub(s);
        if broadcast {
            self.preposts.retain(|p| {
                !matches!(p, Prepost::Cond { addr: a, through, .. }
                    if *a == addr && !newer(*through, l))
            });
        }
        let count = if broadcast {
            pending.saturating_sub(woke)
        } else if port == 0 && woke == 0 && pending != 0 {
            INC
        } else {
            0
        };
        if count != 0 {
            self.preposts.push(Prepost::Cond {
                addr,
                through: l,
                count,
            });
        }
        Ok(woke | self.cv_bits(addr))
    }

    fn grant_rwlock(&mut self, addr: u64, queue: &mut RwWaitQueue) -> Option<u32> {
        let handoff = queue.handoff?;
        let tickets = || {
            self.waiting.iter().filter_map(|w| match w.kind {
                WaitKind::RwLock {
                    addr: lock,
                    ticket,
                    writer,
                } if lock == addr => Some((ticket, writer)),
                _ => None,
            })
        };
        // libpthread reserves tickets before entering the kernel. Wait for
        // all reservations covered by the unlock before choosing the cohort.
        let expected = handoff.through.wrapping_sub(handoff.unlocked) / INC;
        let arrived = tickets()
            .filter(|&(ticket, _)| !newer(ticket, handoff.through))
            .count() as u32;
        if arrived < expected {
            return None;
        }
        queue.handoff = None;
        queue.last_unlock = Some(handoff.unlocked);
        queue.reset_seen = false;
        if expected == 0 {
            return Some(0);
        }

        let writer_tickets = || tickets().filter_map(|(ticket, writer)| writer.then_some(ticket));
        let first_writer = writer_tickets().reduce(|a, b| if newer(a, b) { b } else { a });
        let reader_can_run = |ticket| first_writer.is_none_or(|writer| newer(writer, ticket));
        let readers = tickets()
            .filter(|&(ticket, writer)| !writer && reader_can_run(ticket))
            .count() as u32;
        let writers = writer_tickets().count();
        let (count, flags) = if readers == 0 {
            let more_writers = if writers > 1 { RW_WRITERS } else { 0 };
            (1, RW_KERNEL | RW_EXCLUSIVE | more_writers)
        } else if writers != 0 {
            (readers, RW_KERNEL | RW_WRITERS)
        } else {
            queue.readers_through = Some(handoff.sequence.wrapping_add(readers * INC) & COUNT);
            (readers, 0)
        };
        let grant = count * INC | flags;
        for _ in 0..self.waiting.len() {
            let mut w = self.waiting.pop_front().unwrap();
            let selected = match w.kind {
                WaitKind::RwLock {
                    addr: lock,
                    ticket,
                    writer,
                } if lock == addr => {
                    if readers == 0 {
                        writer && first_writer == Some(ticket)
                    } else {
                        !writer && reader_can_run(ticket)
                    }
                }
                _ => false,
            };
            if selected {
                w.context.x[0] = grant.into();
                if w.thread.suspend_count == 0 {
                    self.ready.push_back((w.thread, w.context));
                    continue;
                }
                w.kind = WaitKind::Suspended;
            }
            self.waiting.push_back(w);
        }
        Some(grant)
    }

    fn rwlock(
        &mut self,
        ctx: &mut ThreadContext,
        num: u32,
        addr: u64,
        l: u32,
        u: u32,
        s: u32,
    ) -> u32 {
        let mut queue = self.rwlocks.remove(&addr).unwrap_or_default();
        if l & RW_RESET != 0 && !queue.reset_seen {
            queue = RwWaitQueue {
                reset_seen: true,
                ..Default::default()
            };
        }
        let result = if num == 308 {
            let u = u & COUNT;
            let stale = queue.last_unlock.is_some_and(|last| !newer(u, last))
                || queue
                    .handoff
                    .is_some_and(|handoff| newer(handoff.unlocked, u));
            if stale {
                0
            } else {
                queue.readers_through = None;
                queue.handoff = Some(RwHandoff {
                    through: l & COUNT,
                    unlocked: u,
                    sequence: s,
                });
                self.grant_rwlock(addr, &mut queue).unwrap_or(l)
            }
        } else if num == 306
            && l & RW_WRITERS == 0
            && s & RW_SAVED_WRITER == 0
            && let Some(through) = queue.readers_through.filter(|&through| !newer(s, through))
        {
            // The reader reached the kernel while the previous batch was
            // being installed by libpthread. Its grant advances S by one.
            queue.readers_through = Some(through.wrapping_add(INC));
            INC | RW_OVERLAP
        } else {
            self.park_psynch(
                ctx,
                WaitKind::RwLock {
                    addr,
                    ticket: l & COUNT,
                    writer: num == 307,
                },
                None,
            );
            self.grant_rwlock(addr, &mut queue);
            0
        };
        self.rwlocks.insert(addr, queue);
        result
    }

    fn psynch(&mut self, ctx: &mut ThreadContext, num: u32, args: [u64; 8]) -> Result<u32, i32> {
        let [addr, ls, ud, a3, a4, a5, a6, a7] = args;
        let l = ls as u32 & COUNT;
        let s = (ls >> 32) as u32 & COUNT;
        let u = ud as u32 & COUNT;
        let flags = match num {
            301 | 302 | 306..=308 => a4,
            303 => a3,
            304 => a7,
            305 => a5,
            312 => a6,
            _ => unreachable!(),
        } as u32;
        if addr == 0 {
            return Err(EINVAL);
        }
        if flags & 0x10 != 0 {
            return Err(ENOTSUP); // PTHREAD_PROCESS_SHARED
        }
        match num {
            301 => {
                if let Some(i) = self.preposts.iter().position(|p| {
                    matches!(p, Prepost::Mutex { addr: a, ticket }
                        if *a == addr && (first_fit(flags) || *ticket == l))
                }) {
                    self.preposts.remove(i);
                    return Ok(self.mutex_high(addr, l) | MUTEX_GRANT);
                }
                self.park_psynch(ctx, WaitKind::Mutex(addr, l), None);
            }
            302 => self.mutex_drop(addr, l, u, flags),
            303 => {
                if u / INC > MAX_THREADS as u32 {
                    return Err(EBUSY);
                }
                return self.cv_signal(addr, l, s, (ud >> 32) as u32, true, 0);
            }
            304 => return self.cv_signal(addr, l, s, u, false, a3 as u32),
            305 => {
                if !newer(l, s) {
                    return Err(EINVAL);
                }
                let nanos = a7 as u32 & 0x3fff_ffff;
                if (a6 as i64) < 0 || nanos >= 1_000_000_000 {
                    return Err(EINVAL);
                }
                let duration = Duration::new(a6, nanos);
                let deadline = if duration.is_zero() {
                    None
                } else {
                    Instant::now().checked_add(duration)
                };
                if a3 != 0 {
                    self.mutex_drop(a3, a4 as u32, (a4 >> 32) as u32, flags);
                }
                if let Some(i) = self.preposts.iter().position(|p| {
                    matches!(p, Prepost::Cond { addr: a, through, .. }
                        if *a == addr && !newer(l, *through))
                }) {
                    if let Prepost::Cond { count, .. } = &mut self.preposts[i] {
                        *count -= INC;
                        if *count == 0 {
                            self.preposts.remove(i);
                        }
                    }
                    return Ok(INC | self.cv_bits(addr));
                }
                self.park_psynch(ctx, WaitKind::Cond(addr, l), deadline);
            }
            306..=308 => return Ok(self.rwlock(ctx, num, addr, ls as u32, u, a3 as u32)),
            312 => self.preposts.retain(|p| match p {
                Prepost::Mutex { addr: a, ticket } => {
                    flags & 0x2000 == 0 || *a != addr || newer(*ticket, l)
                }
                Prepost::Cond {
                    addr: a, through, ..
                } => flags & 0x2000 != 0 || *a != addr || newer(*through, a5 as u32),
            }),
            _ => unreachable!(),
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 0x540;
    const CV: u64 = 0x580;
    const RW: u64 = 0x5c0;

    fn call(t: &mut Threads, port: u32, num: u32, args: &[u64]) -> Result<u32, i32> {
        let mut regs = [0; 8];
        regs[..args.len()].copy_from_slice(args);
        t.current.id = port.into();
        t.current.port = port;
        t.discard = false;
        t.psynch(&mut ThreadContext::default(), num, regs)
    }

    #[test]
    fn rwlock_grants_readers_before_the_next_writer() {
        let t = &mut Threads::default();
        assert_eq!(call(t, 3, 307, &[RW, 0x487, 0, 0x100, 0x20]), Ok(0));
        assert_eq!(call(t, 4, 306, &[RW, 0x383, 0, 0x100, 0x20]), Ok(0));
        assert_eq!(call(t, 5, 306, &[RW, 0x283, 0, 0x100, 0x20]), Ok(0));
        assert!(t.ready.is_empty());

        assert_eq!(call(t, 2, 308, &[RW, 0x487, 0x100, 0x106, 0x20]), Ok(0x205));
        assert_eq!(t.waiting.len(), 1);
        for port in [4, 5] {
            let (thread, context) = t.ready.pop_front().unwrap();
            assert_eq!(thread.port, port);
            assert_eq!(context.x[0], 0x205);
        }
        assert_eq!(call(t, 5, 308, &[RW, 0x405, 0x300, 0x306, 0x20]), Ok(0x103));
        let (writer, context) = t.ready.pop_front().unwrap();
        assert_eq!(writer.port, 3);
        assert_eq!(context.x[0], 0x103);
        assert!(t.waiting.is_empty());
    }

    #[test]
    fn rwlock_unlock_before_wait_keeps_ticket_order_across_wrap() {
        let t = &mut Threads::default();
        assert_eq!(
            call(t, 2, 308, &[RW, 0x187, 0xffff_ff00, 0xffff_ff06, 0x20]),
            Ok(0x187)
        );
        assert_eq!(
            call(t, 4, 306, &[RW, 0x181, 0xffff_ff00, 0xffff_ff06, 0x20]),
            Ok(0)
        );
        assert!(t.ready.is_empty());
        assert_eq!(
            call(t, 3, 307, &[RW, 0x85, 0xffff_ff00, 0xffff_ff02, 0x20]),
            Ok(0)
        );
        let (writer, context) = t.ready.pop_front().unwrap();
        assert_eq!(writer.port, 3);
        assert_eq!(context.x[0], 0x103);
        assert_eq!(call(t, 3, 308, &[RW, 0x103, 0, 2, 0x20]), Ok(0x100));
        let (reader, context) = t.ready.pop_front().unwrap();
        assert_eq!(reader.port, 4);
        assert_eq!(context.x[0], 0x100);
        assert_eq!(call(t, 5, 306, &[RW, 0x201, 0, 2, 0x20]), Ok(0x140));
        assert!(!t.discard);
    }

    #[test]
    fn first_fit_and_cond_release() {
        let t = &mut Threads::default();
        call(t, 3, 301, &[M, 0x102, 0, 4, 0x20a0]).unwrap();
        assert!(t.discard);
        call(t, 4, 305, &[CV, 0x1_00000100, 0, M, 0x100_00000100, 0x10a0]).unwrap();
        assert!(t.discard);
        let (owner, ctx) = t.ready.pop_front().unwrap();
        assert_eq!(owner.port, 3);
        assert_eq!(ctx.x[0], 0x103);
        assert_eq!(call(t, 3, 303, &[CV, 0x100, 0x100]), Ok(0x101));
        let (waiter, ctx) = t.ready.pop_front().unwrap();
        assert_eq!(waiter.port, 4);
        assert_eq!(ctx.x[0], 0);
        assert!(t.waiting.is_empty() && t.preposts.is_empty());
    }

    #[test]
    fn fairshare_follows_tickets_and_wraps() {
        let t = &mut Threads::default();
        call(t, 3, 301, &[M, 0x103, 0, 4, 0x2060]).unwrap();
        call(t, 4, 302, &[M, 0x103, 0xffff_ff00, 0, 0x3060]).unwrap();
        assert!(t.ready.is_empty());
        assert_eq!(call(t, 5, 301, &[M, 3, 0, 4, 0x2060]), Ok(0x103));
        assert!(!t.discard);
        call(t, 5, 302, &[M, 0x103, 0, 0, 0x3060]).unwrap();
        assert_eq!(t.ready[0].0.port, 3);
        assert!(t.waiting.is_empty() && t.preposts.is_empty());
    }

    #[test]
    fn targeted_signal_and_broadcast_do_not_wake_newer_waiters() {
        let t = &mut Threads::default();
        for id in 1..=4 {
            call(t, id, 305, &[CV, u64::from(id) << 8]).unwrap();
        }
        assert_eq!(call(t, 7, 304, &[CV, 0x300, 0, 2]), Ok(0x100));
        assert_eq!(t.ready[0].0.port, 2);
        assert_eq!(call(t, 7, 303, &[CV, 0x100_00000300, 0x200]), Ok(0x200));
        assert_eq!(t.waiting.len(), 1);
        assert_eq!(t.waiting[0].thread.port, 4);
    }

    #[test]
    fn signals_follow_tickets_and_recover_when_target_moves_on() {
        let t = &mut Threads::default();
        for id in [3, 1, 2] {
            call(t, id, 305, &[CV, u64::from(id) << 8]).unwrap();
        }
        assert_eq!(call(t, 7, 304, &[CV, 0x300, 0]), Ok(0x100));
        assert_eq!(t.ready[0].0.port, 1);
        assert_eq!(call(t, 7, 304, &[CV, 0x100_00000300, 0x100, 1]), Ok(0x201));
        assert!(t.waiting.is_empty());
    }

    #[test]
    fn preposts_are_consumed_once_or_explicitly_cleared() {
        let t = &mut Threads::default();
        assert_eq!(call(t, 2, 304, &[CV, 0x100, 0]), Ok(CV_PREPOST));
        assert_eq!(call(t, 3, 305, &[CV, 0x1_00000100]), Ok(0x101));
        assert!(!t.discard);
        assert_eq!(
            call(t, 2, 303, &[CV, 0x100_00000300, 0x100_00000200]),
            Ok(CV_PREPOST)
        );
        assert_eq!(call(t, 4, 305, &[CV, 0x100_00000200]), Ok(0x102));
        assert_eq!(call(t, 2, 312, &[CV, 0x300, 0, 0, 0, 0x300]), Ok(0));
        assert!(t.preposts.is_empty());
    }
}
