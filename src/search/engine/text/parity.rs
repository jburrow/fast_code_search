//! The hand-written text matching against plain versions of the same thing.
//!
//! Each function here is written for speed (a word or a vector at a time, a
//! cursor instead of a search, a score cut short), so a slip shows only at
//! one length, offset or order of calls. These tests make up inputs around
//! those edges and compare with the few lines that say what the answer is.
//! The monthly mutation run (workflow "Mutants") checks that they notice a
//! change anywhere in `text.rs` outside the AVX2 functions.

use super::*;
use crate::search::fold::fold_str;
use crate::symbols::store::SymbolStore;
use crate::symbols::{Symbol, SymbolType};
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};

fn text(rng: &mut StdRng, pieces: &[&str], most: usize) -> String {
    (0..rng.random_range(0..=most))
        .map(|_| *pieces.choose(rng).unwrap())
        .collect()
}

/// Where `needle` (lower case ASCII) first occurs from `from` on.
fn plain_find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    (from..(hay.len() + 1).saturating_sub(needle.len()))
        .find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

/// Bytes that differ from a letter or `_` only in the bit that case folding
/// sets, or that make a word-at-a-time subtraction borrow (0 and 1).
const NEAR: &[u8] = b"aabbccABC_\x7f`@[{!\x01\0 \x81";

#[test]
fn needle_search_agrees_with_a_plain_one_at_every_length() {
    let mut rng = StdRng::seed_from_u64(1);
    let needles: [&[u8]; 16] = [
        b"a",
        b"_",
        b"!",
        b"ab",
        b"a_",
        b"_!",
        b"abc",
        b"b_a",
        b"_!`",
        b"abca",
        b"a_b!",
        b"abcabc_",
        b"abcabcab",
        b"cabcabcab",
        b"abc_abc_abc",
        b"abcabcabcabcabcabcab",
    ];
    let mut found = 0;
    for needle in needles {
        let matcher = AsciiCiNeedle::new(needle);
        let pair = (needle.len() >= 2).then(|| select_rare_pair(needle));
        for len in 0..72 {
            for round in 0..24 {
                let mut hay: Vec<u8> = (0..len).map(|_| *NEAR.choose(&mut rng).unwrap()).collect();
                // Random text seldom holds the longer needles: plant one,
                // often at the very end, and spoil a byte in half of them.
                if round % 3 != 0 && len >= needle.len() {
                    let last = len - needle.len();
                    let at = if round % 3 == 1 {
                        last
                    } else {
                        rng.random_range(0..=last)
                    };
                    hay[at..at + needle.len()].copy_from_slice(needle);
                    if rng.random_bool(0.5) {
                        hay[at..at + needle.len()].make_ascii_uppercase();
                    }
                    if rng.random_bool(0.3) {
                        hay[at + rng.random_range(0..needle.len())] ^= 0x40;
                    }
                }
                let what = || format!("{needle:?} in {hay:?}");
                let want = plain_find(&hay, 0, needle);
                found += usize::from(want.is_some());
                assert_eq!(matcher.contains_bytes(&hay), want.is_some(), "{}", what());
                let start = rng.random_range(0..=len + 1);
                for start in [0, start] {
                    let want = plain_find(&hay, start, needle);
                    assert_eq!(
                        find_ascii_ci_from(&hay, start, needle, pair),
                        want,
                        "{}",
                        what()
                    );
                    if let Some((p1, p2)) = pair.filter(|_| start + needle.len() <= len) {
                        // The versions for machines without AVX2.
                        let fold = |b: u8| if b.is_ascii_lowercase() { 0x20 } else { 0 };
                        let (b1, b2) = (needle[p1], needle[p2]);
                        let got = find_ascii_ci_scalar(
                            &hay,
                            start,
                            needle,
                            p1,
                            b1,
                            fold(b1),
                            p2,
                            b2,
                            fold(b2),
                        );
                        assert_eq!(got, want, "scalar: {}", what());
                        #[cfg(target_arch = "x86_64")]
                        {
                            // SAFETY: SSE2 is part of x86_64, and the needle
                            // fits after `start`.
                            let got = unsafe {
                                find_ascii_ci_sse2(
                                    &hay,
                                    start,
                                    needle,
                                    p1,
                                    b1,
                                    fold(b1),
                                    p2,
                                    b2,
                                    fold(b2),
                                )
                            };
                            assert_eq!(got, want, "SSE2: {}", what());
                        }
                    }
                }
                for exact in [needle, &needle.to_ascii_uppercase()] {
                    let want = hay.windows(exact.len()).any(|w| w == exact);
                    assert_eq!(contains_bytes_fast(&hay, exact), want, "{}", what());
                }
            }
        }
        assert!(contains_bytes_fast(needle, b""));
        assert_eq!(find_ascii_ci_from(needle, 0, b"", None), None);
    }
    assert!(found > 5_000, "{found} matches");
}

