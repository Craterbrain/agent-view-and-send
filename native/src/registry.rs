//! Per-host terminal lifecycle index. No terminal content, descriptors or
//! callbacks cross this boundary. Insertion order determines shared-shell reuse.
#[derive(Clone, Copy)]
struct Entry {
    key: u64,
    shared: bool,
    attached: bool,
    last_client: f64,
    ended: Option<f64>,
}

impl Entry {
    fn expired(&self, now: f64, idle: f64, keep: f64) -> bool {
        !self.attached
            && match self.ended {
                Some(at) => now - at.max(self.last_client) > keep,
                None => now - self.last_client > idle,
            }
    }
}

#[derive(Default)]
pub struct Registry(Vec<Entry>);

impl Registry {
    fn update(&mut self, item: Entry) {
        if let Some(current) = self.0.iter_mut().find(|e| e.key == item.key) {
            *current = item;
        } else {
            self.0.push(item);
        }
    }
    pub fn running(&self) -> usize {
        self.0.iter().filter(|e| e.ended.is_none()).count()
    }
    pub fn shared(&self) -> Option<u64> {
        self.0
            .iter()
            .find(|e| e.shared && e.ended.is_none())
            .map(|e| e.key)
    }
    pub fn expired(&self, now: f64, idle: f64, keep: f64) -> impl Iterator<Item = u64> + '_ {
        self.0
            .iter()
            .filter(move |e| e.expired(now, idle, keep))
            .map(|e| e.key)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn avs_registry_new_v1() -> *mut Registry {
    Box::into_raw(Box::default())
}

/// # Safety
/// Release one live registry exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_free_v1(ptr: *mut Registry) {
    if !ptr.is_null() {
        drop(unsafe { Box::from_raw(ptr) })
    }
}

/// # Safety
/// The caller exclusively owns a live registry. Keys are 48-bit session IDs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_update_v1(
    ptr: *mut Registry,
    key: u64,
    shared: bool,
    attached: bool,
    last_client: f64,
    exited: bool,
    ended: f64,
) {
    unsafe { &mut *ptr }.update(Entry {
        key,
        shared,
        attached,
        last_client,
        ended: exited.then_some(ended),
    });
}

/// # Safety
/// The caller exclusively owns a live registry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_remove_v1(ptr: *mut Registry, key: u64) {
    unsafe { &mut *ptr }.0.retain(|e| e.key != key);
}

/// # Safety
/// The caller borrows a live registry without mutation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_running_v1(ptr: *const Registry) -> usize {
    unsafe { &*ptr }.running()
}

/// # Safety
/// The caller borrows a live registry without mutation. All ones means absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_shared_v1(ptr: *const Registry) -> u64 {
    unsafe { &*ptr }.shared().unwrap_or(u64::MAX)
}

/// # Safety
/// A live registry and disjoint output storage for capacity keys. The result
/// is the total number of expired sessions, even with a short output buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_registry_expired_v1(
    ptr: *const Registry,
    now: f64,
    idle: f64,
    keep: f64,
    out: *mut u64,
    capacity: usize,
) -> usize {
    let mut count = 0;
    for key in unsafe { &*ptr }.expired(now, idle, keep) {
        if count < capacity {
            unsafe { out.add(count).write(key) };
        }
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lifecycle() {
        let mut r = Registry::default();
        let mut first = Entry {
            key: 0,
            shared: true,
            attached: false,
            last_client: 10.,
            ended: None,
        };
        r.update(first);
        r.update(Entry {
            key: 1,
            attached: true,
            ..first
        });
        assert_eq!(r.running(), 2);
        assert_eq!(r.shared(), Some(0));
        assert_eq!(r.expired(20., 10., 3.).count(), 0);
        assert_eq!(r.expired(21., 10., 3.).collect::<Vec<_>>(), vec![0]);
        first.ended = Some(22.);
        r.update(first);
        assert_eq!(r.running(), 1);
        assert_eq!(r.shared(), Some(1));
        assert_eq!(r.expired(25., 10., 3.).count(), 0);
        first.last_client = 26.;
        r.update(first);
        assert_eq!(r.expired(29., 10., 3.).count(), 0);
        assert_eq!(r.expired(30., 10., 3.).collect::<Vec<_>>(), vec![0]);
    }
}
