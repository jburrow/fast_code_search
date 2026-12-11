//! Plain-data tables in the persisted index, written as one block of
//! little-endian bytes each so a load copies them in one go.
//!
//! Format v15 changed the index's large integer tables (symbols, symbol
//! name dictionary, references, dependency edges) and every path from
//! bincode's element-by-element encoding to a byte block. Decoding them
//! one element at a time was about a sixth of an index load
//! (tokio + Django, callgrind); a block is a bounds check and a `memcpy`.
//!
//! Use with `#[serde(with = "crate::index::pod::vec")]` on a `Vec<T>` of
//! a [`Pod`] type, or `pod::nested` on a `Vec<Vec<T>>`.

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
fn to_le_bytes<T: Pod>(v: &[T]) -> std::borrow::Cow<'_, [u8]> {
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
fn from_le_bytes<T: Pod>(bytes: &[u8]) -> Option<Vec<T>> {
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

struct BytesVisitor<T>(std::marker::PhantomData<T>);

impl<'de, T: Pod> serde::de::Visitor<'de> for BytesVisitor<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "a byte block of {}-byte values",
            std::mem::size_of::<T>()
        )
    }

    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<T>, E> {
        from_le_bytes(v).ok_or_else(|| E::invalid_length(v.len(), &self))
    }

    fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Vec<T>, E> {
        self.visit_bytes(v)
    }

    fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Vec<T>, E> {
        self.visit_bytes(&v)
    }
}

/// `#[serde(with = "...")]` for a `Vec<T>` of a [`Pod`] type.
pub mod vec {
    use super::*;

    pub fn serialize<S: serde::Serializer, T: Pod>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&to_le_bytes(v))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>, T: Pod>(d: D) -> Result<Vec<T>, D::Error> {
        d.deserialize_bytes(BytesVisitor(std::marker::PhantomData))
    }
}

/// `#[serde(with = "...")]` for a `Vec<Vec<T>>` of a [`Pod`] type: the
/// outer list as usual, each inner list as one byte block.
pub mod nested {
    use super::*;
    use serde::ser::SerializeSeq;

    struct Block<'a, T>(&'a [T]);

    impl<T: Pod> serde::Serialize for Block<'_, T> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            s.serialize_bytes(&to_le_bytes(self.0))
        }
    }

    struct Owned<T>(Vec<T>);

    impl<'de, T: Pod> serde::Deserialize<'de> for Owned<T> {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_bytes(BytesVisitor(std::marker::PhantomData))
                .map(Owned)
        }
    }

    pub fn serialize<S: serde::Serializer, T: Pod>(v: &[Vec<T>], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(v.len()))?;
        for inner in v {
            seq.serialize_element(&Block(inner))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>, T: Pod>(
        d: D,
    ) -> Result<Vec<Vec<T>>, D::Error> {
        let blocks: Vec<Owned<T>> = serde::Deserialize::deserialize(d)?;
        Ok(blocks.into_iter().map(|b| b.0).collect())
    }
}

/// `#[serde(with = "...")]` for a `Vec<(u32, u32)>`: one block of pairs.
pub mod pairs {
    use super::*;

    pub fn serialize<S: serde::Serializer>(v: &[(u32, u32)], s: S) -> Result<S::Ok, S::Error> {
        let flat: Vec<[u32; 2]> = v.iter().map(|&(a, b)| [a, b]).collect();
        s.serialize_bytes(&to_le_bytes(&flat))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<(u32, u32)>, D::Error> {
        let flat: Vec<[u32; 2]> = d.deserialize_bytes(BytesVisitor(std::marker::PhantomData))?;
        Ok(flat.into_iter().map(|[a, b]| (a, b)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bincode::Options;

    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct T {
        #[serde(with = "vec")]
        words: Vec<u32>,
        #[serde(with = "vec")]
        bytes: Vec<u8>,
        #[serde(with = "nested")]
        nested: Vec<Vec<u32>>,
        #[serde(with = "pairs")]
        pairs: Vec<(u32, u32)>,
        after: u64,
    }

    #[test]
    fn round_trips_and_rejects_ragged_blocks() {
        let opts = bincode::options().with_fixint_encoding();
        let t = T {
            words: vec![0, 1, u32::MAX, 0x0102_0304],
            bytes: vec![9, 8, 7],
            nested: vec![vec![], vec![5], vec![6, 7]],
            pairs: vec![(1, 2), (u32::MAX, 0)],
            after: 42,
        };
        let enc = opts.serialize(&t).unwrap();
        // Little-endian words on disk, whatever the host.
        assert_eq!(&enc[8..12], &[0, 0, 0, 0]);
        assert_eq!(&enc[20..24], &[4, 3, 2, 1]);
        let back: T = opts.deserialize(&enc).unwrap();
        assert_eq!(back, t);
        // A block that is not a whole number of words is refused.
        assert!(from_le_bytes::<u32>(&[1, 2, 3]).is_none());
        assert_eq!(from_le_bytes::<u32>(&[]), Some(vec![]));
    }
}