#[test]
fn the_two_rarest_bytes_are_searched_for() {
    // Commonest first, as the prefilter sees them; the rest are rarer.
    let order = b" etaoinsrhldc_umfpgwybvkxjqz";
    for pair in order.windows(2) {
        assert!(byte_rarity(pair[0]) > byte_rarity(pair[1]), "{pair:?}");
    }
    for same in [&b"\n\r\t"[..], b"_.,()", b"0#A~\x80"] {
        assert!(same.iter().all(|&b| byte_rarity(b) == byte_rarity(same[0])));
    }
    assert!(byte_rarity(b'\n') > byte_rarity(b'e'));
    assert!(byte_rarity(b'0') < byte_rarity(b'z'));

    let mut rng = StdRng::seed_from_u64(2);
    for _ in 0..2_000 {
        let needle: Vec<u8> = (0..rng.random_range(2..9))
            .map(|_| *order.choose(&mut rng).unwrap())
            .collect();
        let (a, b) = select_rare_pair(&needle);
        assert!(a < b, "{needle:?}: {a}, {b}");
        let mut all: Vec<u8> = needle.iter().map(|&b| byte_rarity(b)).collect();
        all.sort_unstable();
        let mut got = [byte_rarity(needle[a]), byte_rarity(needle[b])];
        got.sort_unstable();
        assert_eq!(got, all[..2], "{needle:?}: {a}, {b}");
    }
}

#[test]
fn ascii_check_sees_a_bad_byte_anywhere() {
    for len in 0..70 {
        let good = vec![b'~'; len];
        assert!(is_ascii_no_nul_swar(&good) && is_ascii_no_nul_fast(&good));
        let ones = vec![1u8; len];
        assert!(is_ascii_no_nul_swar(&ones) && is_ascii_no_nul_fast(&ones));
        assert!(is_ascii_no_nul_swar(&vec![0x7f; len]));
        for at in 0..len {
            for bad in [0u8, 0x80, 0xff] {
                let mut bytes = good.clone();
                bytes[at] = bad;
                assert!(!is_ascii_no_nul_swar(&bytes), "{bad} at {at} of {len}");
                assert!(!is_ascii_no_nul_fast(&bytes), "{bad} at {at} of {len}");
            }
        }
    }
    assert_eq!(validate_line_utf8(b"ab"), Some(("ab", true)));
    assert_eq!(validate_line_utf8("aé".as_bytes()), Some(("aé", false)));
    assert_eq!(validate_line_utf8("é\0".as_bytes()), None);
    assert_eq!(validate_line_utf8(b"a\0"), None);
    assert_eq!(validate_line_utf8(b"a\xe9"), None);
    assert!(contains_long_s_or_kelvin("aſ".as_bytes()));
    assert!(contains_long_s_or_kelvin("\u{212A}a".as_bytes()));
    assert!(!contains_long_s_or_kelvin("ské".as_bytes()));
}

#[test]
fn trimming_agrees_with_the_standard_library() {
    let mut rng = StdRng::seed_from_u64(3);
    for _ in 0..20_000 {
        let mut s = " ".repeat(rng.random_range(0..20));
        s += &text(
            &mut rng,
            &[
                " ", " ", "\t", "\r", "\u{b}", "\u{a0}", "\0", "\x7f", "a", "!",
            ],
            4,
        );
        assert_eq!(trim_start_ascii_fast(&s), s.trim_start(), "{s:?}");
    }
}

/// A match on a line, as every scanner reports it.
type Hit = (usize, String, usize, usize);

fn as_tuple(h: LineHit<'_>) -> Hit {
    (h.line_num, h.line.to_string(), h.start, h.end)
}

