use std::ptr::{self, NonNull};

use hya_native_v3_wire::{ffi, handles::HandleTable};

pub type Slabs = HandleTable<SlabAllocation>;

#[derive(Debug)]
pub struct SlabAllocation(
    NonNull<[u8]>,
    #[cfg(test)] pub(crate) Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
);

// SAFETY: ownership transfers between threads; only the sole owner accesses the data.
unsafe impl Send for SlabAllocation {}

impl SlabAllocation {
    pub fn new(data: Box<[u8]>) -> Self {
        Self(
            NonNull::from(Box::leak(data)),
            #[cfg(test)]
            None,
        )
    }
    pub fn ptr(&self) -> *mut u8 {
        self.0.as_ptr().cast::<u8>()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }
}

impl Drop for SlabAllocation {
    fn drop(&mut self) {
        // SAFETY: sole reclamation capability for the leaked boxed slice.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
        #[cfg(test)]
        if let Some(count) = &self.1 {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Allocate a zeroed host-owned slab and register it in `slabs`.
///
/// # Safety
/// `out_id` and `out_ptr` must be valid for writes when non-null.
pub unsafe fn alloc_slab(
    slabs: &Slabs,
    allocating: bool,
    size: usize,
    out_id: *mut ffi::Handle,
    out_ptr: *mut *mut u8,
) -> ffi::StatusCode {
    if out_id.is_null() || out_ptr.is_null() || size == 0 {
        return ffi::STATUS_INVALID_ARGUMENT;
    }
    if !allocating {
        return ffi::STATUS_UNAVAILABLE;
    }
    let mut data = Vec::new();
    if data.try_reserve_exact(size).is_err() {
        return ffi::STATUS_RESOURCE_EXHAUSTED;
    }
    data.resize(size, 0);
    let slab = SlabAllocation::new(data.into_boxed_slice());
    let ptr = slab.ptr();
    let Some(id) = slabs.insert(slab) else {
        return ffi::STATUS_RESOURCE_EXHAUSTED;
    };
    unsafe {
        out_id.write(id.handle_id);
        out_ptr.write(ptr);
    }
    ffi::STATUS_OK
}

/// An encoded message and its out-of-band attachments.
pub type Payload = hya_native_v3_wire::rpc::Encoded<Attachment>;

/// Attachment data owned by Rust after the FFI callback.
#[derive(Debug)]
pub enum Attachment {
    /// Bytes copied from a borrowed slice.
    Bytes {
        /// ABI media tag.
        media: u32,
        /// Owned copy.
        data: Vec<u8>,
    },
    /// Transferred host allocation. May be retained beyond completion.
    Slab(Slab),
}

impl hya_native_v3_wire::codec::CodecAttachment for Attachment {
    fn owned(media: u32, bytes: Vec<u8>) -> Self {
        Self::Slab(Slab::new(media, bytes.into_boxed_slice()))
    }
    fn borrowed(media: u32, data: Vec<u8>) -> Self {
        Self::Bytes { media, data }
    }
    fn media(&self) -> u32 {
        match self {
            Self::Bytes { media, .. } => *media,
            Self::Slab(s) => s.media(),
        }
    }
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Bytes { data, .. } => data,
            Self::Slab(s) => s.bytes(),
        }
    }
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Bytes { data, .. } => data,
            Self::Slab(s) => s.into_bytes(),
        }
    }
}

/// A transferred slab. Reading its range does not copy the backing buffer.
#[derive(Debug)]
pub struct Slab {
    pub(crate) media: u32,
    pub(crate) data: SlabAllocation,
    pub(crate) range: std::ops::Range<usize>,
}

