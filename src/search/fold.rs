//! Case folding for case-insensitive text search, the way ripgrep's `-i`
//! does it: Unicode **simple** case folding, one character to one
//! character.
//!
//! Two characters match case-insensitively when [`fold_char`] maps them to
//! the same character. That is `char::to_lowercase` (when it gives a
//! single character) plus the few characters whose fold is not their
//! lowercase: the micro sign `µ` is `μ`, the long s `ſ` is `s`, the final
//! sigma `ς` is `σ`, the Greek symbol forms (`ϐ ϑ ϕ ϖ ϰ ϱ ϵ`), the old
//! Cyrillic letter forms (U+1C80..U+1C88), three precomposed letters that
//! Unicode 14 made equivalent, and Cherokee, whose fold is its capital
//! letters. A test checks the table against regex-syntax for every
//! character. A character whose lowercase is several characters
//! (`İ`) folds to itself, so `ß` is never `ss` and `İ` is never `i`.
//!
//! The trigram index stores folded text and queries are folded the same
//! way, so a file is a candidate exactly when its folded text holds the
//! folded query. Only two non-ASCII characters fold to ASCII: `ſ` (to `s`)
//! and the Kelvin sign `K` (to `k`); [`ascii_fold_suffices`] says when the
//! byte-wise ASCII scan can skip them.

use std::borrow::Cow;

/// The case fold of `c`: equal for exactly the characters ripgrep's `-i`
/// treats as equal.
#[inline]
pub fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    // Fast-return ranges with zero simple case-folding mappings (covers
    // Latin-1 lowercase, Cyrillic lowercase, Arabic, Indic/Thai, punctuation,
    // CJK, Kana, and Hangul — heavily represented in `.po` translation files).
    // Verified exhaustively across all 1,114,112 Unicode scalar values by
    // `fold_char_matches_regex_simple_case_folding`.
    if matches!(
        c,
        '\u{00DF}'..='\u{00FF}'
            | '\u{0430}'..='\u{044F}'
            | '\u{0600}'..='\u{0FFF}'
            | '\u{2000}'..='\u{20FF}'
            | '\u{3000}'..='\u{A63F}'
            | '\u{AC00}'..='\u{FAFF}'
    ) {
        return c;
    }
    let mut lower = c.to_lowercase();
    let l = match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => return c,
    };
    match l {
        'µ' => 'μ',
        'ſ' => 's',
        'ς' => 'σ',
        '\u{345}' | '\u{1FBE}' => 'ι',
        'ϐ' => 'β',
        'ϑ' => 'θ',
        'ϕ' => 'φ',
        'ϖ' => 'π',
        'ϰ' => 'κ',
        'ϱ' => 'ρ',
        'ϵ' => 'ε',
        'ẛ' => 'ṡ',
        // Precomposed forms with the same fold (Unicode 14 and later).
        '\u{1FD3}' => '\u{390}',
        '\u{1FE3}' => '\u{3B0}',
        '\u{FB05}' => '\u{FB06}',
        '\u{1C80}' => 'в',
        '\u{1C81}' => 'д',
        '\u{1C82}' => 'о',
        '\u{1C83}' => 'с',
        '\u{1C84}' | '\u{1C85}' => 'т',
        '\u{1C86}' => 'ъ',
        '\u{1C87}' => 'ѣ',
        '\u{1C88}' => '\u{A64B}',
        // Cherokee folds to its capitals.
        '\u{AB70}'..='\u{ABBF}' => char::from_u32(l as u32 - 0xAB70 + 0x13A0).unwrap_or(l),
        '\u{13F8}'..='\u{13FD}' => char::from_u32(l as u32 - 8).unwrap_or(l),
        _ => l,
    }
}

/// Find the byte offset of the first ASCII uppercase (`A..=Z`) or non-ASCII
/// (`>= 0x80`) byte in `bytes`, or `bytes.len()` if all bytes are already
/// folded ASCII.
#[inline]
fn first_unfolded_byte(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support just verified.
            return unsafe { first_unfolded_byte_avx2(bytes) };
        }
    }
    bytes
        .iter()
        .position(|&b| b >= 0x80 || b.is_ascii_uppercase())
        .unwrap_or(bytes.len())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn first_unfolded_byte_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let v_a_bias = _mm256_set1_epi8((b'A').wrapping_add(0x80) as i8);
    let v_26_bias = _mm256_set1_epi8(26u8.wrapping_sub(0x80) as i8);
    let mut i = 0usize;
    while i + 32 <= len {
        let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
        let is_upper = _mm256_cmpgt_epi8(v_26_bias, _mm256_sub_epi8(v, v_a_bias));
        let bad = _mm256_or_si256(v, is_upper);
        let mask = _mm256_movemask_epi8(bad) as u32;
        if mask != 0 {
            return i + mask.trailing_zeros() as usize;
        }
        i += 32;
    }
    while i < len {
        let b = *ptr.add(i);
        if b >= 0x80 || b.is_ascii_uppercase() {
            return i;
        }
        i += 1;
    }
    len
}