/// The first qualifying match on each line, looked for at every character.
fn plain_hits(content: &str, needle: &str, opts: SearchOptions) -> Vec<Hit> {
    let is_word = |c: Option<char>| c.is_some_and(regex_syntax::is_word_character);
    let folded = fold_str(needle);
    let mut out = Vec::new();
    for (n, line) in content.lines().enumerate() {
        for (s, _) in line.char_indices() {
            let mut chars = line[s..].chars();
            let taken: String = chars.by_ref().take(needle.chars().count()).collect();
            let same = if opts.case_sensitive {
                taken == needle
            } else {
                fold_str(&taken) == folded
            };
            let bounded = !is_word(line[..s].chars().next_back()) && !is_word(chars.next());
            if same && (bounded || !opts.whole_word) {
                out.push((n, line.to_string(), s, s + taken.len()));
                break;
            }
        }
    }
    out
}

#[test]
fn line_scanners_agree_with_a_plain_one() {
    const PIECES: &[&str] = &[
        "ab",
        "AB",
        "aB",
        "a",
        "aba",
        "_",
        " ",
        "(",
        "7",
        "é",
        "s",
        "S",
        "ſ",
        "k",
        "\u{212A}",
        "\n",
        "\n",
        "\r\n",
        "\r",
        "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "\u{301}",
        "€",
    ];
    let mut rng = StdRng::seed_from_u64(4);
    let mut found = 0;
    for _ in 0..12_000 {
        let ascii = rng.random_bool(0.5);
        let pieces: Vec<&str> = PIECES
            .iter()
            .copied()
            .filter(|p| !ascii || p.is_ascii())
            .collect();
        let mut content = text(&mut rng, &pieces, 30);
        // A `\r` that ends the file ends its last line, as in fcs (see the
        // book's matching page); `lines` leaves it on.
        while content.ends_with('\r') {
            content.pop();
        }
        let needle = *[
            "ab", "a", "aba", "s", "ks", "(", "_a", "b(", "é", "Ab", "ababab",
        ]
        .choose(&mut rng)
        .unwrap();
        let lower = fold_str(needle).into_owned();
        let plain = |case_sensitive, whole_word| {
            plain_hits(
                &content,
                needle,
                SearchOptions {
                    case_sensitive,
                    whole_word,
                },
            )
        };
        let what = || format!("{needle:?} in {content:?}");
        for case_sensitive in [false, true] {
            for whole_word in [false, true] {
                let opts = SearchOptions {
                    case_sensitive,
                    whole_word,
                };
                let got: Vec<Hit> = line_hits(&content, needle, &lower, opts)
                    .into_iter()
                    .map(as_tuple)
                    .collect();
                let want = plain(case_sensitive, whole_word);
                found += want.len();
                assert_eq!(got, want, "{opts:?} {}", what());
                // The same on one line, as a file name is matched.
                let name = content.lines().next().unwrap_or("");
                let set = TermSet {
                    term: (needle.to_string(), lower.clone()),
                    opts,
                };
                assert_eq!(
                    set.matches_file_name(name),
                    // Only the first match in a name is looked at.
                    plain_hits(
                        name,
                        needle,
                        SearchOptions {
                            case_sensitive,
                            whole_word: false
                        }
                    )
                    .first()
                    .is_some_and(|&(_, _, s, e)| !whole_word || is_whole_word(name, s, e)),
                    "{opts:?} {needle:?} in the name {name:?}"
                );
            }
        }
        for line in content.lines() {
            let want = plain_hits(line, needle, SearchOptions::default());
            let want = want.first().map(|&(_, _, s, e)| (s, e));
            assert_eq!(
                find_match_position_case_insensitive(line, &lower),
                want,
                "{}",
                what()
            );
            assert_eq!(
                contains_case_insensitive(line, &lower),
                want.is_some(),
                "{}",
                what()
            );
        }
        if !needle.is_ascii() {
            continue;
        }
        // `ſ` folds to `s` and the Kelvin sign to `k`: the byte scanner hands
        // text with either back when the needle has one of those letters.
        let hands_back = lower.contains(['s', 'k']) && content.contains(['ſ', '\u{212A}']);
        if hands_back {
            let done = for_each_ascii_ci_line_hit_bytes(content.as_bytes(), &lower, |_| true);
            assert_eq!(done, None, "{}", what());
            continue;
        }
        let want = plain(false, false);
        // Stopping after any number of hits gives the first ones.
        for stop in [usize::MAX, 1, 2] {
            let first = &want[..want.len().min(stop)];
            let mut got = Vec::new();
            for_each_ascii_ci_line_hit(&content, &lower, |h| {
                got.push(as_tuple(h));
                got.len() < stop
            });
            assert_eq!(got, first, "{}", what());
            got.clear();
            let done = for_each_ascii_ci_line_hit_bytes(content.as_bytes(), &lower, |h| {
                got.push(as_tuple(h));
                got.len() < stop
            });
            assert_eq!(done, Some(()), "{}", what());
            assert_eq!(got, first, "bytes: {}", what());
        }
    }
    assert!(found > 15_000, "{found} hits");
    assert!(line_hits("ab", "", "", SearchOptions::default()).is_empty());
    assert_eq!(find_match_position_case_insensitive("ab", ""), Some((0, 0)));
    assert_eq!(unicode_ci_find("ab", ""), Some((0, 0)));
    assert!(contains_case_insensitive("", ""));
}

