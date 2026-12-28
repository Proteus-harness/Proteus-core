pub(crate) const MIN_DOMINANT_WRITE_BYTES: usize = 64 * 1024;

/// Preserve ordinary amortized growth. A single very large JSON string can
/// instead fill a new Vec exactly, so even its closing quote doubles it.
pub(crate) struct JsonWireBuffer<const DOMINANT_SUFFIX_BYTES: usize = 4096>(Vec<u8>);

impl JsonWireBuffer {
    pub(crate) fn new() -> Self {
        Self::with_dominant_suffix_reserve()
    }

    // Dense escapes are emitted as many small writes. The writer only helps
    // when a long write dominates, so use a cheap sample before routing
    // large typed text through it. This never selects different wire bytes.
    pub(crate) fn may_help_with_text(text: &str) -> bool {
        if text.len() < MIN_DOMINANT_WRITE_BYTES {
            return false;
        }
        let middle = text.len() / 2;
        !text.as_bytes()[middle - 64..middle + 64]
            .iter()
            .any(|&b| b < b' ' || b == b'"' || b == b'\\')
    }
}

impl<const DOMINANT_SUFFIX_BYTES: usize> JsonWireBuffer<DOMINANT_SUFFIX_BYTES> {
    pub(crate) fn with_dominant_suffix_reserve() -> Self {
        Self(Vec::with_capacity(128))
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.0
    }

    pub(crate) fn into_line(mut self) -> Vec<u8> {
        // The delimiter is exactly one byte: never let it alone double a
        // full large allocation before the log write begins.
        self.0.reserve_exact(1);
        self.0.push(b'\n');
        self.0
    }
}

impl<const DOMINANT_SUFFIX_BYTES: usize> std::io::Write for JsonWireBuffer<DOMINANT_SUFFIX_BYTES> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    #[inline(always)]
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.len() >= MIN_DOMINANT_WRITE_BYTES && bytes.len() >= self.0.capacity() {
            // This write already has to grow the allocation. Leave modest
            // space for delimiters and trailing fields. Don't reserve exact
            // when a sequence of smaller writes needs geometric growth.
            #[cold]
            #[inline(never)]
            fn reserve(buffer: &mut Vec<u8>, len: usize, suffix: usize) {
                let _ = buffer.try_reserve_exact(len.saturating_add(suffix));
            }
            reserve(&mut self.0, bytes.len(), DOMINANT_SUFFIX_BYTES);
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
