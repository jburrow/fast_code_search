//! Native zero-AST single-pass Python symbol, reference, and import extractor.
//!
//! Replaces tree-sitter's GLR parser + tree walk on valid Python files with a
//! direct byte-level lexer and single-pass structural scanner (~40–60x faster).
//! On malformed input (unclosed strings, inconsistent indentation, unbalanced
//! delimiters) returns `None` so the caller transparently falls back to
//! tree-sitter.

use super::extractor::{ImportStatement, ImportType, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::FxHashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyKw {
    Def,
    Async,
    Class,
    Import,
    From,
    As,
    For,
    In,
    If,
    Else,
    Elif,
    While,
    With,
    Try,
    Except,
    Finally,
    Raise,
    Return,
    Yield,
    Lambda,
    Global,
    Nonlocal,
    And,
    Or,
    Not,
    Is,
    Pass,
    Break,
    Continue,
    Del,
    Assert,
    True,
    False,
    None,
    Await,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Kw(PyKw),
    Num,
    Str,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Colon,
    ColonEq,
    Comma,
    Dot,
    Semi,
    Arrow,
    At,
    Eq,
    AugEq,
    BinOp,
    CmpOp,
    Star,
    Newline,
    Indent,
    Dedent,
    Eof,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    start: u32,
    end: u32,
    line: u32,
    col: u16,
    kind: TokKind,
}

const _: () = assert!(std::mem::size_of::<Tok>() == 16);

impl Tok {
    #[inline]
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start as usize..self.end as usize]
    }

    /// End `(line, col)` of this token, computed on demand (only called when
    /// closing a definition span rather than stored on every token).
    #[inline]
    fn end_pos(&self, src: &str) -> (usize, usize) {
        if self.kind == TokKind::Str {
            let slice = &src.as_bytes()[self.start as usize..self.end as usize];
            if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
                let nls = crate::search::engine::count_newlines_fast(&slice[..=last_nl]);
                return (self.line as usize + nls, slice.len() - last_nl - 1);
            }
        }
        (
            self.line as usize,
            self.col as usize + (self.end - self.start) as usize,
        )
    }
}

#[inline]
fn classify_kw(s: &str) -> Option<PyKw> {
    match s.len() {
        2 => match s {
            "as" => Some(PyKw::As),
            "if" => Some(PyKw::If),
            "in" => Some(PyKw::In),
            "is" => Some(PyKw::Is),
            "or" => Some(PyKw::Or),
            _ => None,
        },
        3 => match s {
            "and" => Some(PyKw::And),
            "def" => Some(PyKw::Def),
            "del" => Some(PyKw::Del),
            "for" => Some(PyKw::For),
            "not" => Some(PyKw::Not),
            "try" => Some(PyKw::Try),
            _ => None,
        },
        4 => match s {
            "elif" => Some(PyKw::Elif),
            "else" => Some(PyKw::Else),
            "from" => Some(PyKw::From),
            "None" => Some(PyKw::None),
            "pass" => Some(PyKw::Pass),
            "True" => Some(PyKw::True),
            "with" => Some(PyKw::With),
            _ => None,
        },
        5 => match s {
            "async" => Some(PyKw::Async),
            "await" => Some(PyKw::Await),
            "break" => Some(PyKw::Break),
            "class" => Some(PyKw::Class),
            "False" => Some(PyKw::False),
            "raise" => Some(PyKw::Raise),
            "while" => Some(PyKw::While),
            "yield" => Some(PyKw::Yield),
            _ => None,
        },
        6 => match s {
            "assert" => Some(PyKw::Assert),
            "except" => Some(PyKw::Except),
            "global" => Some(PyKw::Global),
            "import" => Some(PyKw::Import),
            "lambda" => Some(PyKw::Lambda),
            "return" => Some(PyKw::Return),
            _ => None,
        },
        7 => match s {
            "finally" => Some(PyKw::Finally),
            _ => None,
        },
        8 => match s {
            "continue" => Some(PyKw::Continue),
            "nonlocal" => Some(PyKw::Nonlocal),
            _ => None,
        },
        _ => None,
    }
}

const IDENT_START: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = (i >= b'a' as usize && i <= b'z' as usize)
            || (i >= b'A' as usize && i <= b'Z' as usize)
            || i == b'_' as usize
            || i >= 0x80;
        i += 1;
    }
    t
};

const IDENT_CONT: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = IDENT_START[i] || (i >= b'0' as usize && i <= b'9' as usize);
        i += 1;
    }
    t
};

#[inline(always)]
fn is_ident_start(b: u8) -> bool {
    IDENT_START[b as usize]
}

#[inline(always)]
fn scan_ident_cont_end(bytes: &[u8], start: usize) -> usize {
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = start;
    // SAFETY: `i < len` guards every pointer dereference; `IDENT_CONT` has 256 entries.
    unsafe {
        while i < len && *IDENT_CONT.get_unchecked(*ptr.add(i) as usize) {
            i += 1;
        }
    }
    i
}

struct FStrState {
    quote: u8,
    triple: bool,
    raw: bool,
    brace_depth: u32,
}

