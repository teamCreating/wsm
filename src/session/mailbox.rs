//! Short synchronous RPCs can finish before the other thread sleeps. Keep
//! the pipes for large frames, idle peers and reliable disconnect detection.
use super::*;
use crate::shared::SharedMapping;
use std::sync::atomic::{AtomicU32, Ordering};

const SLOT: usize = 16384;
const PARKED: u32 = u32::MAX;

pub(super) struct Mailbox {
    mapping: SharedMapping,
    outbound: usize,
}

impl Mailbox {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self { mapping: SharedMapping::create(SLOT * 2).map_err(io::Error::other)?, outbound: SLOT })
    }
    pub(super) fn name(&self) -> String { self.mapping.name().to_owned() }
    pub(super) fn open(name: &str) -> io::Result<Self> {
        Ok(Self { mapping: SharedMapping::open(name, SLOT * 2).map_err(io::Error::other)?, outbound: 0 })
    }
    fn slot(&self, offset: usize) -> (&AtomicU32, *mut u8) {
        let ptr = self.mapping.page_ptr(offset);
        // SAFETY: each 16 KiB slot starts at an aligned, mapped address.
        unsafe { (AtomicU32::from_ptr(ptr.cast()), ptr.add(4)) }
    }

    pub(super) fn send(&self, pipe: &mut impl Write, frame: &mut Vec<u8>, value: &impl Serialize) -> io::Result<()> {
        encode(frame, value)?;
        let (state, dst) = self.slot(self.outbound);
        if frame.len() <= SLOT && state.load(Ordering::Acquire) == 0 {
            let payload = &frame[4..];
            // SAFETY: one outstanding request per connection, including cleanup.
            // The peer cannot read the payload until the length is published.
            unsafe { std::ptr::copy_nonoverlapping(payload.as_ptr(), dst, payload.len()) };
            if !payload.is_empty() && state.compare_exchange(0, payload.len() as u32, Ordering::Release, Ordering::Relaxed).is_ok() {
                return Ok(());
            }
        }
        pipe.write_all(frame)
    }

    pub(super) fn recv<T: DeserializeOwned>(&self, pipe: &mut impl Read, frame: &mut Vec<u8>) -> io::Result<T> {
        let (state, src) = self.slot(SLOT - self.outbound);
        for _ in 0..750 {
            if state.load(Ordering::Relaxed) != 0 { break; }
            std::hint::spin_loop();
        }
        // The CAS decides which transport owns this frame. If sleep wins,
        // even a sender that has already copied its bytes must use the pipe.
        match state.compare_exchange(0, PARKED, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                let result = read_frame(pipe, frame);
                state.store(0, Ordering::Release);
                result
            }
            Err(len) if len as usize <= SLOT - 4 => {
                frame.resize(len as usize, 0);
                // SAFETY: copy the bounded payload to local storage before
                // decoding it. No slice borrows writable shared memory.
                unsafe { std::ptr::copy_nonoverlapping(src, frame.as_mut_ptr(), frame.len()) };
                state.store(0, Ordering::Release);
                decode(frame)
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "bad mailbox length")),
        }
    }
}