/// Fold `s[start..]` into `out` (which already contains `s[..start]`).
/// Processes 32-byte ASCII runs directly with AVX2 on x86_64.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fold_tail_avx2(s: &str, mut i: usize, out: &mut Vec<u8>) {
    use std::arch::x86_64::*;
    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let v_a_bias = _mm256_set1_epi8((b'A').wrapping_add(0x80) as i8);
    let v_26_bias = _mm256_set1_epi8(26u8.wrapping_sub(0x80) as i8);
    let v_0x20 = _mm256_set1_epi8(0x20);
    let mut enc = [0u8; 4];

    while i < len {
        // Fast 32-byte ASCII run folding directly into `out`.
        while i + 32 <= len {
            let v = _mm256_loadu_si256(ptr.add(i) as *const __m256i);
            let hi_mask = _mm256_movemask_epi8(v) as u32;
            let is_upper = _mm256_cmpgt_epi8(v_26_bias, _mm256_sub_epi8(v, v_a_bias));
            let lowered = _mm256_or_si256(v, _mm256_and_si256(is_upper, v_0x20));
            if hi_mask == 0 {
                let old_len = out.len();
                out.reserve(32);
                _mm256_storeu_si256(out.as_mut_ptr().add(old_len) as *mut __m256i, lowered);
                out.set_len(old_len + 32);
                i += 32;
            } else {
                let ascii_prefix = hi_mask.trailing_zeros() as usize;
                if ascii_prefix > 0 {
                    let old_len = out.len();
                    out.reserve(32);
                    _mm256_storeu_si256(out.as_mut_ptr().add(old_len) as *mut __m256i, lowered);
                    out.set_len(old_len + ascii_prefix);
                    i += ascii_prefix;
                }
                break;
            }
        }
        // Handle remaining tail ASCII bytes (< 32) up to next non-ASCII byte or end.
        while i < len {
            let b = *ptr.add(i);
            if b >= 0x80 {
                break;
            }
            out.push(if b.is_ascii_uppercase() { b | 0x20 } else { b });
            i += 1;
        }
        // Fold consecutive non-ASCII characters until the next ASCII byte.
        while i < len && *ptr.add(i) >= 0x80 {
            let ch = s.get_unchecked(i..).chars().next().unwrap();
            let folded = fold_char(ch);
            if folded == ch {
                let clen = ch.len_utf8();
                out.extend_from_slice(bytes.get_unchecked(i..i + clen));
                i += clen;
            } else {
                out.extend_from_slice(folded.encode_utf8(&mut enc).as_bytes());
                i += ch.len_utf8();
            }
        }
    }
}

/// `s` with every character folded ([`fold_char`]); borrowed when it is
/// already folded ASCII.
pub fn fold_str(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    let first = first_unfolded_byte(bytes);
    if first == bytes.len() {
        return Cow::Borrowed(s);
    }

    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + 32);
    out.extend_from_slice(&bytes[..first]);

    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() - first >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support verified; `first` is on a valid UTF-8 boundary
            // because every byte in `bytes[..first]` is `< 0x80`.
            unsafe { fold_tail_avx2(s, first, &mut out) };
            // SAFETY: we only wrote valid ASCII bytes and UTF-8 sequences.
            return Cow::Owned(unsafe { String::from_utf8_unchecked(out) });
        }
    }

    let mut i = first;
    let len = bytes.len();
    let mut enc = [0u8; 4];
    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            out.push(if b.is_ascii_uppercase() { b | 0x20 } else { b });
            i += 1;
        } else {
            // SAFETY: `s` is valid UTF-8 and `i` is on a non-ASCII char boundary.
            let ch = unsafe { s.get_unchecked(i..) }.chars().next().unwrap();
            let folded = fold_char(ch);
            if folded == ch {
                let clen = ch.len_utf8();
                out.extend_from_slice(&bytes[i..i + clen]);
                i += clen;
            } else {
                out.extend_from_slice(folded.encode_utf8(&mut enc).as_bytes());
                i += ch.len_utf8();
            }
        }
    }
    // SAFETY: we only wrote valid ASCII bytes and `char::encode_utf8` outputs.
    Cow::Owned(unsafe { String::from_utf8_unchecked(out) })
}