/// Lex Python source into a flat token stream with `Indent`/`Dedent`/`Newline`.
/// Returns `None` on syntax anomalies so caller falls back to tree-sitter.
fn lex_python(source: &str, out: &mut Vec<Tok>) -> Option<()> {
    out.clear();
    let bytes = source.as_bytes();
    let len = bytes.len();
    if len > u32::MAX as usize {
        return None;
    }
    out.reserve((len / 4).max(32));

    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    let mut line = 0u32;
    let mut line_start = 0usize;
    let mut at_line_start = true;
    let mut paren_depth: u32 = 0;
    let mut indent_stack: Vec<u32> = Vec::with_capacity(16);
    indent_stack.push(0);
    let mut fstr_stack: Vec<FStrState> = Vec::new();
    let mut emitted_on_line = false;

    macro_rules! col_u16 {
        ($off:expr) => {{
            let c = $off - line_start;
            if c > u16::MAX as usize {
                return None;
            }
            c as u16
        }};
    }

    macro_rules! push_tok {
        ($kind:expr, $s:expr, $e:expr, $l:expr, $c:expr) => {
            out.push(Tok {
                start: $s as u32,
                end: $e as u32,
                line: $l,
                col: $c,
                kind: $kind,
            });
            emitted_on_line = true;
        };
    }

    const SPACES_U64: u64 = 0x2020_2020_2020_2020;

    while i < len {
        // Measure leading indentation at the start of a logical line.
        if at_line_start && paren_depth == 0 && fstr_stack.is_empty() {
            let mut indent = 0u32;
            while i + 8 <= len {
                // SAFETY: `i + 8 <= len`.
                let w = unsafe { (ptr.add(i) as *const u64).read_unaligned() };
                let diff = w ^ SPACES_U64;
                if diff != 0 {
                    let adv = (diff.trailing_zeros() >> 3) as usize;
                    i += adv;
                    indent += adv as u32;
                    break;
                }
                i += 8;
                indent += 8;
            }
            while i < len {
                match bytes[i] {
                    b' ' => {
                        indent += 1;
                        i += 1;
                    }
                    b'\t' => {
                        indent = (indent / 8 + 1) * 8;
                        i += 1;
                    }
                    b'\x0c' => {
                        indent = 0;
                        i += 1;
                    }
                    _ => break,
                }
            }
            if i >= len {
                break;
            }
            match bytes[i] {
                b'\n' => {
                    i += 1;
                    line += 1;
                    line_start = i;
                    continue;
                }
                b'\r' => {
                    i += 1;
                    if i < len && bytes[i] == b'\n' {
                        i += 1;
                    }
                    line += 1;
                    line_start = i;
                    continue;
                }
                b'#' => {
                    if let Some(nl) = memchr::memchr(b'\n', &bytes[i..]) {
                        i += nl + 1;
                        line += 1;
                        line_start = i;
                    } else {
                        i = len;
                    }
                    continue;
                }
                _ => {}
            }
            at_line_start = false;
            emitted_on_line = false;
            let top = *indent_stack.last().unwrap();
            let col = col_u16!(i);
            if indent > top {
                indent_stack.push(indent);
                out.push(Tok {
                    start: i as u32,
                    end: i as u32,
                    line,
                    col,
                    kind: TokKind::Indent,
                });
            } else if indent < top {
                while let Some(&t) = indent_stack.last() {
                    if t == indent {
                        break;
                    }
                    if t < indent {
                        // Inconsistent dedent — fall back to tree-sitter.
                        return None;
                    }
                    indent_stack.pop();
                    out.push(Tok {
                        start: i as u32,
                        end: i as u32,
                        line,
                        col,
                        kind: TokKind::Dedent,
                    });
                }
            }
        }

        // Skip horizontal whitespace.
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\x0c' {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c == b' ' || c == b'\t' || c == b'\x0c' {
                    i += 1;
                } else {
                    break;
                }
            }
            continue;
        }
        // Comments.
        if b == b'#' {
            if let Some(nl) = memchr::memchr(b'\n', &bytes[i..]) {
                i += nl;
            } else {
                i = len;
            }
            continue;
        }
        // Explicit line continuation.
        if b == b'\\' {
            let mut j = i + 1;
            if j < len && bytes[j] == b'\r' {
                j += 1;
            }
            if j < len && bytes[j] == b'\n' {
                i = j + 1;
                line += 1;
                line_start = i;
                continue;
            }
            // Stray backslash outside string.
            return None;
        }
        // Newlines.
        if b == b'\n' || b == b'\r' {
            let s = i;
            let c = col_u16!(i);
            if b == b'\r' && i + 1 < len && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            if paren_depth == 0 && fstr_stack.is_empty() {
                if emitted_on_line {
                    out.push(Tok {
                        start: s as u32,
                        end: i as u32,
                        line,
                        col: c,
                        kind: TokKind::Newline,
                    });
                }
                at_line_start = true;
                emitted_on_line = false;
            }
            line += 1;
            line_start = i;
            continue;
        }

        let start = i;
        let col = col_u16!(i);

        // Check if closing an f-string interpolation `{ ... }`.
        if let Some(fstate) = fstr_stack.last_mut() {
            if b == b'{' {
                fstate.brace_depth += 1;
                i += 1;
                paren_depth += 1;
                push_tok!(TokKind::LBrace, start, i, line, col);
                continue;
            } else if b == b'}' && fstate.brace_depth == 0 {
                // Close interpolation and resume scanning the f-string literal!
                let fstate = fstr_stack.pop().unwrap();
                paren_depth = paren_depth.checked_sub(1)?;
                i += 1;
                push_tok!(TokKind::RBrace, start, i, line, col);
                let opened_interp = scan_string_body(
                    bytes,
                    &mut i,
                    &mut line,
                    &mut line_start,
                    fstate.quote,
                    fstate.triple,
                    fstate.raw,
                    true,
                    &mut fstr_stack,
                    &mut paren_depth,
                )?;
                if opened_interp {
                    let lc = col_u16!(i - 1);
                    push_tok!(TokKind::LBrace, i - 1, i, line, lc);
                }
                continue;
            } else if b == b'}' {
                fstate.brace_depth -= 1;
                i += 1;
                paren_depth = paren_depth.checked_sub(1)?;
                push_tok!(TokKind::RBrace, start, i, line, col);
                continue;
            } else if (b == b':' || b == b'!') && fstate.brace_depth == 0 {
                // Format specifier or conversion (`!r`, `:.2f`) inside f-string:
                // check for `!=` (comparison) vs `!r`/`!s`/`!a` and `:=` (walrus) vs `:spec`.
                let is_cmp_or_walrus = i + 1 < len && bytes[i + 1] == b'=';
                if !is_cmp_or_walrus {
                    // Skip format spec / conversion until matching `}`.
                    // If format spec contains nested `{expr}`, fall back to tree-sitter.
                    let fstate = fstr_stack.pop().unwrap();
                    paren_depth = paren_depth.checked_sub(1)?;
                    let mut j = i + 1;
                    while j < len && bytes[j] != b'}' {
                        if bytes[j] == b'{' || bytes[j] == b'\n' && !fstate.triple {
                            return None;
                        }
                        if bytes[j] == b'\n' {
                            line += 1;
                            line_start = j + 1;
                        }
                        j += 1;
                    }
                    if j >= len {
                        return None;
                    }
                    i = j + 1;
                    let rc = col_u16!(j);
                    push_tok!(TokKind::RBrace, j, i, line, rc);
                    let opened_interp = scan_string_body(
                        bytes,
                        &mut i,
                        &mut line,
                        &mut line_start,
                        fstate.quote,
                        fstate.triple,
                        fstate.raw,
                        true,
                        &mut fstr_stack,
                        &mut paren_depth,
                    )?;
                    if opened_interp {
                        let lc = col_u16!(i - 1);
                        push_tok!(TokKind::LBrace, i - 1, i, line, lc);
                    }
                    continue;
                }
            }
        }

        // String literals (with optional 1-2 char prefix: r, u, b, f, rb, br, rf, fr).
        if b == b'\'' || b == b'"' {
            let s_line = line;
            let s_col = col;
            let triple = i + 2 < len && bytes[i + 1] == b && bytes[i + 2] == b;
            i += if triple { 3 } else { 1 };
            scan_string_body(
                bytes,
                &mut i,
                &mut line,
                &mut line_start,
                b,
                triple,
                false,
                false,
                &mut fstr_stack,
                &mut paren_depth,
            )?;
            push_tok!(TokKind::Str, start, i, s_line, s_col);
            continue;
        }

        // Identifiers, keywords, and prefixed string literals.
        if is_ident_start(b) {
            // Check 1- or 2-char string prefix immediately followed by quote.
            let prefix_len = if matches!(b | 0x20, b'r' | b'u' | b'b' | b'f') {
                if i + 1 < len && (bytes[i + 1] == b'\'' || bytes[i + 1] == b'"') {
                    1
                } else if i + 2 < len && (bytes[i + 2] == b'\'' || bytes[i + 2] == b'"') {
                    let p1 = b | 0x20;
                    let p2 = bytes[i + 1] | 0x20;
                    if matches!(
                        (p1, p2),
                        (b'r', b'b') | (b'b', b'r') | (b'r', b'f') | (b'f', b'r')
                    ) {
                        2
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };
            if prefix_len > 0 {
                let p = &bytes[i..i + prefix_len];
                let raw = p.iter().any(|&c| c == b'r' || c == b'R');
                let is_f = p.iter().any(|&c| c == b'f' || c == b'F');
                let quote = bytes[i + prefix_len];
                let q_pos = i + prefix_len;
                let triple =
                    q_pos + 2 < len && bytes[q_pos + 1] == quote && bytes[q_pos + 2] == quote;
                let s_line = line;
                let s_col = col;
                i = q_pos + if triple { 3 } else { 1 };
                let opened_interp = scan_string_body(
                    bytes,
                    &mut i,
                    &mut line,
                    &mut line_start,
                    quote,
                    triple,
                    raw,
                    is_f,
                    &mut fstr_stack,
                    &mut paren_depth,
                )?;
                push_tok!(TokKind::Str, start, i, s_line, s_col);
                if opened_interp {
                    let lc = col_u16!(i - 1);
                    push_tok!(TokKind::LBrace, i - 1, i, line, lc);
                }
                continue;
            }

            i = scan_ident_cont_end(bytes, i + 1);
            let text = &source[start..i];
            let kind = match classify_kw(text) {
                Some(kw) => TokKind::Kw(kw),
                None => TokKind::Ident,
            };
            push_tok!(kind, start, i, line, col);
            continue;
        }

        // Numbers.
        if b.is_ascii_digit() || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric()
                    || c == b'_'
                    || c == b'.'
                    || ((c == b'+' || c == b'-')
                        && i > start
                        && matches!(bytes[i - 1], b'e' | b'E'))
                {
                    i += 1;
                } else {
                    break;
                }
            }
            push_tok!(TokKind::Num, start, i, line, col);
            continue;
        }

        // Delimiters and operators.
        let next = if i + 1 < len { bytes[i + 1] } else { 0 };
        let next2 = if i + 2 < len { bytes[i + 2] } else { 0 };
        let (kind, advance) = match b {
            b'(' => {
                paren_depth += 1;
                (TokKind::LParen, 1)
            }
            b')' => {
                paren_depth = paren_depth.checked_sub(1)?;
                (TokKind::RParen, 1)
            }
            b'[' => {
                paren_depth += 1;
                (TokKind::LBracket, 1)
            }
            b']' => {
                paren_depth = paren_depth.checked_sub(1)?;
                (TokKind::RBracket, 1)
            }
            b'{' => {
                paren_depth += 1;
                (TokKind::LBrace, 1)
            }
            b'}' => {
                paren_depth = paren_depth.checked_sub(1)?;
                (TokKind::RBrace, 1)
            }
            b',' => (TokKind::Comma, 1),
            b';' => (TokKind::Semi, 1),
            b'.' => (TokKind::Dot, 1),
            b':' => {
                if next == b'=' {
                    (TokKind::ColonEq, 2)
                } else {
                    (TokKind::Colon, 1)
                }
            }
            b'@' => {
                if next == b'=' {
                    (TokKind::AugEq, 2)
                } else {
                    (TokKind::At, 1)
                }
            }
            b'=' => {
                if next == b'=' {
                    (TokKind::CmpOp, 2)
                } else {
                    (TokKind::Eq, 1)
                }
            }
            b'!' => {
                if next == b'=' {
                    (TokKind::CmpOp, 2)
                } else {
                    return None;
                }
            }
            b'<' => {
                if next == b'<' && next2 == b'=' {
                    (TokKind::AugEq, 3)
                } else if next == b'<' {
                    (TokKind::BinOp, 2)
                } else if next == b'=' {
                    (TokKind::CmpOp, 2)
                } else {
                    (TokKind::CmpOp, 1)
                }
            }
            b'>' => {
                if next == b'>' && next2 == b'=' {
                    (TokKind::AugEq, 3)
                } else if next == b'>' {
                    (TokKind::BinOp, 2)
                } else if next == b'=' {
                    (TokKind::CmpOp, 2)
                } else {
                    (TokKind::CmpOp, 1)
                }
            }
            b'-' => {
                if next == b'>' {
                    (TokKind::Arrow, 2)
                } else if next == b'=' {
                    (TokKind::AugEq, 2)
                } else {
                    (TokKind::BinOp, 1)
                }
            }
            b'*' => {
                if next == b'*' && next2 == b'=' {
                    (TokKind::AugEq, 3)
                } else if next == b'*' {
                    (TokKind::BinOp, 2)
                } else if next == b'=' {
                    (TokKind::AugEq, 2)
                } else {
                    (TokKind::Star, 1)
                }
            }
            b'/' => {
                if next == b'/' && next2 == b'=' {
                    (TokKind::AugEq, 3)
                } else if next == b'/' {
                    (TokKind::BinOp, 2)
                } else if next == b'=' {
                    (TokKind::AugEq, 2)
                } else {
                    (TokKind::BinOp, 1)
                }
            }
            b'+' | b'%' | b'&' | b'|' | b'^' => {
                if next == b'=' {
                    (TokKind::AugEq, 2)
                } else {
                    (TokKind::BinOp, 1)
                }
            }
            b'~' => (TokKind::BinOp, 1),
            _ => return None,
        };
        i += advance;
        push_tok!(kind, start, i, line, col);
    }

    if paren_depth != 0 || !fstr_stack.is_empty() {
        return None;
    }

    let c = col_u16!(len);
    if emitted_on_line {
        out.push(Tok {
            start: len as u32,
            end: len as u32,
            line,
            col: c,
            kind: TokKind::Newline,
        });
    }
    while indent_stack.len() > 1 {
        indent_stack.pop();
        out.push(Tok {
            start: len as u32,
            end: len as u32,
            line,
            col: c,
            kind: TokKind::Dedent,
        });
    }
    out.push(Tok {
        start: len as u32,
        end: len as u32,
        line,
        col: c,
        kind: TokKind::Eof,
    });
    Some(())
}

