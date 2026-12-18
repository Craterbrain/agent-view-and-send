//! Replay storage. Offsets are relative to the oldest retained byte.
use std::collections::VecDeque;

#[derive(Default)]
pub struct Ring(VecDeque<u8>);

impl Ring {
    pub fn append(&mut self, data: &[u8], limit: usize) -> usize {
        let tail = &data[data.len().saturating_sub(limit)..];
        let keep = limit - tail.len();
        self.0.drain(..self.0.len().saturating_sub(keep));
        // An uneven first read can otherwise double capacity past the
        // replay budget. Allocate lazily and cap the final growth step.
        let required = self.0.len() + tail.len();
        if required > self.0.capacity() {
            let target = required.max(self.0.capacity().saturating_mul(2)).min(limit);
            self.0.reserve_exact(target - self.0.len());
        }
        self.0.extend(tail);
        self.0.len()
    }
    pub fn read(&self, offset: usize, dest: &mut [u8]) -> bool {
        if offset > self.0.len() || dest.len() > self.0.len() - offset {
            return false;
        }
        let (a, b) = self.0.as_slices();
        let first = dest.len().min(a.len().saturating_sub(offset));
        if first > 0 {
            dest[..first].copy_from_slice(&a[offset..offset + first]);
        }
        let start = offset.saturating_sub(a.len());
        let rest = &mut dest[first..];
        rest.copy_from_slice(&b[start..start + rest.len()]);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uneven_chunks_stay_inside_budget() {
        let mut ring = Ring::default();
        assert_eq!(ring.0.capacity(), 0);
        for _ in 0..200 {
            ring.append(&[7; 101], 4096);
            assert!(ring.0.capacity() <= 4096);
        }
        assert_eq!(ring.0.len(), 4096);
    }

    #[test]
    fn wrap_resize_and_ranges() {
        let mut ring = Ring::default();
        let mut reference: Vec<u8> = vec![];
        for i in 0..300 {
            let data = vec![i as u8; i % 17];
            let limit = if i < 200 { 31 } else { i % 29 };
            reference.extend(&data);
            reference.drain(..reference.len().saturating_sub(limit));
            assert_eq!(ring.append(&data, limit), reference.len());
            for start in 0..=reference.len() {
                let mut out = vec![0; reference.len() - start];
                assert!(ring.read(start, &mut out));
                assert_eq!(out, reference[start..]);
            }
            assert!(!ring.read(usize::MAX, &mut [0]));
            assert!(!ring.read(reference.len(), &mut [0]));
        }
    }
}
