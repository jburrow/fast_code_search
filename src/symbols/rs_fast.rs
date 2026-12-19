//! Native zero-AST single-pass Rust symbol, reference, and import extractor.
//!
//! Replaces tree-sitter's GLR parser + tree walk (and nested macro-body
//! re-parses) on valid Rust files with a direct byte-level lexer and
//! single-pass structural scanner (~50x faster). On malformed input (unclosed
//! strings/comments, unbalanced delimiters) returns `None` so the caller
//! transparently falls back to tree-sitter.

use super::extractor::{ImportStatement, ImportType, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::FxHashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsKw {
    Pub,
    Fn,
    Struct,
    Enum,
    Union,
    Trait,
    Impl,
    Type,
    Mod,
    Use,
    Const,
    Static,
    Mut,
    Async,
    Unsafe,
    Extern,
    Default,
    Where,
    For,
    As,
    In,
    Let,
    If,
    Else,
    Match,
    While,
    Loop,
    Return,
    Break,
    Continue,
    Move,
    Ref,
    Dyn,
    Crate,
    Super,
    SelfLower,
    SelfUpper,
    True,
    False,
    MacroRules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Kw(RsKw),
    Lifetime,
    Num,
    Str,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Lt,
    Gt,
    ColonColon,
    Colon,
    Semi,
    Comma,
    Dot,
    Arrow,
    FatArrow,
    Bang,
    Hash,
    Eq,
    Other,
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
fn classify_kw(s: &str) -> Option<RsKw> {
    match s.len() {
        2 => match s {
            "as" => Some(RsKw::As),
            "fn" => Some(RsKw::Fn),
            "if" => Some(RsKw::If),
            "in" => Some(RsKw::In),
            _ => None,
        },
        3 => match s {
            "dyn" => Some(RsKw::Dyn),
            "for" => Some(RsKw::For),
            "let" => Some(RsKw::Let),
            "mod" => Some(RsKw::Mod),
            "mut" => Some(RsKw::Mut),
            "pub" => Some(RsKw::Pub),
            "ref" => Some(RsKw::Ref),
            "use" => Some(RsKw::Use),
            _ => None,
        },
        4 => match s {
            "else" => Some(RsKw::Else),
            "enum" => Some(RsKw::Enum),
            "impl" => Some(RsKw::Impl),
            "loop" => Some(RsKw::Loop),
            "move" => Some(RsKw::Move),
            "self" => Some(RsKw::SelfLower),
            "Self" => Some(RsKw::SelfUpper),
            "true" => Some(RsKw::True),
            "type" => Some(RsKw::Type),
            _ => None,
        },
        5 => match s {
            "async" => Some(RsKw::Async),
            "break" => Some(RsKw::Break),
            "const" => Some(RsKw::Const),
            "crate" => Some(RsKw::Crate),
            "false" => Some(RsKw::False),
            "match" => Some(RsKw::Match),
            "super" => Some(RsKw::Super),
            "trait" => Some(RsKw::Trait),
            "union" => Some(RsKw::Union),
            "where" => Some(RsKw::Where),
            "while" => Some(RsKw::While),
            _ => None,
        },
        6 => match s {
            "extern" => Some(RsKw::Extern),
            "return" => Some(RsKw::Return),
            "static" => Some(RsKw::Static),
            "struct" => Some(RsKw::Struct),
            "unsafe" => Some(RsKw::Unsafe),
            _ => None,
        },
        7 => match s {
            "default" => Some(RsKw::Default),
            _ => None,
        },
        8 => match s {
            "continue" => Some(RsKw::Continue),
            _ => None,
        },
        11 => match s {
            "macro_rules" => Some(RsKw::MacroRules),
            _ => None,
        },
        _ => None,
    }
}

#[inline]
fn is_primitive_type(s: &str) -> bool {
    matches!(
        s,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
            | "str"
            | "Self"
    )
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

/// Lex Rust source into a flat token stream. Returns `None` on unclosed
/// strings/comments or unbalanced `{ }`/`( )`/`[ ]` (fallback to tree-sitter).
fn lex_rust(source: &str, out: &mut Vec<Tok>) -> Option<()> {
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
    let mut brace_depth = 0u32;
    let mut paren_depth = 0u32;
    let mut bracket_depth = 0u32;

    macro_rules! col_u16 {
        ($off:expr) => {{
            let c = $off - line_start;
            if c > u16::MAX as usize {
                return None;
            }
            c as u16
        }};
    }

    const SPACES_U64: u64 = 0x2020_2020_2020_2020;

    while i < len {
        let b = bytes[i];
        match b {
            b' ' => {
                i += 1;
                while i + 8 <= len {
                    // SAFETY: `i + 8 <= len`.
                    let w = unsafe { (ptr.add(i) as *const u64).read_unaligned() };
                    let diff = w ^ SPACES_U64;
                    if diff != 0 {
                        i += (diff.trailing_zeros() >> 3) as usize;
                        break;
                    }
                    i += 8;
                }
                while i < len && bytes[i] == b' ' {
                    i += 1;
                }
                continue;
            }
            b'\t' | b'\r' | b'\x0c' => {
                i += 1;
                continue;
            }
            b'\n' => {
                i += 1;
                line += 1;
                line_start = i;
                continue;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                if let Some(nl) = memchr::memchr(b'\n', &bytes[i + 2..]) {
                    i = i + 2 + nl + 1;
                    line += 1;
                    line_start = i;
                } else {
                    i = len;
                }
                continue;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                // Nested block comments.
                i += 2;
                let mut depth = 1u32;
                while i < len && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        line_start = i + 1;
                        i += 1;
                    } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if depth != 0 {
                    return None;
                }
                continue;
            }
            _ => {}
        }

        let start = i;
        let col = col_u16!(i);

        // Normal string literal `"..."`.
        if b == b'"' {
            let s_line = line;
            i += 1;
            scan_quoted_string(bytes, &mut i, &mut line, &mut line_start)?;
            out.push(Tok {
                start: start as u32,
                end: i as u32,
                line: s_line,
                col,
                kind: TokKind::Str,
            });
            continue;
        }

        // Raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) or byte/c string (`b"..."`, `c"..."`, `b'a'`).
        if b == b'r' || b == b'b' || b == b'c' {
            // Raw identifier `r#ident`
            if b == b'r' && i + 2 < len && bytes[i + 1] == b'#' && is_ident_start(bytes[i + 2]) {
                i = scan_ident_cont_end(bytes, i + 3);
                out.push(Tok {
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    kind: TokKind::Ident,
                });
                continue;
            }
            // Byte/c normal string `b"..."` / `c"..."`
            if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
                let s_line = line;
                i += 2;
                scan_quoted_string(bytes, &mut i, &mut line, &mut line_start)?;
                out.push(Tok {
                    start: start as u32,
                    end: i as u32,
                    line: s_line,
                    col,
                    kind: TokKind::Str,
                });
                continue;
            }
            // Byte char `b'a'` / `b'\n'`
            if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
                i += 2;
                scan_char_literal_body(bytes, &mut i)?;
                out.push(Tok {
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    kind: TokKind::Num,
                });
                continue;
            }
            // Raw string: `r###"..."###`, `br###"..."###`, `cr###"..."###`
            let raw_start = if b == b'r' {
                Some(i + 1)
            } else if i + 1 < len && bytes[i + 1] == b'r' {
                Some(i + 2)
            } else {
                None
            };
            if let Some(mut j) = raw_start {
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    let s_line = line;
                    i = j + 1;
                    scan_raw_string(bytes, &mut i, &mut line, &mut line_start, hashes)?;
                    out.push(Tok {
                        start: start as u32,
                        end: i as u32,
                        line: s_line,
                        col,
                        kind: TokKind::Str,
                    });
                    continue;
                }
            }
        }

        // Char literal vs lifetime (`'a`, `'static`, `'x'`, `'\n'`, `'\u{...}'`).
        if b == b'\'' {
            if i + 1 >= len {
                return None;
            }
            if bytes[i + 1] == b'\\' {
                i += 1;
                scan_char_literal_body(bytes, &mut i)?;
                out.push(Tok {
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    kind: TokKind::Num,
                });
                continue;
            }
            // Check if a single UTF-8 char is immediately followed by `'`.
            let ch_len = source[i + 1..].chars().next().map_or(0, char::len_utf8);
            if ch_len > 0 && i + 1 + ch_len < len && bytes[i + 1 + ch_len] == b'\'' {
                i = i + 1 + ch_len + 1;
                out.push(Tok {
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    kind: TokKind::Num,
                });
                continue;
            }
            // Otherwise lifetime `'ident` or `'_`.
            i = scan_ident_cont_end(bytes, i + 1);
            out.push(Tok {
                start: start as u32,
                end: i as u32,
                line,
                col,
                kind: TokKind::Lifetime,
            });
            continue;
        }

        // Identifiers and keywords.
        if is_ident_start(b) {
            i = scan_ident_cont_end(bytes, i + 1);
            let text = &source[start..i];
            let kind = match classify_kw(text) {
                Some(kw) => TokKind::Kw(kw),
                None => TokKind::Ident,
            };
            out.push(Tok {
                start: start as u32,
                end: i as u32,
                line,
                col,
                kind,
            });
            continue;
        }

        // Numbers.
        if b.is_ascii_digit() {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric()
                    || c == b'_'
                    || (c == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit())
                    || ((c == b'+' || c == b'-')
                        && i > start
                        && matches!(bytes[i - 1], b'e' | b'E'))
                {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok {
                start: start as u32,
                end: i as u32,
                line,
                col,
                kind: TokKind::Num,
            });
            continue;
        }

        // Punctuation & delimiters.
        let next = if i + 1 < len { bytes[i + 1] } else { 0 };
        let (kind, adv) = match b {
            b'{' => {
                brace_depth += 1;
                (TokKind::LBrace, 1)
            }
            b'}' => {
                brace_depth = brace_depth.checked_sub(1)?;
                (TokKind::RBrace, 1)
            }
            b'(' => {
                paren_depth += 1;
                (TokKind::LParen, 1)
            }
            b')' => {
                paren_depth = paren_depth.checked_sub(1)?;
                (TokKind::RParen, 1)
            }
            b'[' => {
                bracket_depth += 1;
                (TokKind::LBracket, 1)
            }
            b']' => {
                bracket_depth = bracket_depth.checked_sub(1)?;
                (TokKind::RBracket, 1)
            }
            b';' => (TokKind::Semi, 1),
            b',' => (TokKind::Comma, 1),
            b'!' => (TokKind::Bang, 1),
            b'#' => (TokKind::Hash, 1),
            b':' => {
                if next == b':' {
                    (TokKind::ColonColon, 2)
                } else {
                    (TokKind::Colon, 1)
                }
            }
            b'-' => {
                if next == b'>' {
                    (TokKind::Arrow, 2)
                } else {
                    (TokKind::Other, 1)
                }
            }
            b'=' => {
                if next == b'>' {
                    (TokKind::FatArrow, 2)
                } else if next == b'=' {
                    (TokKind::Other, 2)
                } else {
                    (TokKind::Eq, 1)
                }
            }
            b'<' => {
                if next == b'=' || next == b'<' {
                    (TokKind::Other, 2)
                } else {
                    (TokKind::Lt, 1)
                }
            }
            b'>' => {
                if next == b'=' {
                    (TokKind::Other, 2)
                } else {
                    (TokKind::Gt, 1)
                }
            }
            b'.' => {
                if next == b'.' {
                    let adv = if i + 2 < len && (bytes[i + 2] == b'=' || bytes[i + 2] == b'.') {
                        3
                    } else {
                        2
                    };
                    (TokKind::Other, adv)
                } else {
                    (TokKind::Dot, 1)
                }
            }
            _ => (TokKind::Other, 1),
        };
        i += adv;
        out.push(Tok {
            start: start as u32,
            end: i as u32,
            line,
            col,
            kind,
        });
    }

    if brace_depth != 0 || paren_depth != 0 || bracket_depth != 0 {
        return None;
    }

    demote_contextual_keywords(out);

    let c = col_u16!(len);
    out.push(Tok {
        start: len as u32,
        end: len as u32,
        line,
        col: c,
        kind: TokKind::Eof,
    });
    Some(())
}

