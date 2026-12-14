//! Plain-data tables in the persisted index, written as one block of
//! little-endian bytes each so a load copies them in one go.
//!
//! Format v15 changed the index's large integer tables (symbols, symbol
//! name dictionary, references, dependency edges) and every path from
//! element-by-element encoding to a byte block. Decoding them
//! one element at a time was about a sixth of an index load
//! (tokio + Django, callgrind); a block is a bounds check and a `memcpy`.
//!
//! Since format v16 the metadata codec (`index::meta`) writes each table
//! with [`to_le_bytes`] and reads it back with [`from_le_bytes`].

/// A type made only of `u32` words (or a `u8`), with no padding, for
/// which every bit pattern is a valid value. Its bytes on disk are its
/// words in little-endian order.
///
/// # Safety
/// Implementors must be `#[repr(C)]` (or a primitive / array of one) with
/// no padding, built only of `u32` fields if `WORD` is 4 or a single `u8`
/// if `WORD` is 1, and valid for any bit pattern.
pub unsafe trait Pod: Copy + 'static {
    /// Width of each word: 4 (`u32` words) or 1 (`u8`).
    const WORD: usize;
}

// SAFETY: primitives and arrays of them, valid for every bit pattern.
unsafe impl Pod for u8 {
    const WORD: usize = 1;
}
// SAFETY: as above.
unsafe impl Pod for u32 {
    const WORD: usize = 4;
}
// SAFETY: as above; arrays have no padding.
unsafe impl Pod for [u32; 2] {
    const WORD: usize = 4;
}

/// The bytes of `v` as written to disk.
pub(crate) fn to_le_bytes<T: Pod>(v: &[T]) -> std::borrow::Cow<'_, [u8]> {
    // SAFETY: `T: Pod` has no padding, so every byte is initialised.
    let raw =
        unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v)) };
    if cfg!(target_endian = "little") || T::WORD == 1 {
        std::borrow::Cow::Borrowed(raw)
    } else {
        let mut out = raw.to_vec();
        for w in out.as_chunks_mut::<4>().0 {
            w.reverse();
        }
        std::borrow::Cow::Owned(out)
    }
}

/// `bytes` as a `Vec<T>`, or `None` if its length is not a whole number
/// of `T`s.
pub(crate) fn from_le_bytes<T: Pod>(bytes: &[u8]) -> Option<Vec<T>> {
    let size = std::mem::size_of::<T>();
    if size == 0 || !bytes.len().is_multiple_of(size) {
        return None;
    }
    let n = bytes.len() / size;
    let mut v: Vec<T> = Vec::with_capacity(n);
    // SAFETY: the allocation holds `n * size == bytes.len()` bytes, the
    // regions cannot overlap, and any bit pattern is a valid `T` (`Pod`).
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), v.as_mut_ptr().cast::<u8>(), bytes.len());
        v.set_len(n);
    }
    if cfg!(target_endian = "big") && T::WORD == 4 {
        // SAFETY: as in `to_le_bytes`; the words are swapped in place.
        let raw =
            unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), bytes.len()) };
        for w in raw.as_chunks_mut::<4>().0 {
            w.reverse();
        }
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_ragged_blocks() {
        let words = [0, 1, u32::MAX, 0x0102_0304];
        let enc = to_le_bytes(&words);
        // Little-endian words on disk, whatever the host.
        assert_eq!(&enc[..4], &[0, 0, 0, 0]);
        assert_eq!(&enc[12..16], &[4, 3, 2, 1]);
        assert_eq!(from_le_bytes::<u32>(&enc).unwrap(), words);
        let pairs = [[1u32, 2], [u32::MAX, 0]];
        assert_eq!(
            from_le_bytes::<[u32; 2]>(&to_le_bytes(&pairs)).unwrap(),
            pairs
        );
        assert_eq!(
            from_le_bytes::<u8>(&to_le_bytes(&[9u8, 8, 7])).unwrap(),
            [9, 8, 7]
        );
        // A block that is not a whole number of words is refused.
        assert!(from_le_bytes::<u32>(&[1, 2, 3]).is_none());
        assert_eq!(from_le_bytes::<u32>(&[]), Some(vec![]));
    }
}
