//! Every byte scanner on buffers of every length up to 200, each its own
//! allocation of exactly that length.
//!
//! The scanners load 16, 32 or 128 bytes at a time through raw pointers. A
//! load that runs past the end still gives the right answer nearly always,
//! so it takes AddressSanitizer to notice it (workflow "Memory safety"),
//! and AddressSanitizer only when the buffer ends where its allocation
//! does: a file read into a `String` usually has spare room behind it, and
//! an off-by-one there went unnoticed by every other test. The answers are
//! compared with naive ones as well, so this is worth running without it.

use super::text::{
    contains_long_s_or_kelvin, count_newlines_fast, for_each_ascii_ci_line_hit_bytes,
    is_ascii_no_nul_fast,
};
use crate::index::lazy_file_store::is_ascii_fast;
use crate::index::trigram::extract_unique_trigrams_lowercase_vec;
use crate::search::fold::{fold_char, fold_str};
use crate::search::regex_search::RegexAnalysis;
use crate::utils::{inspect_file_bytes_fast, tree_sitter_safety_check};
use std::collections::BTreeSet;

const LONGEST: usize = 200;

/// `pattern` repeated to exactly `len` bytes, with nothing allocated past
/// them.
fn exact(pattern: &str, len: usize) -> Box<str> {
    let text: String = pattern.chars().cycle().take(len).collect();
    assert_eq!(text.len(), len, "ASCII patterns only");
    text.into_boxed_str()
}

/// Texts whose interesting bytes (upper case, newlines, match starts, near
/// misses) fall on every offset as the length grows.
const TEXTS: [&str; 6] = [
    "a",
    "abcdefghijklmnopqrstuvwxyz0123456789",
    "stem\n",
    "fn stem_x(ab) { [1, 2] }\r\n",
    "ABab_\nfn\n12:",
    "/usr/src/linux-6.11/a.b",
];

fn for_each_buffer(mut check: impl FnMut(&str)) {
    for text in TEXTS {
        for len in 0..=LONGEST {
            check(&exact(text, len));
            // The same with the last byte the one looked for.
            for last in ["\n", "A", "(", ":"] {
                if len > 0 {
                    let text = format!("{}{last}", exact(text, len - 1));
                    check(&text.into_boxed_str());
                }
            }
        }
    }
}

#[test]
fn whole_buffer_checks_read_no_further_than_the_buffer() {
    for_each_buffer(|s| {
        let b = s.as_bytes();
        assert_eq!(
            count_newlines_fast(b),
            b.iter().filter(|&&c| c == b'\n').count(),
            "{s:?}"
        );
        assert!(is_ascii_fast(b), "{s:?}");
        assert!(is_ascii_no_nul_fast(b), "{s:?}");
        assert!(!contains_long_s_or_kelvin(b), "{s:?}");
        // Compared with a reference in their own modules' tests.
        let _ = inspect_file_bytes_fast(b);
        #[cfg(unix)]
        let _ = crate::utils::is_clean_unix_path(b);
        let _ = tree_sitter_safety_check(s);
    });
}

#[test]
fn folding_and_trigrams_read_no_further_than_the_buffer() {
    for_each_buffer(|s| {
        let folded: String = s.chars().map(fold_char).collect();
        assert_eq!(fold_str(s), folded, "{s:?}");
        let got: BTreeSet<[u8; 3]> = extract_unique_trigrams_lowercase_vec(&[s])
            .iter()
            .map(|t| t.as_bytes())
            .collect();
        let want: BTreeSet<[u8; 3]> = folded
            .as_bytes()
            .windows(3)
            .map(|w| w.try_into().unwrap())
            .collect();
        assert_eq!(got, want, "{s:?}");
    });
}

/// The lines (from 0) of `s` that `re` matches.
fn plain(re: &regex::Regex, s: &str) -> Vec<usize> {
    s.lines()
        .enumerate()
        .filter(|(_, l)| re.is_match(l))
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn text_scanner_reads_no_further_than_the_buffer() {
    for needle in ["ab", "stem", "fn", "2:", "_x(", "yz0123456789ab"] {
        let re = regex::Regex::new(&format!("(?i){}", regex::escape(needle))).unwrap();
        for_each_buffer(|s| {
            let mut got = Vec::new();
            for_each_ascii_ci_line_hit_bytes(s.as_bytes(), needle, |h| {
                got.push(h.line_num);
                true
            })
            .expect("ASCII text needs no fallback");
            got.dedup();
            assert_eq!(got, plain(&re, s), "{needle:?} in {s:?}");
        });
    }
}

#[test]
fn chain_scanners_read_no_further_than_the_buffer() {
    for pattern in [
        r"[a-z]+\(",
        "[0-9]+:",
        r"[a-z]+_[a-z]+\(",
        "fn[a-z ]+",
        r"fn\s+\w+",
        "ab[a-z]{2,5}",
    ] {
        let re = regex::Regex::new(pattern).unwrap();
        let analysis = RegexAnalysis::analyze(pattern).unwrap();
        let path = analysis
            .fast_path
            .as_ref()
            .unwrap_or_else(|| panic!("{pattern:?} is not a chain"));
        for_each_buffer(|s| {
            let want = plain(&re, s);
            let by_line: Vec<usize> = s
                .lines()
                .enumerate()
                .filter(|(_, l)| path.is_match_str(l, &re))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(by_line, want, "{pattern:?} in {s:?}");
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2") {
                use crate::search::regex_search::FastRegexPath;
                let mut got = Vec::new();
                let mut on_hit = |h: super::text::LineHit<'_>| {
                    got.push(h.line_num);
                    true
                };
                // SAFETY: AVX2 checked above; the anchor lengths and
                // ranges are the ones each scanner is written for.
                let done = unsafe {
                    match path {
                        FastRegexPath::SuffixChain(c) if c.anchor_len == 1 => {
                            let (lo, span) = c.adj_range.expect("a range before the anchor");
                            super::text::for_each_suffix_chain_range_avx2(
                                s.as_bytes(),
                                c,
                                lo,
                                span,
                                &mut on_hit,
                            )
                        }
                        FastRegexPath::PrefixChain(c) if c.anchor_len == 2 => {
                            super::text::for_each_prefix_chain_2byte_avx2(
                                s.as_bytes(),
                                c,
                                &mut on_hit,
                            )
                        }
                        _ => return,
                    }
                };
                done.expect("ASCII text needs no fallback");
                got.dedup();
                assert_eq!(got, want, "{pattern:?} in {s:?}");
            }
        });
    }
}