/// Advance past a string body. Returns `Some(true)` if an f-string `{`
/// interpolation was opened, `Some(false)` if the string closed normally,
/// or `None` on malformed/unsupported syntax (fall back to tree-sitter).
#[allow(clippy::too_many_arguments)]
fn scan_string_body(
    bytes: &[u8],
    i: &mut usize,
    line: &mut u32,
    line_start: &mut usize,
    quote: u8,
    triple: bool,
    raw: bool,
    is_f: bool,
    fstr_stack: &mut Vec<FStrState>,
    paren_depth: &mut u32,
) -> Option<bool> {
    let len = bytes.len();
    if !is_f {
        if !triple {
            while let Some(rel) = memchr::memchr3(quote, b'\\', b'\n', &bytes[*i..]) {
                let pos = *i + rel;
                let c = bytes[pos];
                if c == quote {
                    *i = pos + 1;
                    return Some(false);
                }
                if c == b'\\' {
                    let next = pos + 1;
                    if next >= len {
                        return None;
                    }
                    if bytes[next] == b'\n' {
                        *line += 1;
                        *line_start = next + 1;
                    }
                    *i = next + 1;
                    continue;
                }
                // Unescaped newline in single-quoted string.
                return None;
            }
            return None;
        } else {
            let body_start = *i;
            while let Some(rel) = memchr::memchr2(quote, b'\\', &bytes[*i..]) {
                let pos = *i + rel;
                let c = bytes[pos];
                if c == b'\\' {
                    let next = pos + 1;
                    if next >= len {
                        return None;
                    }
                    *i = next + 1;
                    continue;
                }
                if pos + 2 < len && bytes[pos + 1] == quote && bytes[pos + 2] == quote {
                    let span = &bytes[body_start..pos];
                    let nl_count = crate::search::engine::count_newlines_fast(span);
                    if nl_count > 0 {
                        *line += nl_count as u32;
                        if let Some(last_nl) = memchr::memrchr(b'\n', span) {
                            *line_start = body_start + last_nl + 1;
                        }
                    }
                    *i = pos + 3;
                    return Some(false);
                }
                *i = pos + 1;
            }
            return None;
        }
    }
    while *i < len {
        let c = bytes[*i];
        if c == b'\\' {
            *i += 1;
            if *i >= len {
                return None;
            }
            if bytes[*i] == b'\n' {
                *line += 1;
                *line_start = *i + 1;
            }
            *i += 1;
            continue;
        }
        if c == b'{' {
            if *i + 1 < len && bytes[*i + 1] == b'{' {
                *i += 2;
                continue;
            }
            *i += 1;
            *paren_depth += 1;
            fstr_stack.push(FStrState {
                quote,
                triple,
                raw,
                brace_depth: 0,
            });
            return Some(true);
        }
        if c == b'}' {
            if *i + 1 < len && bytes[*i + 1] == b'}' {
                *i += 2;
                continue;
            }
            return None;
        }
        if c == quote {
            if triple {
                if *i + 2 < len && bytes[*i + 1] == quote && bytes[*i + 2] == quote {
                    *i += 3;
                    return Some(false);
                }
                *i += 1;
                continue;
            } else {
                *i += 1;
                return Some(false);
            }
        }
        if c == b'\n' {
            if !triple {
                return None;
            }
            *line += 1;
            *line_start = *i + 1;
        }
        *i += 1;
    }
    None
}