impl Slab {
    /// Take the bytes, without a copy when the range covers the buffer.
    pub fn into_bytes(mut self) -> Vec<u8> {
        if self.range != (0..self.data.len()) {
            return self.bytes().to_vec();
        }
        // Leave the drop guard an empty allocation and transfer sole ownership
        // of the original boxed slice. A partial view never exposes its backing.
        let empty: Box<[u8]> = Box::default();
        let ptr = std::mem::replace(&mut self.data.0, NonNull::from(Box::leak(empty)));
        // SAFETY: SlabAllocation::new obtained this exact pointer from a Box,
        // and the allocation is no longer reachable through the guard.
        unsafe { Box::from_raw(ptr.as_ptr()) }.into_vec()
    }

    /// Put host-owned bytes in a transferable slab attachment.
    pub fn new(media: u32, data: Box<[u8]>) -> Self {
        let range = 0..data.len();
        Self {
            media,
            data: SlabAllocation::new(data),
            range,
        }
    }
    /// Restrict the visible bytes of this allocation without copying them.
    /// Offsets are relative to the current view, including after another restriction.
    pub fn into_range(mut self, range: std::ops::Range<usize>) -> Option<Self> {
        if range.start > range.end || range.end > self.range.len() {
            return None;
        }
        let start = self.range.start;
        self.range = (start + range.start)..(start + range.end);
        Some(self)
    }

    /// ABI media tag.
    pub fn media(&self) -> u32 {
        self.media
    }
    /// Valid range within the slab.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: exclusive ownership of the allocation and bounds checked on receipt.
        unsafe { &self.data.0.as_ref()[self.range.clone()] }
    }
}