/// `default`, `union` and `macro_rules` are keywords only in one position
/// each (`default fn` in a specialising impl, `union Name { .. }`,
/// `macro_rules! name`). Everywhere else they are ordinary names:
/// `fn default()` in every `impl Default`, `X::default()`, `fn union(..)`,
/// `fn macro_rules(..)`. Lexed as keywords there, those functions and the
/// calls to them were lost from the index. Walked backwards, so that in
/// `union union<'u>` the second `union` is already a name when the first
/// is decided.
fn demote_contextual_keywords(toks: &mut [Tok]) {
    for i in (0..toks.len()).rev() {
        let next = toks.get(i + 1).map(|t| t.kind);
        let keyword = match toks[i].kind {
            TokKind::Kw(RsKw::Default) => matches!(
                next,
                Some(TokKind::Kw(
                    RsKw::Fn
                        | RsKw::Unsafe
                        | RsKw::Async
                        | RsKw::Const
                        | RsKw::Extern
                        | RsKw::Impl
                        | RsKw::Type
                ))
            ),
            TokKind::Kw(RsKw::Union) => matches!(next, Some(TokKind::Ident)),
            TokKind::Kw(RsKw::MacroRules) => matches!(next, Some(TokKind::Bang)),
            _ => continue,
        };
        if !keyword {
            toks[i].kind = TokKind::Ident;
        }
    }
}

fn scan_quoted_string(
    bytes: &[u8],
    i: &mut usize,
    line: &mut u32,
    line_start: &mut usize,
) -> Option<()> {
    let len = bytes.len();
    while *i < len {
        match bytes[*i] {
            b'\\' => {
                *i += 1;
                if *i >= len {
                    return None;
                }
                if bytes[*i] == b'\n' {
                    *line += 1;
                    *line_start = *i + 1;
                }
                *i += 1;
            }
            b'"' => {
                *i += 1;
                return Some(());
            }
            b'\n' => {
                *line += 1;
                *line_start = *i + 1;
                *i += 1;
            }
            _ => *i += 1,
        }
    }
    None
}

