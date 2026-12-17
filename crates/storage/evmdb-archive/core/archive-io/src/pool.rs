use archive_primitives::{AlignedBuf, Error, PAGE_SIZE, Result};

/// Preallocated 4 KiB-aligned contiguous buffer pool suitable for `O_DIRECT` and
/// `IORING_REGISTER_BUFFERS`.
#[derive(Debug)]
pub struct AlignedPagePool {
    mem: AlignedBuf,
    slot_size: usize,
    slot_count: usize,
}

impl AlignedPagePool {
    pub fn new(slot_count: usize, slot_size: usize) -> Result<Self> {
        if slot_count == 0
            || slot_count > u16::MAX as usize + 1
            || slot_size == 0
            || !slot_size.is_multiple_of(PAGE_SIZE)
        {
            return Err(Error::InvalidConfig(
                "AlignedPagePool requires 1..=65536 slots and slot_size multiple of 4096",
            ));
        }
        let total = slot_count
            .checked_mul(slot_size)
            .ok_or(Error::InvalidConfig("AlignedPagePool size overflow"))?;
        let mem = AlignedBuf::new(total)?;
        Ok(Self {
            mem,
            slot_size,
            slot_count,
        })
    }

    #[inline]
    pub fn slot_count(&self) -> usize {
        self.slot_count
    }

    #[inline]
    pub fn slot_size(&self) -> usize {
        self.slot_size
    }

    #[inline]
    pub fn slot(&self, idx: u16) -> &[u8] {
        let i = idx as usize;
        assert!(i < self.slot_count, "buffer slot out of range");
        let start = i * self.slot_size;
        &self.mem.as_slice()[start..start + self.slot_size]
    }

    #[inline]
    pub fn slot_mut(&mut self, idx: u16) -> &mut [u8] {
        let i = idx as usize;
        assert!(i < self.slot_count, "buffer slot out of range");
        let start = i * self.slot_size;
        &mut self.mem.as_mut_slice()[start..start + self.slot_size]
    }

    #[inline]
    pub fn slot_ptr(&self, idx: u16) -> *const u8 {
        let i = idx as usize;
        assert!(i < self.slot_count);
        // SAFETY: start is strictly within self.mem allocation.
        unsafe { self.mem.as_ptr().add(i * self.slot_size) }
    }

    #[inline]
    pub fn slot_mut_ptr(&mut self, idx: u16) -> *mut u8 {
        let i = idx as usize;
        assert!(i < self.slot_count);
        // SAFETY: start is strictly within self.mem allocation.
        unsafe { self.mem.as_mut_ptr().add(i * self.slot_size) }
    }
}