impl AsRef<[u8]> for Slab {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

pub fn bytes(slice: &[u8]) -> ffi::Bytes {
    ffi::Bytes {
        ptr: slice.as_ptr(),
        len: slice.len(),
    }
}

pub const EMPTY: ffi::Bytes = ffi::Bytes {
    ptr: ptr::null(),
    len: 0,
};

/// Construct a shared slice from a raw FFI pointer and length.
///
/// # Safety
/// When `len > 0`, `ptr` must be valid for reads of `len` elements for `'a`.
pub unsafe fn slice<'a, T>(ptr: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if ptr.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

pub struct BorrowedPayload(pub ffi::Bytes, pub ffi::Attachments);
// SAFETY: request descriptors and their bytes are immutable while lent.
unsafe impl Send for BorrowedPayload {}

impl BorrowedPayload {
    /// Copy borrowed bytes and claim slab attachments into a `Payload`.
    ///
    /// # Safety
    /// Pointers inside the borrowed FFI structs must be valid for the call duration.
    pub unsafe fn receive(self, slabs: &Slabs) -> Option<Payload> {
        unsafe { receive(self.0, self.1, slabs) }
    }
}

/// Release any slab attachments described by `attachments`.
///
/// # Safety
/// `attachments.ptr` must be valid for `attachments.len` reads when non-zero.
pub unsafe fn discard(attachments: ffi::Attachments, slabs: &Slabs) {
    if let Some(descs) = unsafe { slice(attachments.ptr, attachments.len) } {
        for d in descs.iter().filter(|d| d.kind == ffi::ATTACHMENT_SLAB) {
            slabs.remove(d.slab_id);
        }
    }
}

/// Copy a message and claim any slab attachments from FFI descriptors.
///
/// # Safety
/// Pointers inside `message` and `attachments` must be valid for reads.
pub unsafe fn receive(
    message: ffi::Bytes,
    attachments: ffi::Attachments,
    slabs: &Slabs,
) -> Option<Payload> {
    let descs = unsafe { slice(attachments.ptr, attachments.len) }?;
    let mut valid = true;
    let attachments = descs
        .iter()
        .filter_map(|a| {
            let item = match a.kind {
                ffi::ATTACHMENT_BORROWED => {
                    unsafe { slice(a.bytes.ptr, a.bytes.len) }.map(|d| Attachment::Bytes {
                        media: a.media,
                        data: d.to_vec(),
                    })
                }
                ffi::ATTACHMENT_SLAB => slabs.remove(a.slab_id).and_then(|data| {
                    let start = (a.bytes.ptr as usize).checked_sub(data.ptr() as usize)?;
                    let end = start.checked_add(a.bytes.len)?;
                    (end <= data.len()).then_some(Attachment::Slab(Slab {
                        media: a.media,
                        data,
                        range: start..end,
                    }))
                }),
                _ => None,
            };
            valid &= item.is_some();
            item
        })
        .collect();
    let message = unsafe { slice(message.ptr, message.len) }?.to_vec();
    valid.then_some(Payload {
        message,
        attachments,
    })
}

pub struct EncodedPayload {
    message: Vec<u8>,
    borrowed: Vec<Vec<u8>>,
    descriptors: Vec<ffi::Attachment>,
}

// SAFETY: descriptors point into immutable buffers or the host slab table.
unsafe impl Send for EncodedPayload {}
unsafe impl Sync for EncodedPayload {}

impl EncodedPayload {
    pub fn new(payload: Payload, slabs: &Slabs) -> Result<Self, ffi::StatusCode> {
        let mut out = Self {
            message: payload.message,
            borrowed: Vec::new(),
            descriptors: Vec::with_capacity(payload.attachments.len()),
        };
        for a in payload.attachments {
            let desc = match a {
                Attachment::Bytes { media, data } => {
                    let b = bytes(&data);
                    out.borrowed.push(data);
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_BORROWED,
                        bytes: b,
                        slab_id: 0,
                        media,
                    }
                }
                Attachment::Slab(slab) => {
                    let b = ffi::Bytes {
                        ptr: slab.data.ptr().wrapping_add(slab.range.start),
                        len: slab.range.len(),
                    };
                    let Some(id) = slabs.insert(slab.data) else {
                        for d in out
                            .descriptors
                            .iter()
                            .filter(|d| d.kind == ffi::ATTACHMENT_SLAB)
                        {
                            slabs.remove(d.slab_id);
                        }
                        return Err(ffi::STATUS_RESOURCE_EXHAUSTED);
                    };
                    ffi::Attachment {
                        kind: ffi::ATTACHMENT_SLAB,
                        bytes: b,
                        slab_id: id.handle_id,
                        media: slab.media,
                    }
                }
            };
            out.descriptors.push(desc);
        }
        Ok(out)
    }
    pub fn message(&self) -> ffi::Bytes {
        bytes(&self.message)
    }
    pub fn attachments(&self) -> ffi::Attachments {
        ffi::Attachments {
            ptr: self.descriptors.as_ptr(),
            len: self.descriptors.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Slab;

    #[test]
    fn taking_a_slab_moves_the_whole_allocation_but_only_exposes_its_range() {
        let whole = Slab::new(7, vec![1; 256 * 1024].into_boxed_slice());
        let address = whole.bytes().as_ptr();
        let bytes = whole.into_bytes();
        assert_eq!(bytes.as_ptr(), address);
        assert_eq!(bytes.len(), 256 * 1024);
        let part = Slab::new(7, Box::new([0, 1, 2, 3])).into_range(1..3);
        assert_eq!(part.map(Slab::into_bytes), Some(vec![1, 2]));
    }

    #[test]
    fn slab_subranges_are_relative_checked_and_share_the_allocation() {
        let new = || Slab::new(7, Box::new([0, 1, 2, 3]));
        let slab = new();
        let address = slab.bytes()[2..].as_ptr();
        let Some(view) = slab.into_range(1..4).and_then(|s| s.into_range(1..2)) else {
            panic!("valid nested range");
        };
        assert_eq!(view.bytes(), &[2]);
        assert_eq!(view.media(), 7);
        assert_eq!(view.bytes().as_ptr(), address);
        assert!(view.into_range(0..2).is_none());
        assert!(new().into_range(4..4).is_some_and(|s| s.bytes().is_empty()));
        assert!(new().into_range(0..usize::MAX).is_none());
        let bounds = std::ops::Range { start: 2, end: 1 };
        assert!(new().into_range(bounds).is_none());
    }
}
