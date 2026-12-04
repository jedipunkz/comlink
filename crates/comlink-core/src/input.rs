/// Bounded buffer for input typed while disconnected (DESIGN.md §5.5).
#[derive(Debug)]
pub struct PendingInput {
    buf: Vec<u8>,
    cap: usize,
}

impl PendingInput {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
        }
    }

    /// Appends `bytes` if they fit entirely; returns `false` (and keeps the
    /// buffer unchanged) otherwise.
    pub fn push(&mut self, bytes: &[u8]) -> bool {
        if self.buf.len() + bytes.len() > self.cap {
            return false;
        }
        self.buf.extend_from_slice(bytes);
        true
    }

    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overflow_atomically() {
        let mut p = PendingInput::new(4);
        assert!(p.push(b"ab"));
        assert!(!p.push(b"cde"));
        assert!(p.push(b"cd"));
        assert_eq!(p.take(), b"abcd");
        assert!(p.is_empty());
    }
}