/// A needle with a line break in it is reported on the line where it starts,
/// with the range cut at that line's end.
#[test]
fn a_needle_over_a_line_break_is_found_where_it_starts() {
    for (content, needle, want) in [
        ("\nab", "\nab", (0, "", 0, 0)),
        ("x\n\nab", "\nab", (1, "", 0, 0)),
        ("x\ny\nab", "\nab", (1, "y", 1, 1)),
        ("\n", "\n", (0, "", 0, 0)),
        ("ab\n", "\n", (0, "ab", 2, 2)),
        ("x\nya\nb", "a\nb", (1, "ya", 1, 2)),
    ] {
        let want = vec![(want.0, want.1.to_string(), want.2, want.3)];
        for case_sensitive in [false, true] {
            let opts = SearchOptions {
                case_sensitive,
                whole_word: false,
            };
            let got = line_hits(content, needle, needle, opts);
            let got: Vec<Hit> = got.into_iter().map(as_tuple).collect();
            assert_eq!(got, want, "{needle:?} in {content:?}, {opts:?}");
        }
        let mut got = Vec::new();
        for_each_ascii_ci_line_hit(content, needle, |h| {
            got.push(as_tuple(h));
            true
        });
        assert_eq!(got, want, "{needle:?} in {content:?}");
        got.clear();
        for_each_ascii_ci_line_hit_bytes(content.as_bytes(), needle, |h| {
            got.push(as_tuple(h));
            true
        });
        assert_eq!(got, want, "bytes: {needle:?} in {content:?}");
    }
}

#[test]
fn a_long_line_is_cut_around_the_match() {
    let mut rng = StdRng::seed_from_u64(5);
    let mut cut = 0;
    for _ in 0..4_000 {
        // Below, at and above the limit of 500 bytes.
        let line: String = if rng.random_bool(0.3) {
            "a".repeat(rng.random_range(495..506))
        } else {
            (0..rng.random_range(100..600))
                .map(|_| *['a', 'é', '€', '😀'].choose(&mut rng).unwrap())
                .collect()
        };
        let bound = |rng: &mut StdRng, lo: usize, hi: usize| {
            (lo..=hi)
                .filter(|&i| line.is_char_boundary(i))
                .nth(rng.random_range(0..=(hi - lo) / 5))
        };
        let start = rng.random_range(0..line.len());
        let Some(start) = bound(&mut rng, start, line.len()) else {
            continue;
        };
        let Some(end) = bound(&mut rng, start, (start + 40).min(line.len())) else {
            continue;
        };
        let mut dst = String::from("kept ");
        let (at, len, s, e, was_cut) = truncate_around_match_into(&mut dst, &line, start, end);
        assert_eq!(at, 5);
        assert!(dst.starts_with("kept "));
        let shown = &dst[at as usize..];
        assert_eq!(shown.len(), len as usize);
        assert_eq!(was_cut, line.len() > MAX_CONTENT_LENGTH);
        assert_eq!(&shown[s..e], &line[start..end]);
        if !was_cut {
            assert_eq!(shown, line);
            continue;
        }
        cut += 1;
        // 200 bytes each side, more where that falls inside a character.
        let from = (0..=start.saturating_sub(200))
            .rev()
            .find(|&i| line.is_char_boundary(i));
        let to = (end + 200..line.len()).find(|&i| line.is_char_boundary(i));
        let (from, to) = (from.unwrap(), to.unwrap_or(line.len()));
        let dots = |is: bool| if is { "…" } else { "" };
        let want = format!(
            "{}{}{}",
            dots(from > 0),
            &line[from..to],
            dots(to < line.len())
        );
        assert_eq!(shown, want);
    }
    assert!(cut > 1_000, "{cut} lines cut");
    for (i, word) in [
        (0, true),
        (1, true),
        (2, true),
        (3, false),
        (4, true),
        (9, false),
    ] {
        assert_eq!(is_word_char_at("a_7-é".as_bytes(), i), word, "{i}");
    }
    assert_eq!(char_column("aéb", 3), 2);
    assert_eq!(char_column("abc", 2), 2);
    assert_eq!(char_column("abc", 9), 3);
    assert_eq!(find_char_boundary_floor("é", 9), 2);
    assert_eq!(find_char_boundary_ceil("é", 9), 2);
}

