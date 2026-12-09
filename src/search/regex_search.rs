//! Regex search with trigram acceleration.
//!
//! This module provides regex search that uses trigram pre-filtering to avoid
//! scanning all files. It extracts literal strings from regex patterns and uses
//! them for trigram-based candidate filtering.

use anyhow::Result;
use regex::Regex;

/// Compiled-program size cap for user regexes (bytes). Patterns such as
/// `(a{1000}){1000}` would otherwise compile into hundreds of megabytes; the
/// `regex` crate rejects anything over this limit at build time, which the
/// API surfaces as a 400.
const REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
/// Per-thread lazy DFA cache cap (bytes).
const REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
use regex_syntax::hir::{Hir, HirKind, Literal};

/// Result of analyzing a regex pattern for trigram acceleration.
#[derive(Debug)]
pub struct RegexAnalysis {
    /// Compiled regex for matching
    pub regex: Regex,
    /// Sound trigram constraints used to pre-filter candidate documents.
    ///
    /// The candidate set is the **intersection** of each constraint's matches;
    /// within a single constraint the literals are **alternatives** (union). Each
    /// literal is >= 3 chars. An empty vec means "no sound acceleration possible"
    /// — the caller must fall back to a full scan.
    ///
    /// This is what makes alternations correct: `hello|world` yields a single
    /// constraint `[["hello", "world"]]`, so a file containing only `world` is
    /// still a candidate (the old `best_literal()` approach required `hello`).
    /// Optional/`min==0` subexpressions contribute no constraint.
    pub constraints: Vec<Vec<String>>,
    /// Whether this regex can be accelerated (has at least one sound constraint)
    pub is_accelerated: bool,
    /// Whether the pattern is matched against whole file content rather than
    /// line by line. See [`needs_multiline`].
    pub multiline: bool,
    /// Whether the pattern contains a start anchor (`^`, `\A`) or word boundary
    /// (`\b`, `\B`) that could match at offset 0 of a trimmed line even when the
    /// leftmost match in the untrimmed line started later.
    pub has_start_look: bool,
}

/// Does `pattern` ask to match across lines?
///
/// Searches are line-oriented by default (`\s` never sees a newline, `.`
/// never crosses one). A pattern opts into whole-content matching by
/// mentioning a newline explicitly (`\n`, `\r`, `\x0a`) or by setting the
/// `s` (dot-matches-newline) flag, e.g. `(?s)start.*end`. Matches are then
/// reported on the line where they start.
pub fn needs_multiline(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return true,
            b'\\' => {
                // An escape: `\n`, `\r` and hex escapes of 0x0A / 0x0D name
                // a line break; anything else (including an escaped
                // backslash, so `\\n` is a backslash then `n`) is skipped
                // whole.
                let Some(&e) = bytes.get(i + 1) else { break };
                match e {
                    b'n' | b'r' => return true,
                    b'x' | b'u' | b'U' => {
                        let rest = &pattern[i + 2..];
                        let (digits, used) = match rest.strip_prefix('{') {
                            Some(r) => match r.find('}') {
                                Some(end) => (&r[..end], end + 2),
                                None => ("", 0),
                            },
                            None => {
                                let width = match e {
                                    b'x' => 2,
                                    b'u' => 4,
                                    _ => 8,
                                };
                                let n = rest
                                    .bytes()
                                    .take(width)
                                    .take_while(u8::is_ascii_hexdigit)
                                    .count();
                                (&rest[..n], n)
                            }
                        };
                        if matches!(u32::from_str_radix(digits, 16), Ok(0x0a | 0x0d)) {
                            return true;
                        }
                        i += 2 + used;
                        continue;
                    }
                    _ => {}
                }
                i += 2;
                continue;
            }
            // Flag groups: `(?s)`, `(?is)`, `(?s:...)`, but not `(?-s)`.
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                let mut j = i + 2;
                let mut negated = false;
                while j < bytes.len() {
                    match bytes[j] {
                        b'-' => negated = true,
                        b's' if !negated => return true,
                        b'a'..=b'z' | b'A'..=b'Z' => {}
                        _ => break,
                    }
                    j += 1;
                }
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// The pattern to run for a regex search given an explicit case switch.
///
/// Regex is case-sensitive by default (like `(?-i)`); `case = Some(false)`
/// asks for case-insensitive matching, which for a regex is the `(?i)`
/// flag. `None` and `Some(true)` leave the pattern as written. Shared by
/// `/api/search` and the CLI's offline search so `fcs search -e -i` means
/// the same against an index file as against a server.
pub fn pattern_with_case(pattern: &str, case: Option<bool>) -> std::borrow::Cow<'_, str> {
    if case == Some(false) {
        std::borrow::Cow::Owned(format!("(?i){pattern}"))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    }
}