fn scan_raw_string(
    bytes: &[u8],
    i: &mut usize,
    line: &mut u32,
    line_start: &mut usize,
    hashes: usize,
) -> Option<()> {
    let len = bytes.len();
    while *i < len {
        let c = bytes[*i];
        if c == b'\n' {
            *line += 1;
            *line_start = *i + 1;
            *i += 1;
        } else if c == b'"' {
            if *i + hashes < len && bytes[*i + 1..*i + 1 + hashes].iter().all(|&b| b == b'#') {
                *i += 1 + hashes;
                return Some(());
            }
            *i += 1;
        } else {
            *i += 1;
        }
    }
    None
}

fn scan_char_literal_body(bytes: &[u8], i: &mut usize) -> Option<()> {
    let len = bytes.len();
    while *i < len {
        match bytes[*i] {
            b'\\' => {
                *i += 2;
                if *i > len {
                    return None;
                }
            }
            b'\'' => {
                *i += 1;
                return Some(());
            }
            b'\n' => return None,
            _ => *i += 1,
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BraceKind {
    DeclList,
    Mod,
    ItemBody,
    Other,
}

struct BraceFrame {
    kind: BraceKind,
    symbol_idx: Option<usize>,
}

struct RsExtractor<'a> {
    src: &'a str,
    toks: &'a [Tok],
    pos: usize,
    symbols: Vec<Symbol>,
    refs: Vec<SymbolRef>,
    imports: Vec<ImportStatement>,
    collect_imports: bool,
    inline_imports_seen: FxHashSet<&'a str>,
    braces: Vec<BraceFrame>,
    /// Start position of item modifiers (`pub`, `async`, `unsafe`, `const`, `extern`, `default`).
    item_start: Option<(usize, usize)>,
    /// Set when a `< .. >` scan ran past where generics can end (a `;`, an
    /// unmatched `}` or the end of the file). Macro bodies with their own
    /// syntax (`struct A <- B -> { .. }`) do that; the rest of the file
    /// would then be lost, so the caller parses it with tree-sitter instead.
    derailed: bool,
}

impl<'a> RsExtractor<'a> {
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
        let t = self.toks[self.pos];
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    #[inline]
    fn in_decl_list(&self) -> bool {
        self.braces
            .last()
            .is_some_and(|b| b.kind == BraceKind::DeclList)
    }

    #[inline]
    fn push_ref(&mut self, tok: Tok, kind: RefKind) {
        let name = tok.text(self.src);
        if !name.is_empty() {
            self.refs.push(SymbolRef {
                name: name.to_string(),
                line: tok.line,
                column: tok.col as u32,
                kind,
            });
        }
    }

    #[inline]
    fn note_item_start(&mut self, tok: Tok) {
        if self.item_start.is_none() {
            self.item_start = Some((tok.line as usize, tok.col as usize));
        }
    }

    #[inline]
    fn take_item_start(&mut self, fallback: Tok) -> (usize, usize) {
        self.item_start
            .take()
            .unwrap_or((fallback.line as usize, fallback.col as usize))
    }

    fn skip_balanced(&mut self, open: TokKind, close: TokKind) -> Tok {
        let mut depth = 1u32;
        let mut last = self.peek();
        while depth > 0 && self.peek().kind != TokKind::Eof {
            let t = self.advance();
            last = t;
            if t.kind == open {
                depth += 1;
            } else if t.kind == close {
                depth -= 1;
            }
        }
        last
    }

    /// Skip angle-bracket generics `< ... >` (handling nested `<...>` and `(...)`/`[...]`).
    /// Emits `RefKind::Type` for type identifiers inside bounds/arguments.
    fn scan_generics(&mut self) {
        if self.peek().kind != TokKind::Lt {
            return;
        }
        self.advance(); // `<`
        let mut angle = 1u32;
        let mut paren = 0u32;
        let mut bracket = 0u32;
        let mut after_colon = false;
        let mut in_const_param = false;
        let mut brace = 0u32;
        while angle > 0 {
            let t = self.peek();
            match t.kind {
                TokKind::Eof => {
                    self.derailed = true;
                    return;
                }
                TokKind::Semi if paren == 0 && bracket == 0 && brace == 0 => {
                    self.derailed = true;
                    return;
                }
                TokKind::LBrace => {
                    self.advance();
                    brace += 1;
                }
                TokKind::RBrace => {
                    if brace == 0 {
                        self.derailed = true;
                        return;
                    }
                    self.advance();
                    brace -= 1;
                }
                TokKind::Lt => {
                    self.advance();
                    angle += 1;
                }
                TokKind::Gt => {
                    self.advance();
                    angle -= 1;
                    if angle == 0 {
                        break;
                    }
                }
                TokKind::LParen => {
                    self.advance();
                    paren += 1;
                }
                TokKind::RParen => {
                    self.advance();
                    paren = paren.saturating_sub(1);
                }
                TokKind::LBracket => {
                    self.advance();
                    bracket += 1;
                }
                TokKind::RBracket => {
                    self.advance();
                    bracket = bracket.saturating_sub(1);
                }
                TokKind::Comma if angle == 1 && paren == 0 && bracket == 0 => {
                    self.advance();
                    after_colon = false;
                    in_const_param = false;
                }
                TokKind::Colon if angle == 1 && paren == 0 && bracket == 0 => {
                    self.advance();
                    after_colon = true;
                }
                TokKind::Eq if angle == 1 && paren == 0 && bracket == 0 => {
                    self.advance();
                    after_colon = true;
                }
                TokKind::Kw(RsKw::Const) if angle == 1 && paren == 0 && bracket == 0 => {
                    self.advance();
                    in_const_param = true;
                }
                TokKind::Ident => {
                    self.advance();
                    let next = self.peek().kind;
                    if after_colon || angle > 1 || paren > 0 || bracket > 0 {
                        if next == TokKind::ColonColon {
                            // module path segment (`std::fmt::Display`): not a type_identifier
                        } else if !is_primitive_type(t.text(self.src)) && !in_const_param {
                            self.push_ref(t, RefKind::Type);
                        }
                    } else if in_const_param {
                        // `const N: usize` — skip `N`
                    }
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    /// Scan a type expression up to any stop token at depth 0, emitting `RefKind::Type`
    /// and inline scoped imports (`crate::...`).
    fn scan_type_until(&mut self, stops: &[TokKind]) {
        let mut angle = 0u32;
        let mut paren = 0u32;
        let mut bracket = 0u32;
        let mut brace = 0u32;
        while self.peek().kind != TokKind::Eof {
            let t = self.peek();
            if angle == 0 && paren == 0 && bracket == 0 && brace == 0 && stops.contains(&t.kind) {
                break;
            }
            match t.kind {
                TokKind::Lt => {
                    self.advance();
                    angle += 1;
                }
                TokKind::Gt => {
                    if angle == 0 {
                        break;
                    }
                    self.advance();
                    angle -= 1;
                }
                TokKind::LParen => {
                    self.advance();
                    paren += 1;
                }
                TokKind::RParen => {
                    if paren == 0 {
                        break;
                    }
                    self.advance();
                    paren -= 1;
                }
                TokKind::LBracket => {
                    self.advance();
                    bracket += 1;
                }
                TokKind::RBracket => {
                    if bracket == 0 {
                        break;
                    }
                    self.advance();
                    bracket -= 1;
                }
                TokKind::LBrace => {
                    if brace == 0 && stops.contains(&TokKind::LBrace) {
                        break;
                    }
                    self.advance();
                    brace += 1;
                }
                TokKind::RBrace => {
                    if brace == 0 {
                        break;
                    }
                    self.advance();
                    brace -= 1;
                }
                TokKind::Kw(RsKw::Crate | RsKw::Super | RsKw::SelfLower)
                    if self.peek_at(1).kind == TokKind::ColonColon =>
                {
                    self.scan_inline_scoped_path(true);
                }
                TokKind::Ident => {
                    self.advance();
                    let next = self.peek().kind;
                    if next == TokKind::ColonColon {
                        // Path prefix (`std::io::Result`): only last segment is type_identifier.
                    } else if next == TokKind::Eq {
                        // Associated type binding `Item = Foo`: `Item` is a type_identifier in tree-sitter.
                        if !is_primitive_type(t.text(self.src)) {
                            self.push_ref(t, RefKind::Type);
                        }
                    } else if !is_primitive_type(t.text(self.src)) {
                        self.push_ref(t, RefKind::Type);
                    }
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    fn scan_inline_scoped_path(&mut self, last_is_type: bool) {
        let first = self.advance();
        let path_start = first.start as usize;
        let mut path_end = first.end as usize;
        let mut last_ident: Option<Tok> = None;
        while self.peek().kind == TokKind::ColonColon {
            let next = self.peek_at(1);
            if matches!(
                next.kind,
                TokKind::Ident | TokKind::Kw(RsKw::Super | RsKw::SelfLower | RsKw::Crate)
            ) {
                self.advance(); // `::`
                let seg = self.advance();
                path_end = seg.end as usize;
                if seg.kind == TokKind::Ident {
                    last_ident = Some(seg);
                } else {
                    last_ident = None;
                }
            } else {
                break;
            }
        }
        if self.collect_imports {
            let path = &self.src[path_start..path_end];
            if !path.contains(char::is_whitespace) && self.inline_imports_seen.insert(path) {
                self.imports.push(ImportStatement {
                    path: path.to_string(),
                    line: first.line as usize,
                    import_type: ImportType::Rust,
                });
            }
        }
        if let Some(last) = last_ident {
            let next = self.peek().kind;
            if next == TokKind::LParen {
                self.push_ref(last, RefKind::Call);
            } else if next == TokKind::ColonColon && self.peek_at(1).kind == TokKind::Lt {
                // Turbofish `path::func::<T>(...)`
                if self.turbofish_followed_by_lparen() {
                    self.push_ref(last, RefKind::Call);
                } else if last_is_type && !is_primitive_type(last.text(self.src)) {
                    self.push_ref(last, RefKind::Type);
                }
            } else if (last_is_type
                || last
                    .text(self.src)
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_uppercase))
                && !is_primitive_type(last.text(self.src))
            {
                self.push_ref(last, RefKind::Type);
            }
        }
    }

    fn turbofish_followed_by_lparen(&self) -> bool {
        // Expect `:: < ... > (` starting at `self.pos`.
        if self.peek().kind != TokKind::ColonColon || self.peek_at(1).kind != TokKind::Lt {
            return false;
        }
        let mut idx = self.pos + 2;
        let mut depth = 1u32;
        while idx < self.toks.len() && depth > 0 {
            match self.toks[idx].kind {
                TokKind::Lt => depth += 1,
                TokKind::Gt => depth -= 1,
                TokKind::Semi | TokKind::LBrace | TokKind::RBrace | TokKind::Eof => return false,
                _ => {}
            }
            idx += 1;
        }
        idx < self.toks.len() && self.toks[idx].kind == TokKind::LParen
    }

    fn run(&mut self) {
        while self.peek().kind != TokKind::Eof {
            let t = self.peek();
            match t.kind {
                // Attributes `#[...]` / `#![...]`: skip whole bracket body.
                TokKind::Hash => {
                    self.advance();
                    if self.peek().kind == TokKind::Bang {
                        self.advance();
                    }
                    if self.peek().kind == TokKind::LBracket {
                        self.advance();
                        self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                    }
                }
                TokKind::RBrace => {
                    let rb = self.advance();
                    if let Some(frame) = self.braces.pop() {
                        if let Some(idx) = frame.symbol_idx {
                            if let Some(span) = &mut self.symbols[idx].span {
                                let (el, ec) = rb.end_pos(self.src);
                                span.end_line = el;
                                span.end_column = ec;
                            }
                        }
                    }
                    self.item_start = None;
                }
                TokKind::LBrace => {
                    self.advance();
                    self.braces.push(BraceFrame {
                        kind: BraceKind::Other,
                        symbol_idx: None,
                    });
                    self.item_start = None;
                }
                TokKind::Semi => {
                    self.advance();
                    self.item_start = None;
                }
                TokKind::Kw(RsKw::Pub) => {
                    self.note_item_start(t);
                    self.advance();
                    if self.peek().kind == TokKind::LParen {
                        self.advance();
                        self.skip_balanced(TokKind::LParen, TokKind::RParen);
                    }
                }
                TokKind::Kw(RsKw::Default | RsKw::Async | RsKw::Unsafe) => {
                    let next = self.peek_at(1).kind;
                    if matches!(
                        next,
                        TokKind::Kw(
                            RsKw::Fn
                                | RsKw::Unsafe
                                | RsKw::Async
                                | RsKw::Const
                                | RsKw::Extern
                                | RsKw::Trait
                                | RsKw::Impl
                                | RsKw::Type
                        )
                    ) {
                        self.note_item_start(t);
                    }
                    self.advance();
                }
                TokKind::Kw(RsKw::Extern) => {
                    let next = self.peek_at(1).kind;
                    if matches!(next, TokKind::Str | TokKind::Kw(RsKw::Fn | RsKw::Crate)) {
                        self.note_item_start(t);
                    }
                    self.advance();
                    if self.peek().kind == TokKind::Str {
                        self.advance();
                    }
                }
                TokKind::Kw(RsKw::Use) => self.parse_use(),
                TokKind::Kw(RsKw::Mod) => self.parse_mod(),
                TokKind::Kw(RsKw::Fn) => self.parse_fn(),
                TokKind::Kw(RsKw::Struct | RsKw::Union) => self.parse_struct_or_union(),
                TokKind::Kw(RsKw::Enum) => self.parse_enum(),
                TokKind::Kw(RsKw::Trait) => self.parse_trait(),
                TokKind::Kw(RsKw::Impl) => self.parse_impl(),
                TokKind::Kw(RsKw::Type) => self.parse_type_alias(),
                TokKind::Kw(RsKw::Const) => {
                    let next = self.peek_at(1).kind;
                    // `*const T` is a raw pointer type (`x as *const T`,
                    // `let p: *const T`), not a `const` item: without this,
                    // every cast to a raw pointer defined a constant named
                    // after the pointee (found by the two-way parity check).
                    // `&raw const x` (a raw borrow) is not one either.
                    let prev = |back: usize| {
                        self.pos
                            .checked_sub(back)
                            .map_or("", |i| self.toks[i].text(self.src))
                    };
                    let raw_pointer = prev(1) == "*" || (prev(1) == "raw" && prev(2) == "&");
                    if raw_pointer {
                        self.item_start = None;
                        self.advance();
                    } else if matches!(next, TokKind::Kw(RsKw::Fn | RsKw::Unsafe | RsKw::Extern)) {
                        self.note_item_start(t);
                        self.advance();
                    } else if next == TokKind::Ident {
                        self.parse_const_or_static();
                    } else {
                        self.item_start = None;
                        self.advance();
                    }
                }
                TokKind::Kw(RsKw::Static) => {
                    let next = self.peek_at(1).kind;
                    if next == TokKind::Ident
                        || (next == TokKind::Kw(RsKw::Mut)
                            && self.peek_at(2).kind == TokKind::Ident)
                    {
                        self.parse_const_or_static();
                    } else {
                        self.item_start = None;
                        self.advance();
                    }
                }
                TokKind::Kw(RsKw::MacroRules) => self.parse_macro_rules(),
                // Type annotations inside expressions (`let x: Foo = ...`, `as Foo`).
                TokKind::Kw(RsKw::As) => {
                    self.item_start = None;
                    self.advance();
                    self.scan_type_until(&[
                        TokKind::Semi,
                        TokKind::Comma,
                        TokKind::RParen,
                        TokKind::RBracket,
                        TokKind::RBrace,
                        TokKind::Eq,
                        TokKind::Other,
                        TokKind::Dot,
                        TokKind::LBrace,
                    ]);
                }
                TokKind::Kw(RsKw::Let) => {
                    self.item_start = None;
                    self.advance();
                    // Scan pattern until `:` or `=` or `;`
                    let mut d = 0u32;
                    while self.peek().kind != TokKind::Eof {
                        let k = self.peek().kind;
                        if d == 0 && matches!(k, TokKind::Colon | TokKind::Eq | TokKind::Semi) {
                            break;
                        }
                        if matches!(k, TokKind::LParen | TokKind::LBracket | TokKind::LBrace) {
                            d += 1;
                        } else if matches!(k, TokKind::RParen | TokKind::RBracket | TokKind::RBrace)
                        {
                            d = d.saturating_sub(1);
                        }
                        self.advance();
                    }
                    if self.peek().kind == TokKind::Colon {
                        self.advance();
                        self.scan_type_until(&[TokKind::Eq, TokKind::Semi]);
                    }
                }
                // Inline scoped paths `crate::...`, `super::...`, `self::...`
                TokKind::Kw(RsKw::Crate | RsKw::Super | RsKw::SelfLower)
                    if self.peek_at(1).kind == TokKind::ColonColon =>
                {
                    self.item_start = None;
                    self.scan_inline_scoped_path(false);
                }
                // Identifiers: calls, macro invocations, method calls, type paths, struct literals.
                TokKind::Ident => {
                    self.item_start = None;
                    self.scan_ident_expr();
                }
                TokKind::Dot => {
                    self.item_start = None;
                    self.advance();
                    if self.peek().kind == TokKind::Ident {
                        let field = self.advance();
                        if self.peek().kind == TokKind::LParen
                            || (self.peek().kind == TokKind::ColonColon
                                && self.turbofish_followed_by_lparen())
                        {
                            self.push_ref(field, RefKind::Call);
                        }
                    }
                }
                TokKind::ColonColon => {
                    self.item_start = None;
                    self.advance();
                    if self.peek().kind == TokKind::Lt {
                        // Turbofish `::<Type>`
                        self.scan_generics();
                    }
                }
                _ => {
                    self.item_start = None;
                    self.advance();
                }
            }
        }
    }

    /// After `mac! {`: descend into the body when it declares items
    /// (`pin_project! { pub struct Join<R, W> { .. } }`), else skip it.
    fn enter_or_skip_brace_macro(&mut self, open: Tok) {
        // Find matching `}` to check if macro body contains item keywords.
        let body_start = self.pos;
        let mut depth = 1u32;
        let mut idx = body_start;
        while idx < self.toks.len() && depth > 0 {
            match self.toks[idx].kind {
                TokKind::LBrace => depth += 1,
                TokKind::RBrace => depth -= 1,
                _ => {}
            }
            idx += 1;
        }
        let close_idx = idx.saturating_sub(1);
        let inner = &self.src[open.end as usize..self.toks[close_idx].start as usize];
        let has_items = [
            "fn ", "struct ", "enum ", "trait ", "impl ", "type ", "const ", "static ", "mod ",
        ]
        .iter()
        .any(|kw| inner.contains(kw));
        if has_items {
            // Descend directly into the macro body tokens!
            self.braces.push(BraceFrame {
                kind: if self.in_decl_list() {
                    BraceKind::DeclList
                } else {
                    BraceKind::Other
                },
                symbol_idx: None,
            });
        } else {
            self.pos = close_idx + 1;
        }
    }

    fn scan_ident_expr(&mut self) {
        let tok = self.advance();
        let next = self.peek().kind;

        // Macro invocation `mac!(...)`, `mac![...]`, `mac!{...}`
        if next == TokKind::Bang {
            let after = self.peek_at(1).kind;
            if matches!(after, TokKind::LParen | TokKind::LBracket | TokKind::LBrace) {
                self.push_ref(tok, RefKind::Call);
                self.advance(); // `!`
                let open = self.advance();
                if open.kind == TokKind::LBrace {
                    self.enter_or_skip_brace_macro(open);
                } else {
                    let close = if open.kind == TokKind::LParen {
                        TokKind::RParen
                    } else {
                        TokKind::RBracket
                    };
                    self.skip_balanced(open.kind, close);
                }
                return;
            }
        }

        // Direct call `foo(...)` or turbofish call `foo::<T>(...)`.
        if next == TokKind::LParen
            || (next == TokKind::ColonColon && self.turbofish_followed_by_lparen())
        {
            self.push_ref(tok, RefKind::Call);
            return;
        }

        // Path `A::B::c(...)`:
        if next == TokKind::ColonColon {
            let mut cur = tok;
            let mut prev_was_upper = cur
                .text(self.src)
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_uppercase);
            while self.peek().kind == TokKind::ColonColon && self.peek_at(1).kind == TokKind::Ident
            {
                if prev_was_upper && !is_primitive_type(cur.text(self.src)) {
                    // e.g. `Runtime::new()` -> `Runtime` is a type_identifier!
                    self.push_ref(cur, RefKind::Type);
                }
                self.advance(); // `::`
                cur = self.advance();
                prev_was_upper = cur
                    .text(self.src)
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_uppercase);
            }
            let after = self.peek().kind;
            if after == TokKind::LParen
                || (after == TokKind::ColonColon && self.turbofish_followed_by_lparen())
            {
                self.push_ref(cur, RefKind::Call);
            } else if after == TokKind::Bang
                && matches!(
                    self.peek_at(1).kind,
                    TokKind::LParen | TokKind::LBracket | TokKind::LBrace
                )
            {
                // Scoped macro invocation `foo::bar!(...)`: skip the token
                // tree, but read items in a `{ }` body as for `bar! { }`.
                self.advance();
                let open = self.advance();
                match open.kind {
                    TokKind::LBrace => self.enter_or_skip_brace_macro(open),
                    TokKind::LParen => {
                        self.skip_balanced(TokKind::LParen, TokKind::RParen);
                    }
                    _ => {
                        self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                    }
                }
            } else if prev_was_upper && !is_primitive_type(cur.text(self.src)) {
                self.push_ref(cur, RefKind::Type);
            }
            return;
        }

        // Struct literal `Foo { ... }`
        if next == TokKind::LBrace
            && tok
                .text(self.src)
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_uppercase)
            && !is_primitive_type(tok.text(self.src))
        {
            self.push_ref(tok, RefKind::Type);
        }
    }

    fn parse_use(&mut self) {
        let kw = self.advance();
        self.item_start = None;
        let arg_start = self.peek().start as usize;
        let mut arg_end = arg_start;
        while !matches!(self.peek().kind, TokKind::Semi | TokKind::Eof) {
            let t = self.advance();
            arg_end = t.end as usize;
        }
        if self.peek().kind == TokKind::Semi {
            self.advance();
        }
        if self.collect_imports && arg_end > arg_start {
            let path = self.src[arg_start..arg_end].trim();
            if !path.is_empty() {
                self.imports.push(ImportStatement {
                    path: path.to_string(),
                    line: kw.line as usize,
                    import_type: ImportType::Rust,
                });
            }
        }
    }

    fn parse_mod(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let name = name_tok.text(self.src);
        if self.collect_imports {
            self.imports.push(ImportStatement {
                path: name.to_string(),
                line: kw.line as usize,
                import_type: ImportType::Rust,
            });
        }
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name.to_string(),
            symbol_type: SymbolType::Module,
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
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            self.braces.push(BraceFrame {
                kind: BraceKind::Mod,
                symbol_idx: Some(sym_idx),
            });
        } else if self.peek().kind == TokKind::Semi {
            let semi = self.advance();
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = semi.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn parse_fn(&mut self) {
        let kw = self.advance();
        // Function pointer type `fn(i32) -> i32` has no name identifier.
        if self.peek().kind != TokKind::Ident {
            self.item_start = None;
            return;
        }
        let span_start = self.take_item_start(kw);
        let name_tok = self.advance();
        let is_method = self.in_decl_list();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: if is_method {
                SymbolType::Method
            } else {
                SymbolType::Function
            },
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

        self.scan_generics();
        // Parameters `( ... )`: scan `: Type` annotations.
        if self.peek().kind == TokKind::LParen {
            self.advance();
            let mut depth = 1u32;
            while depth > 0 && self.peek().kind != TokKind::Eof {
                match self.peek().kind {
                    TokKind::LParen => {
                        self.advance();
                        depth += 1;
                    }
                    TokKind::RParen => {
                        self.advance();
                        depth -= 1;
                    }
                    TokKind::Colon if depth == 1 => {
                        self.advance();
                        self.scan_type_until(&[TokKind::Comma, TokKind::RParen]);
                    }
                    _ => {
                        self.advance();
                    }
                }
            }
        }
        // Return type `-> Type`
        if self.peek().kind == TokKind::Arrow {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi, TokKind::Kw(RsKw::Where)]);
        }
        // Optional `where ...`
        if self.peek().kind == TokKind::Kw(RsKw::Where) {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi]);
        }
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            self.braces.push(BraceFrame {
                kind: BraceKind::ItemBody,
                symbol_idx: Some(sym_idx),
            });
        } else if self.peek().kind == TokKind::Semi {
            let semi = self.advance();
            // Trait/extern signature item -> Method.
            self.symbols[sym_idx].symbol_type = SymbolType::Method;
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = semi.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn parse_struct_or_union(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Struct,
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
        self.scan_generics();
        // Tuple struct `(T, U)`
        if self.peek().kind == TokKind::LParen {
            self.advance();
            self.scan_type_until(&[TokKind::RParen]);
            if self.peek().kind == TokKind::RParen {
                self.advance();
            }
        }
        if self.peek().kind == TokKind::Kw(RsKw::Where) {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi]);
        }
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            self.scan_struct_fields(sym_idx);
        } else if self.peek().kind == TokKind::Semi {
            let semi = self.advance();
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = semi.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn scan_struct_fields(&mut self, sym_idx: usize) {
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            match self.peek().kind {
                TokKind::Hash => {
                    self.advance();
                    if self.peek().kind == TokKind::LBracket {
                        self.advance();
                        self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                    }
                }
                TokKind::Colon => {
                    self.advance();
                    self.scan_type_until(&[TokKind::Comma, TokKind::RBrace]);
                }
                _ => {
                    self.advance();
                }
            }
        }
        if self.peek().kind == TokKind::RBrace {
            let rb = self.advance();
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = rb.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn parse_enum(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Enum,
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
        self.scan_generics();
        if self.peek().kind == TokKind::Kw(RsKw::Where) {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi]);
        }
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            // Scan enum variants (tuple payloads and struct-variant field types).
            while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
                match self.peek().kind {
                    TokKind::Hash => {
                        self.advance();
                        if self.peek().kind == TokKind::LBracket {
                            self.advance();
                            self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                        }
                    }
                    TokKind::LParen => {
                        self.advance();
                        self.scan_type_until(&[TokKind::RParen]);
                        if self.peek().kind == TokKind::RParen {
                            self.advance();
                        }
                    }
                    TokKind::LBrace => {
                        self.advance();
                        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
                            if self.peek().kind == TokKind::Colon {
                                self.advance();
                                self.scan_type_until(&[TokKind::Comma, TokKind::RBrace]);
                            } else {
                                self.advance();
                            }
                        }
                        if self.peek().kind == TokKind::RBrace {
                            self.advance();
                        }
                    }
                    _ => {
                        self.advance();
                    }
                }
            }
            if self.peek().kind == TokKind::RBrace {
                let rb = self.advance();
                if let Some(span) = &mut self.symbols[sym_idx].span {
                    let (el, ec) = rb.end_pos(self.src);
                    span.end_line = el;
                    span.end_column = ec;
                }
            }
        }
    }

    fn parse_trait(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Trait,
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
        self.scan_generics();
        if self.peek().kind == TokKind::Colon {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi, TokKind::Kw(RsKw::Where)]);
        }
        if self.peek().kind == TokKind::Kw(RsKw::Where) {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace, TokKind::Semi]);
        }
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            self.braces.push(BraceFrame {
                kind: BraceKind::DeclList,
                symbol_idx: Some(sym_idx),
            });
        } else if self.peek().kind == TokKind::Semi {
            let semi = self.advance();
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = semi.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn parse_impl(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        // Optional `const` in `impl const Trait for T`
        if self.peek().kind == TokKind::Kw(RsKw::Const) {
            self.advance();
        }
        self.scan_generics();
        // Find top-level `for` (if `impl Trait for Type`) before `where`/`{`.
        let header_start = self.pos;
        let mut for_idx: Option<usize> = None;
        let mut idx = header_start;
        let mut angle = 0u32;
        let mut paren = 0u32;
        let mut bracket = 0u32;
        while idx < self.toks.len() {
            let k = self.toks[idx].kind;
            if angle == 0 && paren == 0 && bracket == 0 {
                if matches!(k, TokKind::LBrace | TokKind::Kw(RsKw::Where) | TokKind::Eof) {
                    break;
                }
                if k == TokKind::Kw(RsKw::For) && for_idx.is_none() {
                    for_idx = Some(idx);
                }
            }
            if k == TokKind::Eof
                || (angle > 0
                    && (matches!(k, TokKind::RBrace | TokKind::LBrace)
                        || (k == TokKind::Semi && bracket == 0)))
            {
                self.derailed = true;
                break;
            }
            match k {
                TokKind::Lt => angle += 1,
                TokKind::Gt => angle = angle.saturating_sub(1),
                TokKind::LParen => paren += 1,
                TokKind::RParen => paren = paren.saturating_sub(1),
                TokKind::LBracket => bracket += 1,
                TokKind::RBracket => bracket = bracket.saturating_sub(1),
                _ => {}
            }
            idx += 1;
        }
        let header_end = idx;
        let type_start_idx = match for_idx {
            Some(fi) => {
                // Scan trait part for type refs.
                self.scan_type_until(&[TokKind::Kw(RsKw::For)]);
                if self.peek().kind == TokKind::Kw(RsKw::For) {
                    self.advance();
                }
                fi + 1
            }
            None => header_start,
        };

        let sym_idx = if type_start_idx < header_end {
            let first = self.toks[type_start_idx];
            let last = self.toks[header_end - 1];
            let name = self.src[first.start as usize..last.end as usize].trim();
            // Match `fast_walk.rs`: single-line target gets full impl span; multi-line gets None.
            let (last_end_line, last_end_col) = last.end_pos(self.src);
            let span = if first.line as usize == last_end_line {
                Some(Span {
                    start_line: span_start.0,
                    start_column: span_start.1,
                    end_line: last_end_line,
                    end_column: last_end_col,
                })
            } else {
                None
            };
            let idx = self.symbols.len();
            self.symbols.push(Symbol {
                name: name.to_string(),
                symbol_type: SymbolType::Class,
                line: first.line as usize,
                column: first.col as usize,
                is_definition: true,
                container: None,
                span,
            });
            Some(idx)
        } else {
            None
        };

        // Scan the target type tokens for `RefKind::Type`.
        self.scan_type_until(&[TokKind::LBrace, TokKind::Kw(RsKw::Where)]);
        if self.peek().kind == TokKind::Kw(RsKw::Where) {
            self.advance();
            self.scan_type_until(&[TokKind::LBrace]);
        }
        if self.peek().kind == TokKind::LBrace {
            self.advance();
            self.braces.push(BraceFrame {
                kind: BraceKind::DeclList,
                symbol_idx: sym_idx,
            });
        }
    }

    fn parse_type_alias(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Type,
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
        self.scan_generics();
        self.scan_type_until(&[TokKind::Semi]);
        if self.peek().kind == TokKind::Semi {
            let semi = self.advance();
            if let Some(span) = &mut self.symbols[sym_idx].span {
                let (el, ec) = semi.end_pos(self.src);
                span.end_line = el;
                span.end_column = ec;
            }
        }
    }

    fn parse_const_or_static(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind == TokKind::Kw(RsKw::Mut) {
            self.advance();
        }
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Constant,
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
        if self.peek().kind == TokKind::Colon {
            self.advance();
            self.scan_type_until(&[TokKind::Eq, TokKind::Semi]);
        }
        // Scan initializer up to `;` at brace depth 0 so calls/types inside the const expr are kept.
        let mut brace = 0u32;
        while self.peek().kind != TokKind::Eof {
            let k = self.peek().kind;
            if brace == 0 && k == TokKind::Semi {
                let semi = self.advance();
                if let Some(span) = &mut self.symbols[sym_idx].span {
                    let (el, ec) = semi.end_pos(self.src);
                    span.end_line = el;
                    span.end_column = ec;
                }
                break;
            }
            match k {
                TokKind::LBrace => {
                    self.advance();
                    brace += 1;
                }
                TokKind::RBrace => {
                    if brace == 0 {
                        break;
                    }
                    self.advance();
                    brace -= 1;
                }
                TokKind::Ident => self.scan_ident_expr(),
                TokKind::Kw(RsKw::Crate | RsKw::Super | RsKw::SelfLower)
                    if self.peek_at(1).kind == TokKind::ColonColon =>
                {
                    self.scan_inline_scoped_path(false);
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    fn parse_macro_rules(&mut self) {
        let kw = self.advance();
        let span_start = self.take_item_start(kw);
        if self.peek().kind != TokKind::Bang {
            return;
        }
        self.advance();
        if self.peek().kind != TokKind::Ident {
            return;
        }
        let name_tok = self.advance();
        let sym_idx = self.symbols.len();
        let (end_line, end_column) = name_tok.end_pos(self.src);
        self.symbols.push(Symbol {
            name: name_tok.text(self.src).to_string(),
            symbol_type: SymbolType::Macro,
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
        let end_tok = match self.peek().kind {
            TokKind::LBrace => {
                self.advance();
                self.skip_balanced(TokKind::LBrace, TokKind::RBrace)
            }
            TokKind::LParen => {
                self.advance();
                let t = self.skip_balanced(TokKind::LParen, TokKind::RParen);
                if self.peek().kind == TokKind::Semi {
                    self.advance()
                } else {
                    t
                }
            }
            TokKind::LBracket => {
                self.advance();
                let t = self.skip_balanced(TokKind::LBracket, TokKind::RBracket);
                if self.peek().kind == TokKind::Semi {
                    self.advance()
                } else {
                    t
                }
            }
            _ => name_tok,
        };
        if let Some(span) = &mut self.symbols[sym_idx].span {
            let (el, ec) = end_tok.end_pos(self.src);
            span.end_line = el;
            span.end_column = ec;
        }
    }

    fn finish(mut self) -> (Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>) {
        // Deduplicate on (line, name) keeping first (matching fast_walk.rs).
        if !self.symbols.is_sorted_by_key(|s| s.line) {
            self.symbols.sort_by_key(|s| s.line);
        }
        super::scope::link(&mut self.symbols);
        if !self.refs.is_sorted_by_key(|r| (r.line, r.column)) {
            self.refs.sort_by_key(|r| (r.line, r.column));
        }
        if !self.imports.is_sorted_by_key(|i| i.line) {
            self.imports.sort_by_key(|i| i.line);
        }
        (self.symbols, self.imports, self.refs)
    }
}

/// Extract Rust definitions (with spans, containers, and macro-body items),
/// imports, and references without invoking tree-sitter.
/// Returns `None` on malformed syntax so the caller falls back to tree-sitter.
pub(super) fn extract_rust_source(
    source: &str,
    collect_imports: bool,
) -> Option<(Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>)> {
    thread_local! {
        static TOKS: std::cell::RefCell<Vec<Tok>> = std::cell::RefCell::new(Vec::with_capacity(2048));
    }
    TOKS.with(|cell| {
        let mut toks = cell.borrow_mut();
        lex_rust(source, &mut toks)?;
        let mut ex = RsExtractor {
            src: source,
            toks: &toks,
            pos: 0,
            symbols: Vec::new(),
            refs: Vec::new(),
            imports: Vec::new(),
            collect_imports,
            inline_imports_seen: FxHashSet::default(),
            braces: Vec::new(),
            item_start: None,
            derailed: false,
        };
        ex.run();
        let derailed = ex.derailed;
        let res = ex.finish();
        if toks.capacity() > 65_536 {
            *toks = Vec::with_capacity(2048);
        }
        (!derailed).then_some(res)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cast to a raw pointer is not a `const` item (tokio had 30 such
    /// phantom constants, among them `Notify` and `Inner`).
    #[test]
    fn raw_pointer_types_define_nothing() {
        let src = "pub const REAL: u8 = 1;\n\
                   unsafe fn f(p: *const ()) -> u16 {\n\
                       let q: *const u8 = p as *const u8;\n\
                       let _ = &raw const REAL;\n\
                       core::ptr::read(q as *const u16)\n\
                   }\n";
        let (syms, _, _) = extract_rust_source(src, true).expect("fast path");
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["REAL", "f"], "{syms:?}");
    }

    #[test]
    fn contextual_keywords_as_function_names() {
        let src = "fn macro_rules(p: u8) {}\n\
                   macro_rules! m { () => {} }\n\
                   fn union() {\n\
                       union union<'u> { a: &'u u8 }\n\
                   }\n";
        let (syms, _, _) = extract_rust_source(src, true).expect("fast path");
        let got: Vec<(&str, usize)> = syms.iter().map(|s| (s.name.as_str(), s.line)).collect();
        assert_eq!(
            got,
            [("macro_rules", 0), ("m", 1), ("union", 2), ("union", 3)],
            "{syms:?}"
        );
    }

    #[test]
    fn test_rs_fast_parity_with_tree_sitter() {
        let src = r#"
use std::collections::HashMap;
use crate::utils::FastPath;

pub const LIMIT: usize = 64;

pub struct Runner<T> {
    pub items: HashMap<String, T>,
}

pub enum State {
    Idle,
    Active(usize),
}

pub trait Executor {
    fn execute(&self, path: &FastPath) -> State;
}

impl<T> Runner<T> {
    pub fn new() -> Self {
        Self {
            items: HashMap::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.items.len() + LIMIT
    }
}
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_rust_source(src, true).expect("valid Rust should take fast path");

        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("test.rs"));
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
        let imp_keys = |v: &[ImportStatement]| -> Vec<_> {
            v.iter().map(|i| (i.path.clone(), i.line)).collect()
        };
        assert_eq!(imp_keys(&fast_imps), imp_keys(&ts_imps));
        let calls = |v: &[SymbolRef]| -> Vec<_> {
            v.iter()
                .filter(|r| r.kind == RefKind::Call)
                .cloned()
                .collect()
        };
        assert_eq!(calls(&fast_refs), calls(&ts_refs));
        for expected_type in ["HashMap", "String", "FastPath", "State", "Runner"] {
            assert!(
                fast_refs
                    .iter()
                    .any(|r| r.name == expected_type && r.kind == RefKind::Type),
                "missing type ref {expected_type} in {fast_refs:?}"
            );
        }
    }

    #[test]
    fn test_rs_fast_malformed_falls_back_cleanly() {
        // Unclosed raw string / block comment forces fast lexer to return None.
        assert!(extract_rust_source("let s = r#\"unterminated;", true).is_none());
        assert!(extract_rust_source("/* unterminated comment", true).is_none());
    }

    fn names_lines(v: &[Symbol]) -> Vec<(String, usize, SymbolType)> {
        let mut out: Vec<_> = v
            .iter()
            .map(|s| (s.name.clone(), s.line, s.symbol_type))
            .collect();
        out.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        out
    }

    /// `default` and `union` are ordinary names outside `default fn` and
    /// `union Name { }`: `fn default()` in `impl Default` and the calls to it
    /// were lost from the index.
    #[test]
    fn test_rs_fast_contextual_keywords_are_names() {
        let src = r#"
struct Medium(u8);
impl Default for Medium {
    fn default() -> Self {
        Medium(0)
    }
}
impl Medium {
    fn new() -> Self { Medium::default() }
    fn union(&self, other: &Medium) -> Medium { Medium(self.0 | other.0) }
}
union Bits { a: u32, b: f32 }
fn main() { let m = Medium::new(); m.union(&m); }
"#;
        let (fast_syms, _, fast_refs) = extract_rust_source(src, true).expect("fast path");
        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("kw.rs"));
        let (ts_syms, _, ts_refs) = extractor.extract_all_with_refs_tree_sitter(src).unwrap();
        assert_eq!(names_lines(&fast_syms), names_lines(&ts_syms));
        for name in ["default", "union", "Bits"] {
            assert!(
                fast_syms.iter().any(|s| s.name == name),
                "{name} missing: {fast_syms:?}"
            );
        }
        let calls = |v: &[SymbolRef]| -> Vec<(String, u32)> {
            v.iter()
                .filter(|r| r.kind == RefKind::Call)
                .map(|r| (r.name.clone(), r.line))
                .collect()
        };
        assert_eq!(calls(&fast_refs), calls(&ts_refs));
        assert!(calls(&fast_refs).contains(&("default".to_string(), 8)));
        assert!(calls(&fast_refs).contains(&("union".to_string(), 12)));
    }

    /// A macro body with its own syntax (`struct A <- B -> { .. }`) used to
    /// derail the generics scan and lose the rest of the file silently. The
    /// fast path now refuses the file, so tree-sitter parses it.
    #[test]
    fn test_rs_fast_derailed_macro_body_falls_back() {
        let src = r#"
my_settings! {
    global: struct Settings <- Input -> {
        enabled: bool = true,
    }
}

pub struct Config { x: u8 }
impl Config {
    pub fn load() -> Self { helper() }
}
fn helper() -> Config { Config { x: 1 } }
"#;
        assert!(extract_rust_source(src, true).is_none());
        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("m.rs"));
        let syms = extractor.extract(src).unwrap();
        for name in ["Config", "load", "helper"] {
            assert!(
                syms.iter().any(|s| s.name == name),
                "{name} missing: {syms:?}"
            );
        }
        // Ordinary generics, including `[u8; 4]` and nested `<>`, still take the fast path.
        let ok = "impl<T: Into<Vec<u8>>> From<[T; 4]> for Wrap<T> { fn from(x: [T; 4]) -> Self { todo!() } }\nstruct Wrap<T>(T);\n";
        assert!(extract_rust_source(ok, true).is_some());
    }

    /// Items in a scoped macro's `{ }` body (`pin_project_lite::pin_project! { pub struct Join<R, W> { .. } }`)
    /// are definitions, as they are in an unscoped one.
    #[test]
    fn test_rs_fast_scoped_macro_items() {
        let src = r#"
pin_project_lite::pin_project! {
    #[derive(Debug)]
    pub struct Join<R, W> {
        #[pin]
        reader: R,
        writer: W,
    }
}
impl<R, W> Join<R, W> {
    pub fn into_inner(self) -> (R, W) { (self.reader, self.writer) }
}
"#;
        let (fast_syms, _, _) = extract_rust_source(src, true).expect("fast path");
        let extractor = crate::symbols::SymbolExtractor::new(std::path::Path::new("j.rs"));
        let (ts_syms, _, _) = extractor.extract_all_with_refs_tree_sitter(src).unwrap();
        assert_eq!(names_lines(&fast_syms), names_lines(&ts_syms));
        assert!(fast_syms
            .iter()
            .any(|s| s.name == "Join" && s.symbol_type == SymbolType::Struct));
    }
}