fn symbol(name: &str, symbol_type: SymbolType, line: usize, column: usize, def: bool) -> Symbol {
    Symbol {
        name: name.to_string(),
        symbol_type,
        line,
        column,
        is_definition: def,
        container: None,
        span: None,
    }
}

#[test]
fn symbols_of_a_line_are_found_in_any_order() {
    let mut rng = StdRng::seed_from_u64(6);
    for _ in 0..600 {
        let mut store = SymbolStore::with_slots(1);
        let mut line = 0;
        let mut symbols = Vec::new();
        for _ in 0..rng.random_range(0..40) {
            line += *[0, 0, 1, 1, 2, 9].choose(&mut rng).unwrap();
            symbols.push(symbol("f", SymbolType::Function, line, symbols.len(), true));
        }
        store.set(0, symbols);
        let all = store.of(0).packed();
        let mut maps = SymbolLineMaps::build(store.of(0));
        let mut at = 0;
        for _ in 0..60 {
            // Mostly on through the file, as hits come; sometimes back.
            at = if rng.random_bool(0.8) {
                at + *[0, 1, 1, 2, 5, 30].choose(&mut rng).unwrap()
            } else {
                rng.random_range(0..=line + 2)
            };
            let want: Vec<_> = all.iter().filter(|s| s.line as usize == at).collect();
            let got: Vec<_> = maps.line_slice(at).iter().collect();
            let columns = |v: &[&crate::symbols::store::PackedSymbol]| -> Vec<u32> {
                v.iter().map(|s| s.column()).collect()
            };
            assert_eq!(columns(&got), columns(&want), "line {at}");
        }
    }
}

#[test]
fn a_definition_counts_while_its_name_is_on_the_line() {
    use SymbolType::{FileName, Function};
    let check = |symbols: Vec<Symbol>, line: &str| {
        let mut store = SymbolStore::with_slots(1);
        store.set(0, symbols);
        let mut maps = SymbolLineMaps::build(store.of(0));
        let slice = maps.line_slice(0);
        let mut names = Vec::new();
        let any = maps.any_name_in_slice(slice, |n| {
            names.push(n.to_string());
            n == "run"
        });
        (maps.is_definition_in_slice(slice, line), any)
    };
    let run = |def| symbol("run", Function, 0, 3, def);
    assert_eq!(check(vec![run(true)], "fn run()"), (true, true));
    // Moved along the line since it was indexed, then gone.
    assert_eq!(check(vec![run(true)], "pub fn run()"), (true, true));
    assert_eq!(check(vec![run(true)], "fn walk()"), (false, true));
    assert_eq!(check(vec![run(false)], "fn run()"), (false, true));
    // A file's own name is not a symbol on its first line.
    let file = || symbol("run", FileName, 0, 0, true);
    assert_eq!(check(vec![file()], "run"), (false, false));
    assert_eq!(
        check(vec![file(), symbol("x", Function, 0, 3, false)], "run x"),
        (false, false)
    );
    assert_eq!(
        check(vec![file(), symbol("x", Function, 0, 3, true)], "run"),
        (false, false)
    );
    assert_eq!(check(vec![], "run"), (false, false));

    assert!(line_has_symbol_at_col(b"ab", b"ab", 0));
    assert!(line_has_symbol_at_col(b"xab", b"ab", 1));
    assert!(line_has_symbol_at_col(b"xab", b"ab", 9));
    assert!(line_has_symbol_at_col(b"ab", b"ab", usize::MAX));
    assert!(!line_has_symbol_at_col(b"xa", b"ab", 1));
}