impl RegexAnalysis {
    /// Analyze a regex pattern and extract literals for trigram pre-filtering.
    ///
    /// # Arguments
    /// * `pattern` - The regex pattern to analyze
    ///
    /// # Returns
    /// A `RegexAnalysis` containing the compiled regex and extracted literals.
    pub fn analyze(pattern: &str) -> Result<Self> {
        // Parse the pattern as the user wrote it first: a syntax error then
        // quotes their pattern with a caret under the problem ("repetition
        // operator missing expression" …), which the UI shows as written.
        // Parsing the effective pattern below would point into `(?mR)`.
        let hir = regex_syntax::parse(pattern)
            .map_err(|e| anyhow::anyhow!("Invalid regex pattern: {e}"))?;
        let multiline = needs_multiline(pattern);
        // Patterns are run over whole file contents in one pass (see
        // `search_in_document_regex`), so `^` and `$` are given their
        // per-line meaning here (`m`), with `\r\n` as a line terminator (`R`)
        // so a `foo$` still matches a CRLF line. That holds for multiline
        // patterns too, as in ripgrep's multiline mode: `^struct \w+ \{\n`
        // matched only at the very start of a file before; `\A` and `\z`
        // anchor to the file.
        let effective = format!("(?mR){pattern}");
        let regex = regex::RegexBuilder::new(&effective)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
            .build()
            .map_err(|e| anyhow::anyhow!("Invalid regex pattern: {e}"))?;

        let constraints = extract_constraints(&hir, multiline);

        // Accelerated only when we have at least one SOUND constraint (a literal
        // that must appear, or an alternation where every branch contributes one).
        let is_accelerated = !constraints.is_empty();
        let look = hir.properties().look_set();
        let has_start_look =
            look.contains_anchor_line() || look.contains_anchor_haystack() || look.contains_word();

        Ok(Self {
            regex,
            constraints,
            is_accelerated,
            multiline,
            has_start_look,
        })
    }
}

/// Extract sound trigram constraints from a regex HIR.
///
/// Each returned constraint is a set of alternative literals (union); the overall
/// candidate set is the intersection of all constraints. Only literals that MUST
/// appear in any matching string are used, so the pre-filter never drops a real
/// match (unlike picking a single "best" literal across alternation branches).
fn extract_constraints(hir: &Hir, multiline: bool) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    collect_constraints(hir, &mut out);
    if out.is_empty() {
        collect_short_class_fallback(hir, multiline, &mut out);
    }
    out
}

/// Most copies of a repeated subexpression that are expanded into a literal.
/// Fewer copies than `min` is still sound (a prefix of a required string is
/// itself required); more would only grow the literal.
const MAX_REPEAT_EXPANSION: u32 = 16;