/// Small inline string set for Python scope bindings: holds up to 8 `&str`
/// entries inline (covering ~90% of Python functions with zero heap allocations)
/// and spills to `FxHashSet` only for larger scopes.
enum SmallStrSet<'a> {
    Small { buf: [&'a str; 8], len: u8 },
    Large(FxHashSet<&'a str>),
}

impl<'a> SmallStrSet<'a> {
    #[inline]
    fn new() -> Self {
        Self::Small {
            buf: [""; 8],
            len: 0,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Small { len, .. } => *len == 0,
            Self::Large(set) => set.is_empty(),
        }
    }

    #[inline]
    fn insert(&mut self, s: &'a str) {
        match self {
            Self::Small { buf, len } => {
                let n = *len as usize;
                for &existing in &buf[..n] {
                    if existing.len() == s.len() && existing == s {
                        return;
                    }
                }
                if n < 8 {
                    buf[n] = s;
                    *len = (n + 1) as u8;
                } else {
                    let mut set = FxHashSet::with_capacity_and_hasher(16, Default::default());
                    for &existing in &buf[..] {
                        set.insert(existing);
                    }
                    set.insert(s);
                    *self = Self::Large(set);
                }
            }
            Self::Large(set) => {
                set.insert(s);
            }
        }
    }

    #[inline]
    fn contains(&self, s: &str) -> bool {
        match self {
            Self::Small { buf, len } => {
                let slen = s.len();
                for &existing in &buf[..*len as usize] {
                    if existing.len() == slen && existing == s {
                        return true;
                    }
                }
                false
            }
            Self::Large(set) => set.contains(s),
        }
    }
}

struct PyScope<'a> {
    parent: Option<usize>,
    bound: SmallStrSet<'a>,
    declared_outer: SmallStrSet<'a>,
}

/// Flat-storage stack of active binding-target scope lists, avoiding a heap
/// `Vec<usize>` allocation per `def`/`class`/comprehension frame.
struct BindingStack {
    data: Vec<usize>,
    starts: Vec<usize>,
}

impl BindingStack {
    fn new() -> Self {
        let mut starts = Vec::with_capacity(16);
        starts.push(0);
        Self {
            data: Vec::with_capacity(16),
            starts,
        }
    }

    #[inline]
    fn current(&self) -> &[usize] {
        let start = self.starts.last().copied().unwrap_or(0);
        &self.data[start..]
    }

    #[inline]
    fn push_isolated(&mut self, scope: usize) {
        self.starts.push(self.data.len());
        self.data.push(scope);
    }

    #[inline]
    fn push_blocked(&mut self) {
        self.starts.push(self.data.len());
    }

    #[inline]
    fn push_comprehension(&mut self, scope: usize) {
        let prev_start = self.starts.last().copied().unwrap_or(0);
        let prev_end = self.data.len();
        self.starts.push(prev_end);
        self.data.extend_from_within(prev_start..prev_end);
        self.data.push(scope);
    }

    #[inline]
    fn pop(&mut self) {
        if let Some(start) = self.starts.pop() {
            self.data.truncate(start);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExprCtx {
    None,
    Value,
    Type,
    Decorator,
    ClassBase,
}

struct BlockFrame {
    indent_level: usize,
    symbol_idx: Option<usize>,
    opened_scope: bool,
    opened_binding: bool,
}

/// Borrowed candidate reference collected during the single pass; converted to
/// owned `SymbolRef` in `finish()` only after local-variable filtering drops
/// shadowed locals (saving millions of `String` heap allocations).
struct RawRef<'a> {
    name: &'a str,
    line: u32,
    column: u32,
    kind: RefKind,
    /// Enclosing scope index, or `u32::MAX` for none / attribute access.
    enclosing: u32,
}

struct PyExtractor<'a> {
    src: &'a str,
    toks: &'a [Tok],
    pos: usize,
    symbols: Vec<Symbol>,
    raw_refs: Vec<RawRef<'a>>,
    imports: Vec<ImportStatement>,
    collect_imports: bool,
    scopes: Vec<PyScope<'a>>,
    open_scopes: Vec<usize>,
    binding_stack: BindingStack,
    blocks: Vec<BlockFrame>,
    indent_level: usize,
    /// Start position of the first `@decorator` immediately preceding a `def`/`class`.
    pending_decorator_start: Option<(usize, usize)>,
    /// Index of the last non-trivia token seen (for closing block spans on demand).
    last_tok_idx: Option<usize>,
}

impl<'a> PyExtractor<'a> {
    #[inline]
    fn peek(&self) -> Tok {
        self.toks[self.pos]
    }

    #[inline]
    fn peek_at(&self, offset: usize) -> Tok {
        let idx = (self.pos + offset).min(self.toks.len() - 1);
        self.toks[idx]
    }

    #[inline]
    fn advance(&mut self) -> Tok {
        let cur = self.pos;
        let t = self.toks[cur];
        if cur + 1 < self.toks.len() {
            self.pos = cur + 1;
        }
        if !matches!(
            t.kind,
            TokKind::Newline | TokKind::Indent | TokKind::Dedent | TokKind::Eof
        ) {
            self.last_tok_idx = Some(cur);
        }
        t
    }

    #[inline]
    fn last_tok_end_pos(&self) -> (usize, usize) {
        self.last_tok_idx
            .map_or((0, 0), |idx| self.toks[idx].end_pos(self.src))
    }

    #[inline]
    fn push_ref(&mut self, tok: Tok, kind: RefKind, is_attr: bool) {
        let name = tok.text(self.src);
        if name.is_empty() {
            return;
        }
        let enclosing = if is_attr {
            u32::MAX
        } else {
            self.open_scopes.last().map_or(u32::MAX, |&s| s as u32)
        };
        self.raw_refs.push(RawRef {
            name,
            line: tok.line,
            column: tok.col as u32,
            kind,
            enclosing,
        });
    }

    #[inline]
    fn bind_name(&mut self, name: &'a str) {
        for &s in self.binding_stack.current() {
            self.scopes[s].bound.insert(name);
        }
    }

    fn close_blocks_to(&mut self, target_indent: usize) {
        let mut cached_end: Option<(usize, usize)> = None;
        while self
            .blocks
            .last()
            .is_some_and(|b| b.indent_level >= target_indent)
        {
            let frame = self.blocks.pop().unwrap();
            if let Some(sym_idx) = frame.symbol_idx {
                if self.symbols[sym_idx].span.is_some() {
                    let (end_line, end_col) =
                        *cached_end.get_or_insert_with(|| self.last_tok_end_pos());
                    if let Some(span) = &mut self.symbols[sym_idx].span {
                        span.end_line = end_line;
                        span.end_column = end_col;
                    }
                }
            }
            if frame.opened_scope {
                self.open_scopes.pop();
            }
            if frame.opened_binding {
                self.binding_stack.pop();
            }
        }
    }

    fn run(&mut self) {
        loop {
            match self.peek().kind {
                TokKind::Eof => {
                    self.close_blocks_to(0);
                    break;
                }
                TokKind::Newline | TokKind::Semi => {
                    self.advance();
                }
                TokKind::Indent => {
                    self.advance();
                    self.indent_level += 1;
                }
                TokKind::Dedent => {
                    self.advance();
                    self.indent_level = self.indent_level.saturating_sub(1);
                    self.close_blocks_to(self.indent_level);
                    self.pending_decorator_start = None;
                }
                _ => {
                    self.parse_stmt();
                }
            }
        }
    }

    fn parse_stmt(&mut self) {
        let t = self.peek();
        match t.kind {
            TokKind::At => {
                if self.pending_decorator_start.is_none() {
                    self.pending_decorator_start = Some((t.line as usize, t.col as usize));
                }
                self.advance();
                self.scan_expr_until_stmt_end(ExprCtx::Decorator);
                return;
            }
            TokKind::Kw(PyKw::Async) => {
                let next = self.peek_at(1).kind;
                if next == TokKind::Kw(PyKw::Def) {
                    let async_tok = self.advance();
                    self.parse_def(Some(async_tok));
                    return;
                } else if next == TokKind::Kw(PyKw::For) {
                    self.pending_decorator_start = None;
                    self.advance();
                    self.parse_for();
                    return;
                } else if next == TokKind::Kw(PyKw::With) {
                    self.pending_decorator_start = None;
                    self.advance();
                    self.parse_with();
                    return;
                }
            }
            TokKind::Kw(PyKw::Def) => {
                self.parse_def(None);
                return;
            }
            TokKind::Kw(PyKw::Class) => {
                self.parse_class();
                return;
            }
            _ => {}
        }

        self.pending_decorator_start = None;

        match t.kind {
            TokKind::Kw(PyKw::Import) => self.parse_import(),
            TokKind::Kw(PyKw::From) => self.parse_from_import(),
            TokKind::Kw(PyKw::Global | PyKw::Nonlocal) => self.parse_global_nonlocal(),
            TokKind::Kw(PyKw::For) => self.parse_for(),
            TokKind::Kw(PyKw::With) => self.parse_with(),
            TokKind::Kw(PyKw::Except) => self.parse_except(),
            TokKind::Kw(PyKw::Raise) => {
                self.advance();
                self.scan_expr_until_stmt_end(ExprCtx::Type);
            }
            TokKind::Kw(PyKw::Return) => {
                self.advance();
                self.scan_expr_until_stmt_end(ExprCtx::Value);
            }
            TokKind::Kw(PyKw::Yield) => {
                self.advance();
                if self.peek().kind == TokKind::Kw(PyKw::From) {
                    self.advance();
                }
                self.scan_expr_until_stmt_end(ExprCtx::None);
            }
            TokKind::Kw(PyKw::If | PyKw::Elif | PyKw::While) => {
                self.advance();
                self.scan_until_colon_or_end(ExprCtx::None);
                if self.peek().kind == TokKind::Colon {
                    self.advance();
                }
            }
            TokKind::Kw(PyKw::Else | PyKw::Try | PyKw::Finally) => {
                self.advance();
                if self.peek().kind == TokKind::Colon {
                    self.advance();
                }
            }
            TokKind::Kw(PyKw::Pass | PyKw::Break | PyKw::Continue) => {
                self.advance();
            }
            TokKind::Kw(PyKw::Del | PyKw::Assert) => {
                self.advance();
                self.scan_expr_until_stmt_end(ExprCtx::None);
            }
            _ => self.parse_simple_or_assign_stmt(),
        }
    }

    fn parse_def(&mut self, async_tok: Option<Tok>) {
        let def_tok = self.advance(); // `def`
        let start_tok = async_tok.unwrap_or(def_tok);
        let span_start = self
            .pending_decorator_start
            .take()
            .unwrap_or((start_tok.line as usize, start_tok.col as usize));

        let sym_idx = if self.peek().kind == TokKind::Ident {
            let name_tok = self.advance();
            let name = name_tok.text(self.src);
            if !name.is_empty() {
                let idx = self.symbols.len();
                let (end_line, end_column) = name_tok.end_pos(self.src);
                self.symbols.push(Symbol {
                    name: name.to_string(),
                    symbol_type: SymbolType::Function,
                    line: name_tok.line as usize,
                    column: name_tok.col as usize,
                    is_definition: true,
                    container: None,
                    span: Some(Span {
                        start_line: span_start.0,
                        start_column: span_start.1,
                        end_line,
                        end_column,
                    }),
                });
                Some(idx)
            } else {
                None
            }
        } else {
            None
        };

        let scope_idx = self.scopes.len();
        self.scopes.push(PyScope {
            parent: self.open_scopes.last().copied(),
            bound: SmallStrSet::new(),
            declared_outer: SmallStrSet::new(),
        });

        // Parse parameter list `( ... )`.
        if self.peek().kind == TokKind::LParen {
            self.advance();
            self.parse_def_params(scope_idx);
        }

        // Optional return type annotation `-> Type`.
        if self.peek().kind == TokKind::Arrow {
            self.advance();
            self.scan_until_colon_or_end(ExprCtx::Type);
        }

        if self.peek().kind == TokKind::Colon {
            self.advance();
        }

        self.open_scopes.push(scope_idx);
        self.binding_stack.push_isolated(scope_idx);

        // Single-line body: `def foo(): return 1`
        if !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
            while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                if self.peek().kind == TokKind::Semi {
                    self.advance();
                    continue;
                }
                self.parse_stmt();
            }
            if let Some(idx) = sym_idx {
                let (end_line, end_col) = self.last_tok_end_pos();
                if let Some(span) = &mut self.symbols[idx].span {
                    span.end_line = end_line;
                    span.end_column = end_col;
                }
            }
            self.open_scopes.pop();
            self.binding_stack.pop();
        } else {
            self.blocks.push(BlockFrame {
                indent_level: self.indent_level,
                symbol_idx: sym_idx,
                opened_scope: true,
                opened_binding: true,
            });
        }
    }

    fn parse_def_params(&mut self, scope_idx: usize) {
        let mut depth = 1u32;
        let mut expect_param_name = true;
        while depth > 0 && self.peek().kind != TokKind::Eof {
            let t = self.peek();
            match t.kind {
                TokKind::RParen => {
                    self.advance();
                    depth -= 1;
                }
                TokKind::LParen => {
                    self.advance();
                    depth += 1;
                }
                TokKind::Comma if depth == 1 => {
                    self.advance();
                    expect_param_name = true;
                }
                TokKind::Star | TokKind::BinOp if depth == 1 && expect_param_name => {
                    self.advance();
                }
                TokKind::Ident if depth == 1 && expect_param_name => {
                    self.advance();
                    self.scopes[scope_idx].bound.insert(t.text(self.src));
                    expect_param_name = false;
                }
                TokKind::Colon if depth == 1 => {
                    self.advance();
                    expect_param_name = false;
                    self.scan_expr_until_delims(
                        ExprCtx::Type,
                        &[TokKind::Comma, TokKind::Eq, TokKind::RParen],
                    );
                }
                TokKind::Eq if depth == 1 => {
                    self.advance();
                    expect_param_name = false;
                    self.scan_expr_until_delims(ExprCtx::None, &[TokKind::Comma, TokKind::RParen]);
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    fn parse_class(&mut self) {
        let class_tok = self.advance(); // `class`
        let span_start = self
            .pending_decorator_start
            .take()
            .unwrap_or((class_tok.line as usize, class_tok.col as usize));

        let sym_idx = if self.peek().kind == TokKind::Ident {
            let name_tok = self.advance();
            let name = name_tok.text(self.src);
            if !name.is_empty() {
                let idx = self.symbols.len();
                let (end_line, end_column) = name_tok.end_pos(self.src);
                self.symbols.push(Symbol {
                    name: name.to_string(),
                    symbol_type: SymbolType::Class,
                    line: name_tok.line as usize,
                    column: name_tok.col as usize,
                    is_definition: true,
                    container: None,
                    span: Some(Span {
                        start_line: span_start.0,
                        start_column: span_start.1,
                        end_line,
                        end_column,
                    }),
                });
                Some(idx)
            } else {
                None
            }
        } else {
            None
        };

        // Optional `(superclasses)`.
        if self.peek().kind == TokKind::LParen {
            self.advance();
            self.scan_arg_list(true);
        }

        if self.peek().kind == TokKind::Colon {
            self.advance();
        }

        self.binding_stack.push_blocked();

        // Single-line body: `class Foo: pass`
        if !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
            while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                if self.peek().kind == TokKind::Semi {
                    self.advance();
                    continue;
                }
                self.parse_stmt();
            }
            if let Some(idx) = sym_idx {
                let (end_line, end_col) = self.last_tok_end_pos();
                if let Some(span) = &mut self.symbols[idx].span {
                    span.end_line = end_line;
                    span.end_column = end_col;
                }
            }
            self.binding_stack.pop();
        } else {
            self.blocks.push(BlockFrame {
                indent_level: self.indent_level,
                symbol_idx: sym_idx,
                opened_scope: false,
                opened_binding: true,
            });
        }
    }

    fn parse_import(&mut self) {
        let kw = self.advance();
        let line = kw.line as usize;
        loop {
            let start = self.peek().start as usize;
            let mut end = start;
            while matches!(self.peek().kind, TokKind::Ident | TokKind::Dot) {
                let t = self.advance();
                end = t.end as usize;
            }
            if self.collect_imports && end > start {
                self.imports.push(ImportStatement {
                    path: self.src[start..end].to_string(),
                    line,
                    import_type: ImportType::Python,
                });
            }
            if self.peek().kind == TokKind::Kw(PyKw::As) {
                self.advance();
                if self.peek().kind == TokKind::Ident {
                    self.advance();
                }
            }
            if self.peek().kind == TokKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.skip_to_stmt_end();
    }

    fn parse_from_import(&mut self) {
        let kw = self.advance();
        let line = kw.line as usize;
        // Relative dots + dotted module name.
        let mut module = String::new();
        while matches!(self.peek().kind, TokKind::Dot | TokKind::Ident) {
            let t = self.advance();
            module.push_str(t.text(self.src));
        }
        if self.peek().kind != TokKind::Kw(PyKw::Import) {
            self.skip_to_stmt_end();
            return;
        }
        self.advance(); // `import`

        if self.peek().kind == TokKind::Star {
            self.advance();
            if self.collect_imports && !module.is_empty() {
                self.imports.push(ImportStatement {
                    path: module,
                    line,
                    import_type: ImportType::Python,
                });
            }
            self.skip_to_stmt_end();
            return;
        }

        let in_parens = if self.peek().kind == TokKind::LParen {
            self.advance();
            true
        } else {
            false
        };

        let mut names: Vec<&'a str> = Vec::new();
        loop {
            match self.peek().kind {
                TokKind::Ident => {
                    let t = self.advance();
                    names.push(t.text(self.src));
                    if self.peek().kind == TokKind::Kw(PyKw::As) {
                        self.advance();
                        if self.peek().kind == TokKind::Ident {
                            self.advance();
                        }
                    }
                    if self.peek().kind == TokKind::Comma {
                        self.advance();
                    } else {
                        break;
                    }
                }
                TokKind::RParen if in_parens => {
                    self.advance();
                    break;
                }
                _ => break,
            }
        }
        if in_parens && self.peek().kind == TokKind::RParen {
            self.advance();
        }
        if self.collect_imports && !module.is_empty() {
            let sep = if module.ends_with('.') { "" } else { "." };
            if names.is_empty() {
                self.imports.push(ImportStatement {
                    path: module,
                    line,
                    import_type: ImportType::Python,
                });
            } else {
                for n in names {
                    self.imports.push(ImportStatement {
                        path: format!("{module}{sep}{n}"),
                        line,
                        import_type: ImportType::Python,
                    });
                }
            }
        }
        self.skip_to_stmt_end();
    }

    fn parse_global_nonlocal(&mut self) {
        self.advance();
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            let t = self.advance();
            if t.kind == TokKind::Ident {
                let name = t.text(self.src);
                for &s in self.binding_stack.current() {
                    self.scopes[s].declared_outer.insert(name);
                }
            }
        }
    }

    fn parse_for(&mut self) {
        self.advance(); // `for`
                        // Bind target names before `in`.
        let mut depth = 0u32;
        let mut after_dot = false;
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            let t = self.peek();
            if depth == 0 && t.kind == TokKind::Kw(PyKw::In) {
                self.advance();
                break;
            }
            self.advance();
            match t.kind {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                    depth += 1;
                    after_dot = false;
                }
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    after_dot = false;
                }
                TokKind::Dot => after_dot = true,
                TokKind::Ident if !after_dot => {
                    // Only bind bare identifiers (not `obj.attr` or `arr[i]` base/index).
                    let next = self.peek().kind;
                    if next != TokKind::Dot && next != TokKind::LBracket {
                        self.bind_name(t.text(self.src));
                    }
                    after_dot = false;
                }
                _ => after_dot = false,
            }
        }
        self.scan_until_colon_or_end(ExprCtx::None);
        if self.peek().kind == TokKind::Colon {
            self.advance();
        }
    }

    fn parse_with(&mut self) {
        self.advance(); // `with`
        let mut depth = 0u32;
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            let t = self.peek();
            if depth == 0 && t.kind == TokKind::Colon {
                self.advance();
                break;
            }
            if depth == 0 && t.kind == TokKind::Kw(PyKw::As) {
                self.advance();
                self.bind_target_until(&[TokKind::Comma, TokKind::Colon, TokKind::RParen]);
                continue;
            }
            if matches!(
                t.kind,
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace
            ) {
                depth += 1;
                self.advance();
                continue;
            }
            if matches!(
                t.kind,
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace
            ) {
                depth = depth.saturating_sub(1);
                self.advance();
                continue;
            }
            self.scan_one_expr_piece(ExprCtx::None);
        }
    }

    fn parse_except(&mut self) {
        self.advance(); // `except`
        if self.peek().kind == TokKind::Star {
            self.advance(); // Python 3.11 `except*`
        }
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            let t = self.peek();
            if t.kind == TokKind::Colon {
                self.advance();
                break;
            }
            if t.kind == TokKind::Kw(PyKw::As) {
                self.advance();
                if self.peek().kind == TokKind::Ident {
                    let alias = self.advance();
                    self.bind_name(alias.text(self.src));
                }
                continue;
            }
            self.scan_one_expr_piece(ExprCtx::Type);
        }
    }

    fn bind_target_until(&mut self, stops: &[TokKind]) {
        let mut depth = 0u32;
        let mut after_dot = false;
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            let t = self.peek();
            if depth == 0 && stops.contains(&t.kind) {
                break;
            }
            self.advance();
            match t.kind {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                    depth += 1;
                    after_dot = false;
                }
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                    after_dot = false;
                }
                TokKind::Dot => after_dot = true,
                TokKind::Ident if !after_dot => {
                    let next = self.peek().kind;
                    if next != TokKind::Dot && next != TokKind::LBracket {
                        self.bind_name(t.text(self.src));
                    }
                    after_dot = false;
                }
                _ => after_dot = false,
            }
        }
    }

    fn parse_simple_or_assign_stmt(&mut self) {
        // Look ahead to the end of this simple statement (at depth 0) to see if
        // it is an assignment (`=`, `: T =`, `+=`).
        let stmt_start = self.pos;
        let mut depth = 0u32;
        let mut first_eq: Option<usize> = None;
        let mut first_aug: Option<usize> = None;
        let mut first_colon: Option<usize> = None;
        let mut idx = stmt_start;
        while idx < self.toks.len() {
            let k = self.toks[idx].kind;
            if depth == 0 && matches!(k, TokKind::Newline | TokKind::Semi | TokKind::Eof) {
                break;
            }
            match k {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                TokKind::Eq if depth == 0 && first_eq.is_none() => first_eq = Some(idx),
                TokKind::AugEq if depth == 0 && first_aug.is_none() => first_aug = Some(idx),
                TokKind::Colon if depth == 0 && first_colon.is_none() => first_colon = Some(idx),
                _ => {}
            }
            idx += 1;
        }
        let stmt_end = idx;

        if let Some(eq_idx) = first_eq {
            // Module-level constant definition: `IDENT = ...` or `IDENT: Type = ...`
            let is_top_level = self.blocks.is_empty() && self.indent_level == 0;
            let lhs_end = first_colon.filter(|&c| c < eq_idx).unwrap_or(eq_idx);
            if is_top_level
                && lhs_end == stmt_start + 1
                && self.toks[stmt_start].kind == TokKind::Ident
            {
                let name_tok = self.toks[stmt_start];
                let end_tok = if stmt_end > stmt_start {
                    self.toks[stmt_end - 1]
                } else {
                    name_tok
                };
                let (end_line, end_column) = end_tok.end_pos(self.src);
                self.symbols.push(Symbol {
                    name: name_tok.text(self.src).to_string(),
                    symbol_type: SymbolType::Constant,
                    line: name_tok.line as usize,
                    column: name_tok.col as usize,
                    is_definition: true,
                    container: None,
                    span: Some(Span {
                        start_line: name_tok.line as usize,
                        start_column: name_tok.col as usize,
                        end_line,
                        end_column,
                    }),
                });
            }

            // Scan LHS target(s) — bind bare target names, scan subscripts/attributes
            // (suppressing assignment-target attribute refs), scan optional `: Type`.
            self.scan_assign_target(lhs_end);
            if let Some(colon_idx) = first_colon.filter(|&c| c < eq_idx) {
                self.pos = colon_idx + 1;
                self.scan_range(eq_idx, ExprCtx::Type);
            }
            self.pos = eq_idx + 1;
            // Handle chained assignments `a = b = expr`: bind intermediate targets.
            self.scan_rhs_with_chained_eq(stmt_end);
            self.pos = stmt_end;
            return;
        }

        if let Some(aug_idx) = first_aug {
            self.scan_assign_target(aug_idx);
            self.pos = aug_idx + 1;
            self.scan_range(stmt_end, ExprCtx::Value);
            self.pos = stmt_end;
            return;
        }

        // Annotated declaration without value: `x: Type` or `self.attr: Type`
        if let Some(colon_idx) = first_colon {
            let has_lambda = self.toks[stmt_start..colon_idx]
                .iter()
                .any(|t| t.kind == TokKind::Kw(PyKw::Lambda));
            if !has_lambda {
                self.scan_assign_target(colon_idx);
                self.pos = colon_idx + 1;
                self.scan_range(stmt_end, ExprCtx::Type);
                self.pos = stmt_end;
                return;
            }
        }

        // Plain expression statement.
        self.scan_range(stmt_end, ExprCtx::None);
        self.pos = stmt_end;
    }

    fn scan_rhs_with_chained_eq(&mut self, stmt_end: usize) {
        let mut depth = 0u32;
        let mut next_eq = None;
        for idx in self.pos..stmt_end {
            match self.toks[idx].kind {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                TokKind::Eq if depth == 0 => {
                    next_eq = Some(idx);
                    break;
                }
                _ => {}
            }
        }
        if let Some(eq_idx) = next_eq {
            self.scan_assign_target(eq_idx);
            self.pos = eq_idx + 1;
            self.scan_rhs_with_chained_eq(stmt_end);
        } else {
            self.scan_range(stmt_end, ExprCtx::Value);
        }
    }

    fn scan_assign_target(&mut self, end: usize) {
        // Bind bare target identifiers; skip attribute refs on assignment target,
        // still scan calls/subscripts/intermediate attributes inside LHS targets.
        while self.pos < end {
            let t = self.advance();
            match t.kind {
                TokKind::Ident => {
                    let next = if self.pos < end {
                        self.toks[self.pos].kind
                    } else {
                        TokKind::Eof
                    };
                    if matches!(next, TokKind::Dot | TokKind::LBracket | TokKind::LParen) {
                        // `obj.attr = ...`, `arr[i] = ...`, `fn().attr = ...`: base is NOT bound!
                        if next == TokKind::LParen {
                            self.push_ref(t, RefKind::Call, false);
                        } else if next == TokKind::LBracket
                            || t.text(self.src)
                                .as_bytes()
                                .first()
                                .is_some_and(u8::is_ascii_uppercase)
                        {
                            self.push_ref(t, RefKind::Type, false);
                        }
                        while self.pos < end {
                            if self.toks[self.pos].kind == TokKind::Dot {
                                self.advance();
                                if self.pos < end && self.toks[self.pos].kind == TokKind::Ident {
                                    let attr = self.advance();
                                    let after = if self.pos < end {
                                        self.toks[self.pos].kind
                                    } else {
                                        TokKind::Eof
                                    };
                                    if after == TokKind::LParen {
                                        self.push_ref(attr, RefKind::Call, true);
                                    } else if after == TokKind::Dot || after == TokKind::LBracket {
                                        // Intermediate `.a.b = ...` or `.a[k] = ...`: `.a` IS an attribute read.
                                        self.push_ref(attr, RefKind::Attribute, true);
                                    }
                                }
                            } else if self.toks[self.pos].kind == TokKind::LParen {
                                self.advance();
                                self.scan_arg_list(false);
                            } else if self.toks[self.pos].kind == TokKind::LBracket {
                                self.advance();
                                self.scan_bracket_or_comp(TokKind::RBracket, ExprCtx::Type);
                            } else {
                                break;
                            }
                        }
                    } else {
                        self.bind_name(t.text(self.src));
                    }
                }
                TokKind::LParen | TokKind::LBracket => {
                    // Tuple/list unpacking: keep descending!
                }
                _ => {}
            }
        }
    }

    fn scan_expr_until_stmt_end(&mut self, ctx: ExprCtx) {
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            self.scan_one_expr_piece(ctx);
        }
    }

    fn scan_until_colon_or_end(&mut self, ctx: ExprCtx) {
        while !matches!(
            self.peek().kind,
            TokKind::Colon | TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            self.scan_one_expr_piece(ctx);
        }
    }

    fn scan_expr_until_delims(&mut self, ctx: ExprCtx, delims: &[TokKind]) {
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            if delims.contains(&self.peek().kind) {
                break;
            }
            self.scan_one_expr_piece(ctx);
        }
    }

    fn scan_range(&mut self, end: usize, ctx: ExprCtx) {
        while self.pos < end {
            self.scan_one_expr_piece_bounded(ctx, end);
        }
    }

    #[inline]
    fn scan_one_expr_piece(&mut self, ctx: ExprCtx) {
        self.scan_one_expr_piece_bounded(ctx, self.toks.len());
    }

    fn scan_one_expr_piece_bounded(&mut self, ctx: ExprCtx, limit: usize) {
        if self.pos >= limit {
            return;
        }
        let t = self.peek();
        match t.kind {
            TokKind::Kw(PyKw::Lambda) => {
                self.advance();
                let scope_idx = self.scopes.len();
                self.scopes.push(PyScope {
                    parent: self.open_scopes.last().copied(),
                    bound: SmallStrSet::new(),
                    declared_outer: SmallStrSet::new(),
                });
                let mut expect_param = true;
                while self.pos < limit && self.peek().kind != TokKind::Colon {
                    let p = self.advance();
                    match p.kind {
                        TokKind::Comma => expect_param = true,
                        TokKind::Star | TokKind::BinOp if expect_param => {}
                        TokKind::Ident if expect_param => {
                            self.scopes[scope_idx].bound.insert(p.text(self.src));
                            expect_param = false;
                        }
                        TokKind::Eq => {
                            expect_param = false;
                            self.scan_expr_until_delims(
                                ExprCtx::Value,
                                &[TokKind::Comma, TokKind::Colon],
                            );
                        }
                        _ => {}
                    }
                }
                if self.pos < limit && self.peek().kind == TokKind::Colon {
                    self.advance();
                }
                self.open_scopes.push(scope_idx);
                self.binding_stack.push_isolated(scope_idx);
                self.scan_expr_until_delims(
                    ExprCtx::None,
                    &[
                        TokKind::Comma,
                        TokKind::RParen,
                        TokKind::RBracket,
                        TokKind::RBrace,
                    ],
                );
                self.open_scopes.pop();
                self.binding_stack.pop();
            }
            TokKind::LParen => {
                self.advance();
                self.scan_bracket_or_comp(TokKind::RParen, ExprCtx::Value);
            }
            TokKind::LBracket => {
                self.advance();
                self.scan_bracket_or_comp(TokKind::RBracket, ExprCtx::Value);
            }
            TokKind::LBrace => {
                let is_finterp = self.pos > 0
                    && matches!(self.toks[self.pos - 1].kind, TokKind::Str | TokKind::RBrace);
                self.advance();
                self.scan_bracket_or_comp(
                    TokKind::RBrace,
                    if is_finterp {
                        ExprCtx::None
                    } else {
                        ExprCtx::Value
                    },
                );
            }
            TokKind::Ident => {
                self.advance();
                let next = if self.pos < limit {
                    self.peek().kind
                } else {
                    TokKind::Eof
                };
                if next == TokKind::ColonEq {
                    // Walrus operator `(x := expr)`
                    self.bind_name(t.text(self.src));
                    self.advance();
                    return;
                }
                if next == TokKind::LParen {
                    self.push_ref(t, RefKind::Call, false);
                    self.advance();
                    self.scan_arg_list(false);
                    self.scan_postfix_chain(limit);
                    return;
                }
                if next == TokKind::Dot {
                    // `obj.attr` chain
                    let is_dec_chain = ctx == ExprCtx::Decorator && !self.chain_ends_in_call(limit);
                    if is_dec_chain {
                        self.push_ref(t, RefKind::Call, false);
                    } else if t
                        .text(self.src)
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_uppercase)
                    {
                        self.push_ref(t, RefKind::Type, false);
                    }
                    self.scan_postfix_chain_dec(limit, ctx == ExprCtx::Decorator);
                    return;
                }
                if next == TokKind::LBracket {
                    self.push_ref(t, RefKind::Type, false);
                    self.advance();
                    self.scan_bracket_or_comp(TokKind::RBracket, ExprCtx::Type);
                    self.scan_postfix_chain(limit);
                    return;
                }

                // Bare identifier: decide kind from surrounding operator or context.
                let is_unary_not = self.pos >= 2
                    && self.toks[self.pos - 2].kind == TokKind::Kw(PyKw::Not)
                    && !(self.pos >= 3 && self.toks[self.pos - 3].kind == TokKind::Kw(PyKw::Is));
                let kind = if is_unary_not {
                    None
                } else if matches!(next, TokKind::BinOp | TokKind::Star) || self.prev_is_binop() {
                    Some(RefKind::Type)
                } else if matches!(
                    next,
                    TokKind::CmpOp
                        | TokKind::Kw(
                            PyKw::And
                                | PyKw::Or
                                | PyKw::Is
                                | PyKw::In
                                | PyKw::Not
                                | PyKw::If
                                | PyKw::Else
                        )
                ) || self.prev_is_value_op()
                {
                    Some(RefKind::Value)
                } else {
                    match ctx {
                        ExprCtx::Decorator => Some(RefKind::Call),
                        ExprCtx::Type | ExprCtx::ClassBase => Some(RefKind::Type),
                        ExprCtx::Value => Some(RefKind::Value),
                        ExprCtx::None => None,
                    }
                };
                if let Some(k) = kind {
                    self.push_ref(t, k, false);
                }
            }
            _ => {
                self.advance();
            }
        }
    }

    /// Check whether a `.attr.attr...` chain starting at `self.pos` is called (`(...)`).
    fn chain_ends_in_call(&self, limit: usize) -> bool {
        let mut idx = self.pos;
        while idx + 1 < limit
            && self.toks[idx].kind == TokKind::Dot
            && self.toks[idx + 1].kind == TokKind::Ident
        {
            idx += 2;
        }
        idx < limit && self.toks[idx].kind == TokKind::LParen
    }

    #[inline]
    fn prev_is_binop(&self) -> bool {
        if self.pos < 2 {
            return false;
        }
        match self.toks[self.pos - 2].kind {
            TokKind::BinOp => true,
            // Distinguish binary `a * b` from unary splat `f(*args)` / `[*xs]`.
            TokKind::Star => {
                self.pos >= 3
                    && matches!(
                        self.toks[self.pos - 3].kind,
                        TokKind::Ident
                            | TokKind::Num
                            | TokKind::Str
                            | TokKind::RParen
                            | TokKind::RBracket
                    )
            }
            _ => false,
        }
    }

    #[inline]
    fn prev_is_value_op(&self) -> bool {
        if self.pos < 2 {
            return false;
        }
        match self.toks[self.pos - 2].kind {
            TokKind::CmpOp | TokKind::Kw(PyKw::And | PyKw::Or | PyKw::Is | PyKw::Else) => true,
            TokKind::Kw(PyKw::Not) => {
                // `is not X` is a comparison operator; unary `not X` is not.
                self.pos >= 3 && self.toks[self.pos - 3].kind == TokKind::Kw(PyKw::Is)
            }
            TokKind::Kw(PyKw::If) => {
                // `if` is only a Value operator in a ternary `a if cond else b`,
                // never at the start of an `if cond:` statement.
                self.pos >= 3
                    && !matches!(
                        self.toks[self.pos - 3].kind,
                        TokKind::Newline | TokKind::Indent | TokKind::Dedent | TokKind::Semi
                    )
            }
            TokKind::Kw(PyKw::In) => {
                // `in` is a comparison operator (`x in xs`), NOT a `for x in xs:` header.
                let mut i = self.pos - 2;
                let mut depth = 0u32;
                while i > 0 {
                    i -= 1;
                    match self.toks[i].kind {
                        TokKind::RParen | TokKind::RBracket | TokKind::RBrace => depth += 1,
                        TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                            if depth == 0 {
                                return true;
                            }
                            depth -= 1;
                        }
                        TokKind::Newline | TokKind::Indent | TokKind::Dedent | TokKind::Semi
                            if depth == 0 =>
                        {
                            return true;
                        }
                        TokKind::Kw(PyKw::For) if depth == 0 => return false,
                        _ => {}
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn scan_postfix_chain(&mut self, limit: usize) {
        self.scan_postfix_chain_dec(limit, false);
    }

    fn scan_postfix_chain_dec(&mut self, limit: usize, is_decorator: bool) {
        while self.pos < limit {
            match self.peek().kind {
                TokKind::Dot => {
                    self.advance();
                    if self.pos < limit && self.peek().kind == TokKind::Ident {
                        let attr = self.advance();
                        let next = if self.pos < limit {
                            self.peek().kind
                        } else {
                            TokKind::Eof
                        };
                        let is_call = next == TokKind::LParen
                            || (is_decorator && next != TokKind::Dot && next != TokKind::LBracket);
                        self.push_ref(
                            attr,
                            if is_call {
                                RefKind::Call
                            } else {
                                RefKind::Attribute
                            },
                            true,
                        );
                    }
                }
                TokKind::LParen => {
                    self.advance();
                    self.scan_arg_list(false);
                }
                TokKind::LBracket => {
                    self.advance();
                    self.scan_bracket_or_comp(TokKind::RBracket, ExprCtx::Type);
                }
                _ => break,
            }
        }
    }

    fn scan_arg_list(&mut self, is_class_bases: bool) {
        if !is_class_bases {
            // Single-argument generator expression `f(expr for x in iter)`:
            // bind comprehension targets before scanning the element expression.
            let mut idx = self.pos;
            let mut depth = 0u32;
            let mut has_gen_for = false;
            while idx < self.toks.len() {
                let k = self.toks[idx].kind;
                if k == TokKind::Eof || (depth == 0 && k == TokKind::RParen) {
                    break;
                }
                match k {
                    TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                    TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                        depth = depth.saturating_sub(1);
                    }
                    TokKind::Kw(PyKw::For) if depth == 0 => {
                        has_gen_for = true;
                        break;
                    }
                    _ => {}
                }
                idx += 1;
            }
            if has_gen_for {
                self.scan_bracket_or_comp(TokKind::RParen, ExprCtx::Value);
                return;
            }
        }
        let base_ctx = if is_class_bases {
            ExprCtx::ClassBase
        } else {
            ExprCtx::Value
        };
        while !matches!(self.peek().kind, TokKind::RParen | TokKind::Eof) {
            // Keyword argument `key = val`: skip `key =`, scan `val` as Value.
            if self.peek().kind == TokKind::Ident && self.peek_at(1).kind == TokKind::Eq {
                self.advance(); // key
                self.advance(); // `=`
                self.scan_expr_until_delims(ExprCtx::Value, &[TokKind::Comma, TokKind::RParen]);
            } else {
                self.scan_one_expr_piece(base_ctx);
            }
        }
        if self.peek().kind == TokKind::RParen {
            self.advance();
        }
    }

    /// Scan inside `(...)`, `[...]`, `{...}`, detecting comprehensions (`for ... in`)
    /// at depth 0 so comprehension variables shadow references in the element expression.
    fn scan_bracket_or_comp(&mut self, close: TokKind, elem_ctx: ExprCtx) {
        let start = self.pos;
        // Scan forward at depth 0 to locate matching close and any comprehension `for`.
        let mut depth = 0u32;
        let mut comp_fors: Vec<usize> = Vec::new();
        let mut end = start;
        while end < self.toks.len() {
            let k = self.toks[end].kind;
            if k == TokKind::Eof {
                break;
            }
            if depth == 0 && k == close {
                break;
            }
            match k {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                TokKind::Kw(PyKw::For) if depth == 0 => comp_fors.push(end),
                _ => {}
            }
            end += 1;
        }

        let opened_comp = !comp_fors.is_empty();
        if opened_comp {
            let scope_idx = self.scopes.len();
            self.scopes.push(PyScope {
                parent: self.open_scopes.last().copied(),
                bound: SmallStrSet::new(),
                declared_outer: SmallStrSet::new(),
            });
            self.open_scopes.push(scope_idx);
            self.binding_stack.push_comprehension(scope_idx);
            // Pre-bind all comprehension `for` targets so the leading element
            // expression sees them in scope (matching Python & `fast_walk.rs`).
            for &for_idx in &comp_fors {
                let mut j = for_idx + 1;
                let mut d = 0u32;
                let mut after_dot = false;
                while j < end {
                    let t = self.toks[j];
                    if d == 0 && t.kind == TokKind::Kw(PyKw::In) {
                        break;
                    }
                    match t.kind {
                        TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                            d += 1;
                            after_dot = false;
                        }
                        TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                            d = d.saturating_sub(1);
                            after_dot = false;
                        }
                        TokKind::Dot => after_dot = true,
                        TokKind::Ident if !after_dot => {
                            let next = if j + 1 < end {
                                self.toks[j + 1].kind
                            } else {
                                TokKind::Eof
                            };
                            if next != TokKind::Dot && next != TokKind::LBracket {
                                self.scopes[scope_idx].bound.insert(t.text(self.src));
                            }
                            after_dot = false;
                        }
                        _ => after_dot = false,
                    }
                    j += 1;
                }
            }
        }

        // Scan contents, skipping `for <target> in` target tokens so targets
        // aren't emitted as references.
        let is_dict = close == TokKind::RBrace;
        let mut cur_ctx = elem_ctx;
        while self.pos < end {
            if opened_comp && self.peek().kind == TokKind::Kw(PyKw::For) {
                cur_ctx = ExprCtx::None;
                self.advance();
                let mut d = 0u32;
                while self.pos < end {
                    let k = self.peek().kind;
                    if d == 0 && k == TokKind::Kw(PyKw::In) {
                        self.advance();
                        break;
                    }
                    if matches!(k, TokKind::LParen | TokKind::LBracket | TokKind::LBrace) {
                        d += 1;
                    } else if matches!(k, TokKind::RParen | TokKind::RBracket | TokKind::RBrace) {
                        d = d.saturating_sub(1);
                    }
                    self.advance();
                }
                continue;
            }
            if is_dict && self.peek().kind == TokKind::Colon {
                self.advance();
                self.scan_expr_until_delims(
                    ExprCtx::Value,
                    &[TokKind::Comma, TokKind::RBrace, TokKind::Kw(PyKw::For)],
                );
                continue;
            }
            self.scan_one_expr_piece_bounded(cur_ctx, end);
        }
        self.pos = end;
        if self.peek().kind == close {
            self.advance();
        }
        if opened_comp {
            self.open_scopes.pop();
            self.binding_stack.pop();
        }
    }

    fn skip_to_stmt_end(&mut self) {
        while !matches!(
            self.peek().kind,
            TokKind::Newline | TokKind::Semi | TokKind::Eof
        ) {
            self.advance();
        }
    }

    fn finish(mut self) -> (Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>) {
        // Filter out references shadowed by local variables, allocating owned
        // `SymbolRef::name` strings only for references that survive filtering.
        let mut refs = Vec::with_capacity(self.raw_refs.len());
        for r in self.raw_refs {
            let mut is_local = false;
            let mut at = if r.enclosing == u32::MAX {
                None
            } else {
                Some(r.enclosing as usize)
            };
            while let Some(i) = at {
                let scope = &self.scopes[i];
                if scope.bound.contains(r.name)
                    && (scope.declared_outer.is_empty() || !scope.declared_outer.contains(r.name))
                {
                    is_local = true;
                    break;
                }
                at = scope.parent;
            }
            if !is_local {
                refs.push(SymbolRef {
                    name: r.name.to_string(),
                    line: r.line,
                    column: r.column,
                    kind: r.kind,
                });
            }
        }
        if !self.symbols.is_sorted_by_key(|s| s.line) {
            self.symbols.sort_by_key(|s| s.line);
        }
        super::scope::link(&mut self.symbols);
        if !refs.is_sorted_by_key(|r| (r.line, r.column)) {
            refs.sort_by_key(|r| (r.line, r.column));
        }
        if !self.imports.is_sorted_by_key(|i| i.line) {
            self.imports.sort_by_key(|i| i.line);
        }
        (self.symbols, self.imports, refs)
    }
}