/// Whether comparing ASCII bytes case-insensitively finds every match of
/// the folded `needle` in `haystack`: the needle is ASCII, and it has no
/// `s` or `k` or the haystack has no `ſ` or Kelvin sign.
#[inline]
pub fn ascii_fold_suffices(haystack: &str, needle: &str) -> bool {
    if !needle.is_ascii() {
        return false;
    }
    let nb = needle.as_bytes();
    let has_s = memchr::memchr(b's', nb).is_some();
    let has_k = memchr::memchr(b'k', nb).is_some();
    if !has_s && !has_k {
        return true;
    }
    if haystack.is_ascii() {
        return true;
    }
    (!has_s || memchr::memmem::find(haystack.as_bytes(), "ſ".as_bytes()).is_none())
        && (!has_k || memchr::memmem::find(haystack.as_bytes(), "\u{212A}".as_bytes()).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
    use std::collections::HashMap;

    /// fold_char agrees with regex-syntax's simple case folding (what
    /// ripgrep's -i uses) on every character: two characters fold alike
    /// exactly when they are in the same case-fold class.
    #[test]
    fn fold_char_matches_regex_simple_case_folding() {
        let chars = || (0u32..=0x10FFFF).filter_map(char::from_u32);
        let mut sizes: HashMap<char, usize> = HashMap::new();
        for c in chars() {
            *sizes.entry(fold_char(c)).or_default() += 1;
            // Folding folded text changes nothing (callers may fold twice).
            assert_eq!(fold_char(fold_char(c)), fold_char(c), "U+{:04X}", c as u32);
        }
        for c in chars() {
            let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            class.case_fold_simple();
            let mut n = 0;
            for r in class.ranges() {
                for m in (r.start() as u32..=r.end() as u32).filter_map(char::from_u32) {
                    n += 1;
                    assert_eq!(
                        fold_char(m),
                        fold_char(c),
                        "{c:?} (U+{:04X}) and {m:?} (U+{:04X}) are case variants",
                        c as u32,
                        m as u32
                    );
                }
            }
            // A character with no case variants in regex-syntax's tables
            // may have some in std's newer Unicode (U+A7CE); skip those.
            if n == 1 {
                continue;
            }
            assert_eq!(
                n,
                sizes[&fold_char(c)],
                "{c:?} (U+{:04X}) folds like characters that are not its case variants",
                c as u32
            );
        }
    }

    #[test]
    fn only_long_s_and_kelvin_fold_into_ascii() {
        let into_ascii: Vec<char> = (0x80u32..=0x10FFFF)
            .filter_map(char::from_u32)
            .filter(|&c| fold_char(c).is_ascii())
            .collect();
        assert_eq!(into_ascii, vec!['ſ', '\u{212A}']);
    }

    #[test]
    fn fold_str_examples() {
        assert_eq!(fold_str("abc"), Cow::Borrowed("abc"));
        assert_eq!(fold_str("ABC"), "abc");
        assert_eq!(fold_str("ΟΣ ὁδός"), "οσ ὁδόσ");
        assert_eq!(fold_str("ſ\u{212A}µ"), "skμ");
        assert_eq!(fold_str("Straße İ"), "straße İ");
        assert!(ascii_fold_suffices("plain", "s"));
        assert!(ascii_fold_suffices("café", "s"));
        assert!(!ascii_fold_suffices("ſ", "s"));
        assert!(!ascii_fold_suffices("\u{212A}", "k"));
        assert!(ascii_fold_suffices("ſ", "abc"));
        assert!(!ascii_fold_suffices("abc", "é"));
    }

    #[test]
    fn fold_str_mixed_utf8_avx2_boundaries() {
        let cases = [
            "a".repeat(100),
            format!("{}UPPER{}", "a".repeat(31), "b".repeat(40)),
            format!("{}UPPER{}", "a".repeat(32), "b".repeat(32)),
            format!(
                "msgid \"Hello WORLD {}\"\nmsgstr \"Привет МИР 你好世界 مرحبا Ⱥ ſ \u{212A} 🦀 {}\"\n",
                "X".repeat(35),
                "Z".repeat(40)
            ),
            "É".repeat(20) + &"AbCdEfGhIjKlMnOpQrStUvWxYz0123456789".repeat(3) + "Ωςµ",
        ];
        for s in &cases {
            let expected: String = s.chars().map(fold_char).collect();
            let got = fold_str(s);
            assert_eq!(got.as_ref(), expected, "mismatch for {s:?}");
            if *s == expected && s.is_ascii() {
                assert!(matches!(got, Cow::Borrowed(_)));
            }
        }
    }
}
