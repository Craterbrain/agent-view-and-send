//! Bounded FIFO for one event-stream subscriber. The host owns disconnects
//! and replay. Rejecting a frame invalidates the entire stream.
use std::collections::VecDeque;

pub struct Events {
    frames: VecDeque<Box<[u8]>>,
    remaining: usize,
    limit: usize,
}

impl Events {
    pub fn new(limit: usize, bytes: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            remaining: bytes,
            limit,
        }
    }
    pub fn push(&mut self, frame: &[u8]) -> bool {
        if frame.is_empty() || self.frames.len() >= self.limit || frame.len() > self.remaining {
            self.frames.clear();
            self.limit = 0;
            return false;
        }
        self.remaining -= frame.len();
        self.frames.push_back(frame.into());
        true
    }
    pub fn pop(&mut self) -> Option<Box<[u8]>> {
        let frame = self.frames.pop_front()?;
        self.remaining += frame.len();
        Some(frame)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn avs_events_new_v1(limit: usize, bytes: usize) -> *mut Events {
    Box::into_raw(Box::new(Events::new(limit, bytes)))
}

/// # Safety
/// Pass a live, exclusively owned handle from avs_events_new_v1 exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_events_free_v1(q: *mut Events) {
    if !q.is_null() {
        drop(unsafe { Box::from_raw(q) })
    }
}

/// # Safety
/// q is an exclusively owned live handle. data is readable for len bytes
/// during this call and does not alias q.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_events_push_v1(q: *mut Events, data: *const u8, len: usize) -> bool {
    if data.is_null() || len > isize::MAX as usize {
        return false;
    }
    unsafe { (*q).push(std::slice::from_raw_parts(data, len)) }
}

/// # Safety
/// q is live. out is writable and disjoint from q. Copy the returned bytes
/// before modifying or freeing q. Null means the queue is empty.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_events_front_v1(q: *const Events, out: *mut usize) -> *const u8 {
    let Some(frame) = (unsafe { &*q }).frames.front() else {
        return std::ptr::null();
    };
    unsafe { *out = frame.len() };
    frame.as_ptr()
}

/// # Safety
/// q is an exclusively owned live handle. Invalidates the front pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_events_pop_v1(q: *mut Events) {
    unsafe { (*q).pop() };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fifo_and_recovery_of_capacity() {
        let mut q = Events::new(2, 5);
        assert!(q.push(b"one") && q.push(b"ab"));
        assert_eq!(q.pop().as_deref(), Some(b"one".as_slice()));
        assert!(q.push(b"two"));
        assert_eq!(q.pop().unwrap().as_ref(), b"ab");
        assert_eq!(q.pop().unwrap().as_ref(), b"two");
        assert!(q.pop().is_none());
    }
    #[test]
    fn overflow_discards_backlog_and_stays_closed() {
        for mut q in [Events::new(1, 10), Events::new(10, 3)] {
            assert!(q.push(b"abc"));
            assert!(!q.push(b"d"));
            assert!(q.pop().is_none());
            assert!(!q.push(b"x"));
        }
    }
}