/// Extract Python definitions (with spans & containers), imports, and
/// local-filtered references without invoking tree-sitter.
/// Returns `None` on malformed syntax so the caller falls back to tree-sitter.
pub(super) fn extract_python_source(
    source: &str,
    collect_imports: bool,
) -> Option<(Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>)> {
    thread_local! {
        static TOKS: std::cell::RefCell<Vec<Tok>> = std::cell::RefCell::new(Vec::with_capacity(2048));
    }
    TOKS.with(|cell| {
        let mut toks = cell.borrow_mut();
        lex_python(source, &mut toks)?;
        let mut ex = PyExtractor {
            src: source,
            toks: &toks,
            pos: 0,
            symbols: Vec::new(),
            raw_refs: Vec::new(),
            imports: Vec::new(),
            collect_imports,
            scopes: Vec::new(),
            open_scopes: Vec::new(),
            binding_stack: BindingStack::new(),
            blocks: Vec::new(),
            indent_level: 0,
            pending_decorator_start: None,
            last_tok_idx: None,
        };
        ex.run();
        let res = ex.finish();
        if toks.capacity() > 65_536 {
            *toks = Vec::with_capacity(2048);
        }
        Some(res)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_py_fast_parity_with_tree_sitter() {
        let src = r#"
import os, sys as system
from .models import Field, Model as BaseModel

MAX_RETRIES = 3

@decorator
class Worker(BaseModel):
    def __init__(self, name: str) -> None:
        self.name = name

    async def run(self, task: Field) -> int:
        local_val = helper(task)
        return os.getpid() + local_val

def helper(arg):
    return MAX_RETRIES
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_python_source(src, true).expect("valid Python should take fast path");

        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("test.py"));
        let (ts_syms, ts_imps, ts_refs) = extractor.extract_all_with_refs_tree_sitter(src).unwrap();

        let sym_keys = |v: &[Symbol]| -> Vec<_> {
            v.iter()
                .map(|s| {
                    (
                        s.name.clone(),
                        s.symbol_type,
                        s.line,
                        s.container.clone(),
                        s.span,
                    )
                })
                .collect()
        };
        assert_eq!(sym_keys(&fast_syms), sym_keys(&ts_syms));
        assert_eq!(fast_imps.len(), ts_imps.len());
        assert_eq!(fast_refs, ts_refs);
    }

    #[test]
    fn test_py_fast_malformed_falls_back_cleanly() {
        // Unclosed paren forces fast lexer to return None for tree-sitter fallback.
        assert!(extract_python_source("def broken(a, b:\n    pass\n", true).is_none());
        // Unclosed triple-quoted string.
        assert!(extract_python_source("x = \"\"\"unterminated", true).is_none());
    }

    #[test]
    fn test_py_fast_fstring_and_edge_refs_parity_with_tree_sitter() {
        let src = r#"
class Handler:
    def log_exception(self, ctx, exc_info, default=UNSET):
        self.last_eta: float
        self.logger.error(
            f"Exception on {ctx.request.path} [{ctx.request.method}]",
            exc_info=exc_info,
        )
        session["user_id"] = ctx.user["id"]
        click.get_current_context().meta[LANG_KEY] = default
        if default is not UNSET:
            msg = ", ".join(repr(x) for x in items)
            if not current_app or current_app.ready():
                return msg
        yield default
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_python_source(src, true).expect("valid Python should take fast path");
        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("edge.py"));
        let (ts_syms, ts_imps, ts_refs) = extractor.extract_all_with_refs_tree_sitter(src).unwrap();

        let sym_keys = |v: &[Symbol]| -> Vec<_> {
            v.iter()
                .map(|s| (s.name.clone(), s.symbol_type, s.line, s.container.clone()))
                .collect()
        };
        assert_eq!(sym_keys(&fast_syms), sym_keys(&ts_syms));
        assert_eq!(fast_imps.len(), ts_imps.len());
        assert_eq!(fast_refs, ts_refs);
    }

    #[test]
    fn test_py_fast_large_scope_and_multiline_spans_parity() {
        let src = r#"
DOC = """line one
line two
line three"""

def many_locals(p1, p2, p3, p4, p5, p6, p7, p8, p9, p10):
    global SHARED_STATE
    l1 = p1 + p2
    l2 = p3 + p4 + p5 + p6 + p7 + p8 + p9 + p10
    SHARED_STATE = helper_fn(l1, l2)
    return """multi
line
end"""
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_python_source(src, true).expect("valid Python should take fast path");
        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("large.py"));
        let (ts_syms, ts_imps, ts_refs) = extractor.extract_all_with_refs_tree_sitter(src).unwrap();

        let sym_keys = |v: &[Symbol]| -> Vec<_> {
            v.iter()
                .map(|s| {
                    (
                        s.name.clone(),
                        s.symbol_type,
                        s.line,
                        s.container.clone(),
                        s.span,
                    )
                })
                .collect()
        };
        assert_eq!(sym_keys(&fast_syms), sym_keys(&ts_syms));
        assert_eq!(fast_imps.len(), ts_imps.len());
        assert_eq!(fast_refs, ts_refs);
    }
}
