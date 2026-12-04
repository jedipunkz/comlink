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
        assert!(capacity > 0, "ring buffer capacity must be > 0");
        Self {
            buf: VecDeque::with_capacity(capacity.min(1 << 20)),
            capacity,
            start: 0,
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
        Some(self.buf.range(skip..).copied().collect())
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
}