/// Text that MUST appear, contiguously, wherever `hir` matches — or `None`.
///
/// Covers plain literals, single-character case-insensitive classes (what
/// `(?i)needle` compiles to: `[Nn][Ee]…`, returned lowercase, which is what
/// the lowercased trigram index needs) and repetitions with a fixed count
/// (`a{3}` is exactly `aaa`).
///
/// A repetition with a variable count (`X+`, `X{2,5}`) is **not** contiguous
/// text: `P X+ S` matches `PXXS`, which contains `PX` and `XS` but never
/// `PXS`. Those are run boundaries, handled by [`required_runs`]; here they
/// yield `None`, so a concatenation containing one is never merged into a
/// single literal.
fn mandatory_text(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Literal(lit) => literal_to_string(lit),
        HirKind::Class(class) => single_char_class_lower(class).map(|c| c.to_string()),
        HirKind::Capture(c) => mandatory_text(&c.sub),
        HirKind::Repetition(rep) if rep.max == Some(rep.min) => repetition_text(rep),
        HirKind::Concat(subs) => {
            // Only when EVERY child has mandatory text is the concatenation
            // itself a contiguous mandatory string.
            let mut s = String::new();
            for sub in subs.iter() {
                s.push_str(&mandatory_text(sub)?);
            }
            Some(s)
        }
        _ => None,
    }
}

/// The text a repetition is guaranteed to contain: its subexpression's
/// mandatory text `min` times (capped). `None` when `min == 0` or the
/// subexpression has no mandatory text.
fn repetition_text(rep: &regex_syntax::hir::Repetition) -> Option<String> {
    if rep.min == 0 {
        return None;
    }
    let sub = mandatory_text(&rep.sub)?;
    if sub.is_empty() {
        return None;
    }
    Some(sub.repeat(rep.min.min(MAX_REPEAT_EXPANSION) as usize))
}