#[test]
fn modifiers_are_dropped_in_any_number() {
    for (line, want) in [
        ("pub fn f", "fn f"),
        ("pub(crate) async fn f", "fn f"),
        ("pub(in a::b)  unsafe extern \"C\" fn f", "fn f"),
        ("public static final int F", "int F"),
        ("private override void F", "void F"),
        ("protected abstract void F", "void F"),
        ("export default class C", "class C"),
        ("export const f", "f"),
        ("publish(x)", "publish(x)"),
        ("pub(crate", "pub(crate"),
        ("extern \"C", "extern \"C"),
        ("extern crate a", "extern crate a"),
        ("exports", "exports"),
        ("staticx", "staticx"),
        ("asyncx", "asyncx"),
        ("unsafex", "unsafex"),
        ("constx", "constx"),
        ("defaultx", "defaultx"),
        ("finally", "finally"),
        ("overrides", "overrides"),
        ("let pub x", "let pub x"),
        ("pub ", ""),
        ("", ""),
    ] {
        assert_eq!(strip_item_modifiers(line), want, "{line:?}");
    }
}

/// Two of these make a line longer than the table of length factors.
const LONG: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\
     xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\
     xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\
     xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\
     xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\
     ";

const LINE_PIECES: &[&str] = &[
    "    ",
    " ",
    "\t",
    "pub ",
    "public ",
    "export ",
    "pub(crate) ",
    "static ",
    "fn ",
    "run",
    "Run",
    "RUN",
    "runner",
    "(",
    ")",
    "_",
    "é",
    "x",
    "p",
    "e",
    LONG,
];

/// Scores are products taken in some order.
fn assert_close(got: f64, want: f64, what: &str) {
    assert!(
        (got - want).abs() <= want * 1e-9,
        "{got} is not {want}: {what}"
    );
}

/// A cut-off score is 0 when, and only when, it could not have beaten the
/// floor; otherwise the floor changes nothing. `most` is what the line could
/// score with every boost its text might still earn.
fn check_floor(score: impl Fn(f64) -> f64, most: f64, what: &str) {
    let full = score(0.0);
    for share in [1e-3, 0.2, 0.5, 0.9, 0.999, 1.0, 1.001, 2.0] {
        let got = score(full * share);
        if got != full {
            assert_eq!(got, 0.0, "{what}");
            assert!(
                share >= 1.0,
                "a score of {full} was cut at {share} of it: {what}"
            );
        }
    }
    assert_eq!(score(most * 1.001), 0.0, "not cut: {what}");
}

