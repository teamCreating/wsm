//! Synchronous mach_vm_map into a cooperating worker. The sending worker
//! retains its memory-entry send right until the target opens its own view.
use super::*;
use crate::vm::GUEST_PAGE_MASK;

pub(super) struct Pending {
    ticket: Id,
    request: Option<Reply>,
    result: Option<Kr<u64>>,
}

impl Pending {
    pub(super) fn is_ready(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn claim(&mut self) -> Option<Reply> {
        self.request.take()
    }

    pub(super) fn complete(&mut self, ticket: Id, result: Kr<u64>) -> Kr<u32> {
        if self.ticket != ticket || self.request.is_some() || self.result.is_some() {
            return Err(INVALID_VALUE);
        }
        self.result = Some(result);
        Ok(0)
    }
}

impl Kernel {
    pub(super) fn remote_map(
        &self,
        mut state: MutexGuard<State>,
        caller: Id,
        task: u32,
        entry: u32,
        range: MapRange,
    ) -> Kr<u64> {
        let space = &state.tasks[&caller].space;
        let control = space.copy_send(task)?;
        let target = state
            .ports
            .get(&control)
            .and_then(|p| p.kernel_owner)
            .ok_or(INVALID_RIGHT)?;
        if target == caller
            || state.tasks[&target]
                .space
                .reserved
                .get(&crate::runtime::MACH_PORT_TASK_SELF)
                != Some(&control)
        {
            return Err(INVALID_RIGHT);
        }
        let entry = space.copy_send(entry)?;
        let ticket = state.serial();
        let (mapping, allowed, _) = state.memory_entries.get(&entry).ok_or(INVALID_RIGHT)?;
        if range.size == 0
            || (range.offset | range.size) & GUEST_PAGE_MASK != 0
            || range
                .offset
                .checked_add(range.size)
                .is_none_or(|end| end > mapping.len() as u64)
        {
            return Err(4);
        }
        if range.prot & !range.max != 0 || range.max & !(allowed & 3) != 0 {
            return Err(2);
        }
        let request = Reply::Install(ticket, mapping.name().into(), mapping.len(), range);
        let slot = &mut state.tasks.get_mut(&target).unwrap().remote_map;
        if slot.is_some() {
            return Err(6);
        }
        *slot = Some(Pending {
            ticket,
            request: Some(request),
            result: None,
        });
        state.tasks[&target].waiting.notify();
        // A target outside Mach receive may never cooperate. Bound the
        // wait and reject late acknowledgments so it rolls back its view.
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let slot = &mut state.tasks.get_mut(&target).ok_or(16u32)?.remote_map;
            if let Some(result) = slot.as_ref().unwrap().result {
                *slot = None;
                return result;
            }
            if Instant::now() >= until {
                *slot = None;
                return Err(49);
            }
            state = self.wait(state, Some(until));
        }
    }
}