/// Contiguous strings that every match of the concatenation `subs` must
/// contain, in order. Children with mandatory text extend the current run;
/// a child without any ends it and is handed to `on_other` (e.g. to recurse
/// into a nested alternation).
///
/// A variable repetition `X{min,}` with mandatory text `T = X^min` ends the
/// run *after* appending `T` (the prefix is followed by at least `min`
/// copies) and starts the next run *with* `T` (at least `min` copies precede
/// the suffix): for `fo+bar` the runs are `fo` and `obar`, so `foobar` is a
/// candidate. The `prefix + T` run is skipped when the prefix is empty — it
/// would only be a prefix of the run that follows.
fn required_runs(subs: &[Hir], mut on_other: impl FnMut(&Hir)) -> Vec<String> {
    let mut runs = Vec::new();
    let mut current = String::new();
    for sub in subs {
        if let Some(text) = mandatory_text(sub) {
            current.push_str(&text);
            continue;
        }
        let variable_rep = match sub.kind() {
            HirKind::Repetition(rep) => repetition_text(rep),
            _ => None,
        };
        if let Some(text) = variable_rep {
            if !current.is_empty() {
                current.push_str(&text);
                runs.push(std::mem::take(&mut current));
            }
            current = text;
        } else {
            if !current.is_empty() {
                runs.push(std::mem::take(&mut current));
            }
            on_other(sub);
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

/// If `class` matches exactly the case variants of one character, that
/// character case-folded (`search::fold::fold_char`, the fold the trigram
/// index stores). `(?i)k` and `(?i)s` compile to classes that also hold the
/// Kelvin sign and the long s; they fold to `k` and `s` like the index's
/// copy of them, so the class is still one literal character.
fn single_char_class_lower(class: &regex_syntax::hir::Class) -> Option<char> {
    use crate::search::fold::fold_char;
    use regex_syntax::hir::Class;
    let mut lower: Option<char> = None;
    let mut consider = |c: char| -> bool {
        let f = fold_char(c);
        *lower.get_or_insert(f) == f
    };
    match class {
        Class::Unicode(u) => {
            for r in u.ranges() {
                if r.start() != r.end() || !consider(r.start()) {
                    return None;
                }
            }
        }
        Class::Bytes(b) => {
            for r in b.ranges() {
                if r.start() != r.end() || !consider(r.start() as char) {
                    return None;
                }
            }
        }
    }
    lower
}

fn collect_constraints(hir: &Hir, out: &mut Vec<Vec<String>>) {
    match hir.kind() {
        HirKind::Concat(subs) => {
            // Each required run is a constraint of its own; children without
            // mandatory text (alternations, nested groups) contribute theirs.
            let runs = required_runs(subs, |other| collect_constraints(other, out));
            out.extend(runs.into_iter().filter(|r| r.len() >= 3).map(|r| vec![r]));
        }
        HirKind::Alternation(_) => {
            // Usable only if EVERY branch contributes a required literal, so that
            // the union of branch matches covers every possible match.
            if let Some(group) = alternation_constraint(hir) {
                out.push(group);
            }
        }
        HirKind::Capture(c) => collect_constraints(&c.sub, out),
        HirKind::Repetition(rep) => {
            // `sub^min` is required text of its own; otherwise (a subexpression
            // without mandatory text) its constraints are still required when
            // it must appear at least once.
            if let Some(text) = repetition_text(rep) {
                if text.len() >= 3 {
                    out.push(vec![text]);
                }
            } else if rep.min >= 1 {
                collect_constraints(&rep.sub, out);
            }
        }
        HirKind::Literal(_) | HirKind::Class(_) => {
            if let Some(s) = mandatory_text(hir) {
                if s.len() >= 3 {
                    out.push(vec![s]);
                }
            }
        }
        _ => {}
    }
}

/// Maximum number of distinct case-folded characters in a character class that
/// we expand next to a short (1-2 byte) literal to form a >= 3-byte trigram
/// constraint (e.g. `fn\s+` -> `"fn "`, `"fn\t"`, ...). `\s` has 25 Unicode
/// whitespace chars; `[0-9]` has 10; `[a-z]` has 26.
const MAX_CLASS_EXPANSION: usize = 32;

/// If `hir` must match at least one character drawn from a small character
/// class (at most [`MAX_CLASS_EXPANSION`] distinct case-folded characters),
/// return those folded characters. In line mode (`!multiline`), `\n` and `\r`
/// cannot appear in a line and are omitted.
fn small_class_folded_chars(hir: &Hir, multiline: bool) -> Option<Vec<char>> {
    use crate::search::fold::fold_char;
    use regex_syntax::hir::Class;
    match hir.kind() {
        HirKind::Capture(c) => small_class_folded_chars(&c.sub, multiline),
        HirKind::Repetition(rep) if rep.min >= 1 => small_class_folded_chars(&rep.sub, multiline),
        HirKind::Class(class) => {
            let mut chars = Vec::new();
            let mut raw_count = 0u32;
            match class {
                Class::Unicode(u) => {
                    for r in u.ranges() {
                        let span = (r.end() as u32) - (r.start() as u32) + 1;
                        raw_count = raw_count.saturating_add(span);
                        if raw_count > 64 {
                            return None;
                        }
                        for c in r.start()..=r.end() {
                            if !multiline && (c == '\n' || c == '\r') {
                                continue;
                            }
                            chars.push(fold_char(c));
                        }
                    }
                }
                Class::Bytes(b) => {
                    for r in b.ranges() {
                        if r.end() > 0x7F {
                            return None;
                        }
                        let span = u32::from(r.end() - r.start()) + 1;
                        raw_count = raw_count.saturating_add(span);
                        if raw_count > 64 {
                            return None;
                        }
                        for byte in r.start()..=r.end() {
                            let c = byte as char;
                            if !multiline && (c == '\n' || c == '\r') {
                                continue;
                            }
                            chars.push(fold_char(c));
                        }
                    }
                }
            }
            chars.sort_unstable();
            chars.dedup();
            if chars.is_empty() || chars.len() > MAX_CLASS_EXPANSION {
                None
            } else {
                Some(chars)
            }
        }
        _ => None,
    }
}

/// Fallback when [`collect_constraints`] finds no >= 3-byte literal: look for
/// a mandatory 1-2 byte literal immediately adjacent to a small mandatory
/// character class (such as `fn\s+` or `0x[0-9a-f]+`) and expand it into a
/// sound union of >= 3-byte folded literals.
fn collect_short_class_fallback(hir: &Hir, multiline: bool, out: &mut Vec<Vec<String>>) {
    use crate::search::fold::fold_str;
    match hir.kind() {
        HirKind::Capture(c) => collect_short_class_fallback(&c.sub, multiline, out),
        HirKind::Repetition(rep) if rep.min >= 1 => {
            collect_short_class_fallback(&rep.sub, multiline, out);
        }
        HirKind::Concat(subs) => {
            let mut best: Option<Vec<String>> = None;
            let mut consider = |group: Vec<String>| {
                if !group.is_empty()
                    && group.iter().all(|s| s.len() >= 3)
                    && best.as_ref().is_none_or(|b| group.len() < b.len())
                {
                    best = Some(group);
                }
            };

            // Track the contiguous mandatory literal immediately preceding the
            // current child, and any small class immediately preceding the
            // current mandatory literal run.
            let mut cur_lit = String::new();
            let mut prev_class: Option<Vec<char>> = None;

            for sub in subs {
                if matches!(sub.kind(), HirKind::Empty | HirKind::Look(_)) {
                    continue;
                }
                if let Some(text) = mandatory_text(sub) {
                    cur_lit.push_str(&text);
                    if let Some(chars) = &prev_class {
                        let folded = fold_str(&cur_lit);
                        let group: Vec<String> =
                            chars.iter().map(|&c| format!("{c}{folded}")).collect();
                        consider(group);
                    }
                    continue;
                }
                if let HirKind::Repetition(rep) = sub.kind() {
                    if let Some(text) = repetition_text(rep) {
                        if let Some(chars) = &prev_class {
                            let combined = format!("{cur_lit}{text}");
                            let folded = fold_str(&combined);
                            let group: Vec<String> =
                                chars.iter().map(|&c| format!("{c}{folded}")).collect();
                            consider(group);
                        }
                        cur_lit = text;
                        prev_class = None;
                        continue;
                    }
                }
                if let Some(chars) = small_class_folded_chars(sub, multiline) {
                    if !cur_lit.is_empty() {
                        let folded = fold_str(&cur_lit);
                        let group: Vec<String> =
                            chars.iter().map(|&c| format!("{folded}{c}")).collect();
                        consider(group);
                    }
                    cur_lit.clear();
                    prev_class = Some(chars);
                } else {
                    cur_lit.clear();
                    prev_class = None;
                }
            }
            if let Some(group) = best {
                out.push(group);
            }
        }
        _ => {}
    }
}

/// Build a union constraint for an alternation, or `None` if any branch lacks a
/// guaranteed >= 3-char literal (in which case the alternation cannot soundly
/// filter — a matching file might contain only that literal-less branch).
fn alternation_constraint(hir: &Hir) -> Option<Vec<String>> {
    if let HirKind::Alternation(alts) = hir.kind() {
        let mut group = Vec::with_capacity(alts.len());
        for alt in alts.iter() {
            group.push(branch_required_literal(alt)?);
        }
        if group.is_empty() {
            None
        } else {
            Some(group)
        }
    } else {
        None
    }
}

/// Return the longest literal that is guaranteed to appear in any string matching
/// `hir` (a single alternation branch), or `None` if no such >= 3-char literal exists.
fn branch_required_literal(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Literal(_) | HirKind::Class(_) => mandatory_text(hir).filter(|s| s.len() >= 3),
        HirKind::Concat(subs) => {
            // Longest required run (repetitions split runs, see `required_runs`).
            required_runs(subs, |_| {})
                .into_iter()
                .filter(|r| r.len() >= 3)
                .max_by_key(String::len)
        }
        HirKind::Capture(c) => branch_required_literal(&c.sub),
        HirKind::Repetition(rep) if rep.min >= 1 => branch_required_literal(&rep.sub),
        _ => None,
    }
}

/// Convert a regex-syntax Literal to a String.
/// In regex-syntax 0.8.x, Literal is a newtype struct wrapping Box<[u8]>.
/// We access the inner bytes directly via `.0` as there's no public accessor method.
/// This is compatible with regex-syntax 0.8.x; may need adjustment for future versions.
fn literal_to_string(lit: &Literal) -> Option<String> {
    // Literal in 0.8.x is a newtype wrapper around Box<[u8]>
    // Access the bytes and try to convert to UTF-8
    std::str::from_utf8(&lit.0).ok().map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UI shows this message as written, so it must say what is wrong
    /// and where (the `regex` crate's caret), not just echo the pattern.
    #[test]
    fn invalid_pattern_error_explains_the_problem() {
        let err = RegexAnalysis::analyze("foo(bar").unwrap_err().to_string();
        assert!(err.starts_with("Invalid regex pattern: "), "{err}");
        assert!(err.contains("unclosed group"), "{err}");
        assert!(err.contains('^'), "{err}");
        // The caret line quotes the user's pattern, not the internal `(?mR)` prefix.
        let err = RegexAnalysis::analyze("{ \"success\": True")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("repetition operator missing expression"),
            "{err}"
        );
        assert!(err.contains("\n    { \"success\": True\n    ^\n"), "{err}");
        assert!(!err.contains("(?mR)"), "{err}");
    }

    /// An escaped backslash is not a newline escape; hex escapes of a
    /// line break are.
    #[test]
    fn multiline_detection_reads_escapes() {
        for p in [
            r"a\n", r"[^\n]", r"\r", r"\x0A", r"\x{a}", r"\u000d", "(?s)a.b", "(?is:x)",
        ] {
            assert!(needs_multiline(p), "{p}");
        }
        for p in [
            r"a\\n", r"\\r", r"\x41", r"\d+", "(?-s)a.b", "(?i)x", r"\(?s",
        ] {
            assert!(!needs_multiline(p), "{p}");
        }
    }

    #[test]
    fn case_switch_adds_the_ignore_case_flag() {
        assert_eq!(pattern_with_case("Foo", Some(false)), "(?i)Foo");
        assert_eq!(pattern_with_case("Foo", Some(true)), "Foo");
        assert_eq!(pattern_with_case("Foo", None), "Foo");
    }

    fn constraints(pattern: &str) -> Vec<Vec<String>> {
        RegexAnalysis::analyze(pattern).unwrap().constraints
    }

    #[test]
    fn test_simple_literal() {
        assert_eq!(constraints("hello"), vec![vec!["hello".to_string()]]);
        assert!(RegexAnalysis::analyze("hello").unwrap().is_accelerated);
    }

    #[test]
    fn test_literal_with_special_chars() {
        // `fn\s+main` -> "main" is required (and "fn" is too short)
        assert_eq!(constraints(r"fn\s+main"), vec![vec!["main".to_string()]]);
    }

    #[test]
    fn test_regex_with_alternation() {
        let c = constraints("hello|world");
        assert_eq!(c, vec![vec!["hello".to_string(), "world".to_string()]]);
    }

    #[test]
    fn test_no_literals() {
        let analysis = RegexAnalysis::analyze(r"\d+\s*\w+").unwrap();
        assert!(analysis.constraints.is_empty());
        assert!(!analysis.is_accelerated);
    }

    #[test]
    fn test_short_literal() {
        // "ab" is too short for a trigram
        assert!(constraints("ab").is_empty());
    }

    #[test]
    fn test_complex_pattern() {
        // Required runs: "impl", "Display", "for" (with their spaces merged)
        let c = constraints(r"impl\s+Display\s+for\s+\w+");
        let flat: Vec<String> = c.into_iter().flatten().collect();
        assert!(flat.iter().any(|l| l.contains("impl")), "{flat:?}");
        assert!(flat.iter().any(|l| l.contains("Display")), "{flat:?}");
    }

    #[test]
    fn test_escaped_chars() {
        let c = constraints(r"\.unwrap\(\)");
        let flat: Vec<String> = c.into_iter().flatten().collect();
        assert!(flat.iter().any(|l| l.contains(".unwrap()")), "{flat:?}");
    }

    /// Roadmap 3.3: `(?i)literal` compiles to per-character case classes;
    /// they are lowered to a lowercase literal so the search is accelerated.
    #[test]
    fn test_case_insensitive_literal_is_accelerated() {
        assert_eq!(constraints("(?i)needle"), vec![vec!["needle".to_string()]]);
        assert_eq!(
            constraints("(?i)Hello World"),
            vec![vec!["hello world".to_string()]]
        );
        assert_eq!(constraints("[Nn]eedle"), vec![vec!["needle".to_string()]]);
        // A real class is not a literal.
        assert!(constraints("[a-z]eedle")
            .iter()
            .flatten()
            .all(|l| l == "eedle"));
    }

    /// Roadmap 3.3: the first mandatory copy of a repetition is contiguous
    /// with its neighbours, so `abc+` requires "abc"; `abc*` only "ab".
    #[test]
    fn test_repetition_prefix_is_required() {
        assert_eq!(constraints("abc+"), vec![vec!["abc".to_string()]]);
        assert_eq!(constraints("abc{2,}"), vec![vec!["abcc".to_string()]]);
        assert!(constraints("abc*").is_empty(), "only 'ab' is mandatory");
        assert_eq!(constraints("(abc)+d"), vec![vec!["abcd".to_string()]]);
    }

    /// Review 1.1: a variable repetition splits the required run. `P X+ S`
    /// requires `PX` and `XS` but never `PXS` (`fo+bar` matches `foobar`,
    /// which does not contain `fobar`). A fixed count is plain text.
    #[test]
    fn test_repetition_is_a_run_boundary() {
        let flat = |p: &str| -> Vec<String> { constraints(p).into_iter().flatten().collect() };
        assert_eq!(flat("fo+bar"), vec!["obar"]);
        assert_eq!(flat("foo+bar"), vec!["foo", "obar"]);
        assert_eq!(flat("xa{3}y"), vec!["xaaay"]);
        assert_eq!(flat("xa{3,}y"), vec!["xaaa", "aaay"]);
        assert_eq!(flat("x{2,5}y"), vec!["xxy"]);
        assert_eq!(flat("foo(bar)+baz"), vec!["foobar", "barbaz"]);
        assert!(flat("(ab)*c").is_empty());
        assert_eq!(flat(r"\bfoo+\b"), vec!["foo"]);
        // Nested in a group and inside an alternation branch.
        assert_eq!(flat("x(fo+bar)y"), vec!["obar"]);
        assert_eq!(flat("fo+bar|hello"), vec!["obar", "hello"]);
        // A huge count is capped, and a prefix of a required string is still required.
        assert_eq!(flat("a{1000}"), vec!["a".repeat(16)]);
        for (pattern, text) in [
            ("fo+bar", "foobar"),
            ("xa{3}y", "xaaay"),
            ("x{2,5}y", "xxxxy"),
            ("foo(bar)+baz", "foobarbarbaz"),
        ] {
            let a = RegexAnalysis::analyze(pattern).unwrap();
            assert!(a.regex.is_match(text));
            for group in &a.constraints {
                assert!(
                    group.iter().any(|lit| text.contains(lit.as_str())),
                    "{pattern}: {text} lacks every literal of {group:?}"
                );
            }
        }
    }

    /// Review 1.2: `(?i)` classes for `k` and `s` also contain the Kelvin
    /// sign and the long s; they must not break the literal run.
    #[test]
    fn test_case_insensitive_k_and_s_stay_in_the_run() {
        assert_eq!(constraints("(?i)task"), vec![vec!["task".to_string()]]);
        assert_eq!(constraints("(?i)mask"), vec![vec!["mask".to_string()]]);
        assert_eq!(constraints("(?i)pass"), vec![vec!["pass".to_string()]]);
        assert_eq!(
            constraints("(?i)Kelvin sign"),
            vec![vec!["kelvin sign".to_string()]]
        );
        assert!(RegexAnalysis::analyze("(?i)task").unwrap().is_accelerated);
    }

    #[test]
    fn test_alternation_constraint_is_union() {
        // hello|world must produce ONE constraint with BOTH literals (union),
        // so a file containing only "world" is still a candidate.
        let a = RegexAnalysis::analyze(r"hello|world").unwrap();
        assert!(a.is_accelerated);
        assert_eq!(a.constraints.len(), 1, "one alternation constraint");
        let group = &a.constraints[0];
        assert!(group.contains(&"hello".to_string()));
        assert!(group.contains(&"world".to_string()));
    }

    #[test]
    fn test_optional_prefix_not_required() {
        // (abc)?def — only "def" is required; "abc" is optional and must NOT
        // become a required constraint.
        let a = RegexAnalysis::analyze(r"(abc)?def").unwrap();
        assert!(a.is_accelerated);
        let flat: Vec<&String> = a.constraints.iter().flatten().collect();
        assert!(flat.iter().any(|l| l.as_str() == "def"));
        assert!(
            !a.constraints.iter().any(|g| g.len() == 1 && g[0] == "abc"),
            "optional abc must not be a required constraint"
        );
    }

    #[test]
    fn test_alternation_short_branch_disables_filter() {
        // (x|y)z has no >=3 literal anywhere -> no constraints -> full scan.
        let a = RegexAnalysis::analyze(r"(x|y)z").unwrap();
        assert!(!a.is_accelerated);
        assert!(a.constraints.is_empty());
    }

    #[test]
    fn test_alternation_with_one_unusable_branch_drops_group() {
        // "foobar|[0-9]+" — second branch has no required literal, so the whole
        // alternation cannot soundly filter and must be dropped (full scan).
        let a = RegexAnalysis::analyze(r"foobar|[0-9]+").unwrap();
        assert!(
            a.constraints.is_empty(),
            "alternation with a literal-less branch must not constrain; got {:?}",
            a.constraints
        );
    }

    #[test]
    fn test_concat_with_required_alternation() {
        // "(get|set)Value" -> two constraints: union{get... no, "get"/"set" are 3
        // chars} and required "Value".
        let a = RegexAnalysis::analyze(r"(get|set)Value").unwrap();
        assert!(a.is_accelerated);
        // Required "Value"
        assert!(a
            .constraints
            .iter()
            .any(|g| g.len() == 1 && g[0] == "Value"));
        // Union {get,set}
        assert!(a
            .constraints
            .iter()
            .any(|g| g.contains(&"get".to_string()) && g.contains(&"set".to_string())));
    }

    #[test]
    fn test_regex_matches() {
        let analysis = RegexAnalysis::analyze(r"fn\s+\w+").unwrap();
        assert!(analysis.regex.is_match("fn main"));
        assert!(analysis.regex.is_match("fn   test"));
        assert!(!analysis.regex.is_match("function main"));
    }

    #[test]
    fn test_short_literal_class_fallback() {
        for (pattern, samples) in [
            (
                r"fn\s+\w+\(",
                &["fn foo(", "fn\tbar(", "fn\u{00A0}baz("][..],
            ),
            (r"(?i)fn\s+\w+\(", &["FN foo(", "Fn\tbar("][..]),
            (r"0x[0-9a-fA-F]+", &["0x0", "0xFF", "0xdeadbeef"][..]),
            (r"[0-9]\.0", &["1.0", "9.0"][..]),
        ] {
            let a = RegexAnalysis::analyze(pattern).unwrap();
            assert!(a.is_accelerated, "{pattern} should be accelerated");
            assert_eq!(a.constraints.len(), 1, "{pattern}: {:?}", a.constraints);
            for sample in samples {
                assert!(a.regex.is_match(sample), "{pattern} vs {sample}");
                let folded = crate::search::fold::fold_str(sample);
                for group in &a.constraints {
                    assert!(
                        group.iter().any(|lit| folded.contains(lit.as_str())),
                        "{pattern}: {sample:?} lacks every literal of {group:?}"
                    );
                }
            }
        }
    }
}