#[test]
fn a_text_score_is_the_product_of_its_boosts() {
    let w = &RankingWeights::DEFAULT;
    let mut rng = StdRng::seed_from_u64(7);
    let mut starts = 0;
    for _ in 0..20_000 {
        let line = text(&mut rng, LINE_PIECES, 8);
        let query = *["run", "Run", "RUN", "fn run", "pub", "(", "r", "p"]
            .choose(&mut rng)
            .unwrap();
        let lower = query.to_ascii_lowercase();
        let hits: Vec<usize> = (0..line.len())
            .filter(|&i| {
                line.as_bytes()[i..]
                    .get(..query.len())
                    .is_some_and(|t| t.eq_ignore_ascii_case(query.as_bytes()))
            })
            .collect();
        let Some(&start) = hits.choose(&mut rng) else {
            continue;
        };
        let first = start == hits[0];
        let span = (start, start + query.len());
        let [def, src, test] = [0; 3].map(|_| rng.random_bool(0.5));

        let trimmed = line.trim_start();
        let head = strip_item_modifiers(trimmed);
        let public = ["pub ", "public ", "export "]
            .iter()
            .any(|p| trimmed.starts_with(p));
        let at_start = head
            .as_bytes()
            .get(..query.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(query.as_bytes()));
        starts += usize::from(at_start);
        let mut want = 1.5 * w.line_length_factor(line.len());
        let mut most = want * w.exact_case * w.line_start * w.whole_word;
        for (applies, factor) in [
            (test, w.test_path),
            (def, w.symbol_definition),
            (src, w.src_lib_dir),
            (def, w.public_definition),
        ] {
            most *= if applies { factor } else { 1.0 };
        }
        for (applies, factor) in [
            (test, w.test_path),
            (def, w.symbol_definition),
            (src, w.src_lib_dir),
            (line.contains(query), w.exact_case),
            (def && public, w.public_definition),
            (at_start, w.line_start),
            (is_whole_word(&line, span.0, span.1), w.whole_word),
        ] {
            want *= if applies { factor } else { 1.0 };
        }
        let what = format!("{query:?} at {start} of {line:?}, def {def}, src {src}, test {test}");
        let got = calculate_score_inline(&line, span, query, &lower, def, src, test, 1.5);
        assert_close(got, want, &what);
        for known_first in [false, true] {
            if known_first && !first {
                continue;
            }
            let score = |floor| {
                calculate_score_inline_bounded(
                    &line,
                    span,
                    query,
                    &lower,
                    def,
                    src,
                    test,
                    1.5,
                    floor,
                    known_first,
                )
            };
            assert_close(score(0.0), want, &what);
            check_floor(score, most, &what);
        }
    }
    assert!(starts > 1_000, "{starts} matches at the start of a line");
    // An empty match is no word.
    let got = calculate_score_inline("  ", (1, 1), "", "", false, false, false, 1.0);
    assert_close(got, w.exact_case * w.line_length_factor(2), "empty query");
}

#[test]
fn a_regex_score_is_the_product_of_its_boosts() {
    let w = &RankingWeights::DEFAULT;
    let mut rng = StdRng::seed_from_u64(8);
    let regexes = [
        ("run", false),
        (r"\s*run", false),
        (r"\brun", true),
        ("^run", true),
        (r"\Brun", true),
        (r"[a-z(]+", false),
        (r"\s+", false),
    ]
    .map(|(p, look)| (Regex::new(p).unwrap(), look));
    let mut starts = 0;
    for _ in 0..20_000 {
        let line = text(&mut rng, LINE_PIECES, 8);
        let (regex, look) = regexes.choose(&mut rng).unwrap();
        let Some(m) = regex.find(&line) else { continue };
        let [def, src, test] = [0; 3].map(|_| rng.random_bool(0.5));
        let at_start = regex
            .find(line.trim_start())
            .is_some_and(|m| m.start() == 0);
        starts += usize::from(at_start);
        let mut want = 1.5 * w.line_length_factor(line.len());
        for (applies, factor) in [
            (test, w.test_path),
            (def, w.symbol_definition),
            (src, w.src_lib_dir),
            (at_start, w.line_start),
        ] {
            want *= if applies { factor } else { 1.0 };
        }
        let most = if at_start { want } else { want * w.line_start };
        let what = format!("{regex} at {} of {line:?}", m.start());
        let score = |floor| {
            calculate_score_regex_inline(&line, m.start(), regex, *look, def, src, test, 1.5, floor)
        };
        assert_close(score(0.0), want, &what);
        check_floor(score, most, &what);
    }
    assert!(starts > 1_000, "{starts} matches at the start of a line");
}

#[test]
fn path_filters_come_from_the_request_and_the_query() {
    let parsed = crate::search::query_syntax::parse("x file:*.rs -file:gen/**");
    let filter = merged_path_filter(&parsed, " a/** ; ;b/**", "; **/old/** ").unwrap();
    for (path, want) in [
        ("a/x.rs", true),
        ("b/x.rs", true),
        ("c/x.rs", true),
        ("c/x.py", false),
        ("a/x.py", true),
        ("a/old/x.rs", false),
        ("gen/x.rs", false),
    ] {
        assert_eq!(filter.matches(path), want, "{path}");
    }
    let none = crate::search::query_syntax::parse("x");
    assert!(merged_path_filter(&none, " ; ", " ")
        .unwrap()
        .matches("c/x.py"));
}
