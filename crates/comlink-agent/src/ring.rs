//! Byte ring buffer indexed by absolute stream offset (DESIGN.md §5.1).

use std::collections::VecDeque;

#[derive(Debug)]
pub struct RingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    /// Absolute offset of `buf[0]`.
    start: u64,
}

impl RingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self::starting_at(capacity, 0)
    }

    /// An empty buffer whose first byte will have offset `start`.
    pub fn starting_at(capacity: usize, start: u64) -> Self {
        assert!(capacity > 0, "ring buffer capacity must be > 0");
        Self {
            buf: VecDeque::with_capacity(capacity.min(1 << 20)),
            capacity,
            start,
        }
    }

    /// Offset of the oldest byte still held.
    pub fn start(&self) -> u64 {
        self.start
    }

    /// Offset one past the newest byte (= total bytes ever pushed).
    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.len() >= self.capacity {
            let dropped = self.buf.len() + (data.len() - self.capacity);
            self.buf.clear();
            self.buf.extend(&data[data.len() - self.capacity..]);
            self.start += dropped as u64;
            return;
        }
        self.buf.extend(data);
        let excess = self.buf.len().saturating_sub(self.capacity);
        if excess > 0 {
            self.buf.drain(..excess);
            self.start += excess as u64;
        }
    }

    /// Bytes in `[offset, end)`, or `None` if `offset` is outside the
    /// retained range.
    pub fn read_from(&self, offset: u64) -> Option<Vec<u8>> {
        if offset < self.start || offset > self.end() {
            return None;
        }
        let skip = (offset - self.start) as usize;
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(self.buf.len() - skip);
        if skip < a.len() {
            out.extend_from_slice(&a[skip..]);
            out.extend_from_slice(b);
        } else {
            out.extend_from_slice(&b[skip - a.len()..]);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_under_capacity() {
        let mut r = RingBuffer::new(10);
        r.push(b"abc");
        r.push(b"def");
        assert_eq!(r.start(), 0);
        assert_eq!(r.end(), 6);
        assert_eq!(r.read_from(0).unwrap(), b"abcdef");
        assert_eq!(r.read_from(4).unwrap(), b"ef");
        assert_eq!(r.read_from(6).unwrap(), b"");
        assert_eq!(r.read_from(7), None);
    }

    #[test]
    fn drops_oldest_bytes() {
        let mut r = RingBuffer::new(4);
        r.push(b"abc");
        r.push(b"def");
        assert_eq!(r.start(), 2);
        assert_eq!(r.end(), 6);
        assert_eq!(r.read_from(1), None);
        assert_eq!(r.read_from(2).unwrap(), b"cdef");
    }

    #[test]
    fn push_larger_than_capacity() {
        let mut r = RingBuffer::new(4);
        r.push(b"xy");
        r.push(b"0123456789");
        assert_eq!(r.start(), 8);
        assert_eq!(r.end(), 12);
        assert_eq!(r.read_from(8).unwrap(), b"6789");
    }

    #[test]
    fn read_across_wraparound() {
        let mut r = RingBuffer::new(6);
        r.push(b"abcd");
        r.push(b"efgh"); // internal storage wraps
        assert_eq!(r.start(), 2);
        for off in 2..=8u64 {
            let want = &b"abcdefgh"[off as usize..];
            assert_eq!(r.read_from(off).unwrap(), want, "offset {off}");
        }
    }
}
