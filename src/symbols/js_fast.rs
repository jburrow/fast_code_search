//! Native zero-AST single-pass JavaScript symbol, reference, and import extractor.
//!
//! Replaces tree-sitter's GLR parser, `QueryCursor` (whose upstream `tags.scm`
//! runs `(comment)* @doc` regex predicates over every comment), and multiple AST
//! walks on valid `.js`/`.mjs`/`.cjs` files with a direct byte-level lexer and
//! single-pass structural scanner (~30-50x faster). On malformed input (unclosed
//! strings/comments/regexes/templates or unbalanced delimiters) returns `None`
//! so the caller transparently falls back to tree-sitter.

use super::extractor::{ImportStatement, ImportType, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsKw {
    Function,
    Class,
    Async,
    Static,
    Get,
    Set,
    Const,
    Let,
    Var,
    Import,
    Export,
    From,
    Default,
    New,
    Return,
    If,
    Else,
    For,
    While,
    Do,
    Switch,
    Case,
    Catch,
    Finally,
    Try,
    Throw,
    Typeof,
    Void,
    Delete,
    In,
    Of,
    Yield,
    Await,
    Extends,
    Super,
    This,
    With,
    True,
    False,
    Null,
    Undefined,
    Instanceof,
    Break,
    Continue,
    Debugger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Kw(JsKw),
    Num,
    Str,
    TplPlain,
    TplHead,
    TplTail,
    Regex,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    QDot,
    Spread,
    Arrow,
    Semi,
    Comma,
    Colon,
    Question,
    Star,
    Eq,
    OtherOp,
    Eof,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: TokKind,
    start: u32,
    end: u32,
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
}

impl Tok {
    #[inline]
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start as usize..self.end as usize]
    }
}

/// Lookup table for JS identifier continuation bytes (`[A-Za-z0-9_$]` or non-ASCII).
const IDENT_CONT: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = (i >= b'a' as usize && i <= b'z' as usize)
            || (i >= b'A' as usize && i <= b'Z' as usize)
            || (i >= b'0' as usize && i <= b'9' as usize)
            || i == b'_' as usize
            || i == b'$' as usize
            || i >= 0x80;
        i += 1;
    }
    t
};

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

#[inline]
fn classify_kw(s: &str) -> Option<JsKw> {
    match s.len() {
        2 => match s {
            "if" => Some(JsKw::If),
            "in" => Some(JsKw::In),
            "of" => Some(JsKw::Of),
            "do" => Some(JsKw::Do),
            _ => None,
        },
        3 => match s {
            "var" => Some(JsKw::Var),
            "let" => Some(JsKw::Let),
            "new" => Some(JsKw::New),
            "for" => Some(JsKw::For),
            "try" => Some(JsKw::Try),
            "get" => Some(JsKw::Get),
            "set" => Some(JsKw::Set),
            _ => None,
        },
        4 => match s {
            "else" => Some(JsKw::Else),
            "case" => Some(JsKw::Case),
            "this" => Some(JsKw::This),
            "void" => Some(JsKw::Void),
            "with" => Some(JsKw::With),
            "from" => Some(JsKw::From),
            "true" => Some(JsKw::True),
            "null" => Some(JsKw::Null),
            _ => None,
        },
        5 => match s {
            "const" => Some(JsKw::Const),
            "class" => Some(JsKw::Class),
            "async" => Some(JsKw::Async),
            "await" => Some(JsKw::Await),
            "while" => Some(JsKw::While),
            "catch" => Some(JsKw::Catch),
            "throw" => Some(JsKw::Throw),
            "yield" => Some(JsKw::Yield),
            "super" => Some(JsKw::Super),
            "false" => Some(JsKw::False),
            "break" => Some(JsKw::Break),
            _ => None,
        },
        6 => match s {
            "return" => Some(JsKw::Return),
            "import" => Some(JsKw::Import),
            "export" => Some(JsKw::Export),
            "static" => Some(JsKw::Static),
            "switch" => Some(JsKw::Switch),
            "typeof" => Some(JsKw::Typeof),
            "delete" => Some(JsKw::Delete),
            _ => None,
        },
        7 => match s {
            "default" => Some(JsKw::Default),
            "finally" => Some(JsKw::Finally),
            "extends" => Some(JsKw::Extends),
            _ => None,
        },
        8 => match s {
            "function" => Some(JsKw::Function),
            "continue" => Some(JsKw::Continue),
            "debugger" => Some(JsKw::Debugger),
            _ => None,
        },
        9 => match s {
            "undefined" => Some(JsKw::Undefined),
            _ => None,
        },
        10 => match s {
            "instanceof" => Some(JsKw::Instanceof),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `/` following `prev` starts a regex literal rather than division.
#[inline]
fn can_start_regex(prev: Option<TokKind>) -> bool {
    matches!(
        prev,
        None | Some(
            TokKind::LParen
                | TokKind::LBracket
                | TokKind::LBrace
                | TokKind::Comma
                | TokKind::Semi
                | TokKind::Colon
                | TokKind::Question
                | TokKind::Eq
                | TokKind::Star
                | TokKind::Arrow
                | TokKind::OtherOp
                | TokKind::TplHead
                | TokKind::Spread
                | TokKind::Kw(
                    JsKw::Return
                        | JsKw::Case
                        | JsKw::Throw
                        | JsKw::In
                        | JsKw::Of
                        | JsKw::Typeof
                        | JsKw::Void
                        | JsKw::Delete
                        | JsKw::New
                        | JsKw::Yield
                        | JsKw::Await
                        | JsKw::Else
                        | JsKw::Do
                        | JsKw::Export
                        | JsKw::Default
                        | JsKw::Instanceof,
                )
        )
    )
}

/// Scan a quoted JS string (`'...'` or `"..."`), positioned right after the
/// opening quote. Returns `None` on unclosed string or unescaped newline.
#[inline]
fn scan_quoted_string(
    bytes: &[u8],
    quote: u8,
    i: &mut usize,
    line: &mut u32,
    line_start: &mut usize,
) -> Option<()> {
    let len = bytes.len();
    while *i < len {
        let b = bytes[*i];
        if b == quote {
            *i += 1;
            return Some(());
        }
        if b == b'\\' {
            *i += 1;
            if *i >= len {
                return None;
            }
            if bytes[*i] == b'\r' {
                *i += 1;
                if *i < len && bytes[*i] == b'\n' {
                    *i += 1;
                }
                *line += 1;
                *line_start = *i;
            } else if bytes[*i] == b'\n' {
                *i += 1;
                *line += 1;
                *line_start = *i;
            } else {
                *i += 1;
            }
        } else if b == b'\n' || b == b'\r' {
            return None;
        } else {
            *i += 1;
        }
    }
    None
}

/// Scan a JS template literal body starting after `` ` `` or after the `}` of a
/// `${...}` interpolation. Returns `Some(true)` if stopped at `${` (opening an
/// interpolation) or `Some(false)` if closed by `` ` ``, or `None` if unclosed.
#[inline]
fn scan_template_part(
    bytes: &[u8],
    i: &mut usize,
    line: &mut u32,
    line_start: &mut usize,
) -> Option<bool> {
    let len = bytes.len();
    while *i < len {
        let b = bytes[*i];
        if b == b'`' {
            *i += 1;
            return Some(false);
        }
        if b == b'$' && *i + 1 < len && bytes[*i + 1] == b'{' {
            *i += 2;
            return Some(true);
        }
        if b == b'\\' {
            *i += 1;
            if *i >= len {
                return None;
            }
            if bytes[*i] == b'\n' {
                *line += 1;
                *line_start = *i + 1;
            }
            *i += 1;
        } else if b == b'\n' {
            *line += 1;
            *line_start = *i + 1;
            *i += 1;
        } else {
            *i += 1;
        }
    }
    None
}

/// Scan a JS regex literal `/pattern/flags`, positioned right after the opening
/// `/`. Returns `None` on unescaped newline or EOF.
#[inline]
fn scan_regex_literal(bytes: &[u8], i: &mut usize) -> Option<()> {
    let len = bytes.len();
    let mut in_class = false;
    while *i < len {
        let b = bytes[*i];
        if b == b'\\' {
            *i += 1;
            if *i >= len || bytes[*i] == b'\n' || bytes[*i] == b'\r' {
                return None;
            }
            *i += 1;
        } else if b == b'[' {
            in_class = true;
            *i += 1;
        } else if b == b']' && in_class {
            in_class = false;
            *i += 1;
        } else if b == b'/' && !in_class {
            *i += 1;
            while *i < len && bytes[*i].is_ascii_alphabetic() {
                *i += 1;
            }
            return Some(());
        } else if b == b'\n' || b == b'\r' {
            return None;
        } else {
            *i += 1;
        }
    }
    None
}

/// Lex JS source into a flat token stream with precomputed matching-bracket
/// indices (`close_of[open_idx] = close_idx`). Returns `None` on syntax that
/// requires tree-sitter fallback (unclosed literals/comments, unbalanced
/// delimiters, or ambiguous regexes).
fn lex_js(source: &str, out: &mut Vec<Tok>, close_of: &mut Vec<u32>) -> Option<()> {
    out.clear();
    close_of.clear();
    let bytes = source.as_bytes();
    let len = bytes.len();
    out.reserve((len / 4).max(32));

    let mut i = 0usize;
    let mut line = 0u32;
    let mut line_start = 0usize;

    // Skip leading UTF-8 BOM (`\u{feff}`).
    if len >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        i = 3;
    }

    // Skip leading `#!...` hashbang.
    if i + 1 < len && bytes[i] == b'#' && bytes[i + 1] == b'!' {
        if let Some(nl) = memchr::memchr(b'\n', &bytes[i..]) {
            i += nl + 1;
            line = 1;
            line_start = i;
        } else {
            return Some(());
        }
    }

    // Stack of open delimiters: `(tok_idx, kind, is_template_expr)`.
    let mut delim_stack: Vec<(u32, TokKind, bool)> = Vec::with_capacity(32);

    while i < len {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\x0c' | 0x0B => {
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
                i += 2;
                let mut closed = false;
                while i + 1 < len {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        line += 1;
                        line_start = i + 1;
                    }
                    i += 1;
                }
                if !closed {
                    return None;
                }
                continue;
            }
            _ => {}
        }

        let start = i;
        let col = (i - line_start) as u32;

        // Strings `'...'` / `"..."`.
        if b == b'\'' || b == b'"' {
            let s_line = line;
            i += 1;
            scan_quoted_string(bytes, b, &mut i, &mut line, &mut line_start)?;
            out.push(Tok {
                kind: TokKind::Str,
                start: start as u32,
                end: i as u32,
                line: s_line,
                col,
                end_line: line,
                end_col: (i - line_start) as u32,
            });
            continue;
        }

        // Template literal `` `...` ``.
        if b == b'`' {
            let s_line = line;
            i += 1;
            let has_expr = scan_template_part(bytes, &mut i, &mut line, &mut line_start)?;
            let idx = out.len() as u32;
            out.push(Tok {
                kind: if has_expr {
                    TokKind::TplHead
                } else {
                    TokKind::TplPlain
                },
                start: start as u32,
                end: i as u32,
                line: s_line,
                col,
                end_line: line,
                end_col: (i - line_start) as u32,
            });
            if has_expr {
                delim_stack.push((idx, TokKind::LBrace, true));
            }
            continue;
        }

        // Regex literal `/.../` vs division `/` or `/=`.
        if b == b'/' {
            let prev = out.last().map(|t| t.kind);
            if can_start_regex(prev) {
                i += 1;
                scan_regex_literal(bytes, &mut i)?;
                out.push(Tok {
                    kind: TokKind::Regex,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
                continue;
            }
            if i + 1 < len && bytes[i + 1] == b'=' {
                i += 2;
            } else {
                i += 1;
            }
            out.push(Tok {
                kind: TokKind::OtherOp,
                start: start as u32,
                end: i as u32,
                line,
                col,
                end_line: line,
                end_col: (i - line_start) as u32,
            });
            continue;
        }

        // Identifiers & keywords (also `#privateIdent`).
        if is_ident_start(b) || (b == b'#' && i + 1 < len && is_ident_start(bytes[i + 1])) {
            let is_private = b == b'#';
            i += 1;
            if is_private {
                i += 1;
            }
            while i < len && IDENT_CONT[bytes[i] as usize] {
                i += 1;
            }
            let text = &source[start..i];
            let kind = if is_private {
                TokKind::Ident
            } else {
                match classify_kw(text) {
                    Some(kw) => TokKind::Kw(kw),
                    None => TokKind::Ident,
                }
            };
            out.push(Tok {
                kind,
                start: start as u32,
                end: i as u32,
                line,
                col,
                end_line: line,
                end_col: (i - line_start) as u32,
            });
            continue;
        }

        // Numeric literals.
        if b.is_ascii_digit() {
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
                    if (c == b'e' || c == b'E')
                        && i + 1 < len
                        && (bytes[i + 1] == b'+' || bytes[i + 1] == b'-')
                    {
                        i += 2;
                        continue;
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok {
                kind: TokKind::Num,
                start: start as u32,
                end: i as u32,
                line,
                col,
                end_line: line,
                end_col: (i - line_start) as u32,
            });
            continue;
        }

        // Delimiters & punctuation.
        match b {
            b'{' => {
                let idx = out.len() as u32;
                delim_stack.push((idx, TokKind::LBrace, false));
                i += 1;
                out.push(Tok {
                    kind: TokKind::LBrace,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'}' => {
                let (open_idx, open_kind, is_tpl) = delim_stack.pop()?;
                if open_kind != TokKind::LBrace {
                    return None;
                }
                let close_idx = out.len() as u32;
                if close_of.len() <= open_idx as usize {
                    close_of.resize(open_idx as usize + 1, u32::MAX);
                }
                close_of[open_idx as usize] = close_idx;
                i += 1;
                if is_tpl {
                    let s_line = line;
                    let has_more = scan_template_part(bytes, &mut i, &mut line, &mut line_start)?;
                    out.push(Tok {
                        kind: if has_more {
                            TokKind::TplHead
                        } else {
                            TokKind::TplTail
                        },
                        start: start as u32,
                        end: i as u32,
                        line: s_line,
                        col,
                        end_line: line,
                        end_col: (i - line_start) as u32,
                    });
                    if has_more {
                        delim_stack.push((close_idx, TokKind::LBrace, true));
                    }
                } else {
                    out.push(Tok {
                        kind: TokKind::RBrace,
                        start: start as u32,
                        end: i as u32,
                        line,
                        col,
                        end_line: line,
                        end_col: (i - line_start) as u32,
                    });
                }
            }
            b'(' => {
                let idx = out.len() as u32;
                delim_stack.push((idx, TokKind::LParen, false));
                i += 1;
                out.push(Tok {
                    kind: TokKind::LParen,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b')' => {
                let (open_idx, open_kind, _) = delim_stack.pop()?;
                if open_kind != TokKind::LParen {
                    return None;
                }
                let close_idx = out.len() as u32;
                if close_of.len() <= open_idx as usize {
                    close_of.resize(open_idx as usize + 1, u32::MAX);
                }
                close_of[open_idx as usize] = close_idx;
                i += 1;
                out.push(Tok {
                    kind: TokKind::RParen,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'[' => {
                let idx = out.len() as u32;
                delim_stack.push((idx, TokKind::LBracket, false));
                i += 1;
                out.push(Tok {
                    kind: TokKind::LBracket,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b']' => {
                let (open_idx, open_kind, _) = delim_stack.pop()?;
                if open_kind != TokKind::LBracket {
                    return None;
                }
                let close_idx = out.len() as u32;
                if close_of.len() <= open_idx as usize {
                    close_of.resize(open_idx as usize + 1, u32::MAX);
                }
                close_of[open_idx as usize] = close_idx;
                i += 1;
                out.push(Tok {
                    kind: TokKind::RBracket,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'.' => {
                let kind = if i + 2 < len && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' {
                    i += 3;
                    TokKind::Spread
                } else {
                    i += 1;
                    TokKind::Dot
                };
                out.push(Tok {
                    kind,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'?' => {
                let kind = if i + 1 < len
                    && bytes[i + 1] == b'.'
                    && !(i + 2 < len && bytes[i + 2].is_ascii_digit())
                {
                    i += 2;
                    TokKind::QDot
                } else if i + 1 < len && bytes[i + 1] == b'?' {
                    i += if i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Question
                };
                out.push(Tok {
                    kind,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'=' => {
                let kind = if i + 1 < len && bytes[i + 1] == b'>' {
                    i += 2;
                    TokKind::Arrow
                } else if i + 1 < len && bytes[i + 1] == b'=' {
                    i += if i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Eq
                };
                out.push(Tok {
                    kind,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b';' => {
                i += 1;
                out.push(Tok {
                    kind: TokKind::Semi,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b',' => {
                i += 1;
                out.push(Tok {
                    kind: TokKind::Comma,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b':' => {
                i += 1;
                out.push(Tok {
                    kind: TokKind::Colon,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'*' => {
                let kind = if i + 1 < len && (bytes[i + 1] == b'=' || bytes[i + 1] == b'*') {
                    i += if bytes[i + 1] == b'*' && i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Star
                };
                out.push(Tok {
                    kind,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'!' | b'+' | b'-' | b'&' | b'|' | b'^' | b'~' | b'%' | b'<' | b'>' => {
                // Multi-char operators (`!==`, `>>>=`, `&&=`, `++`, etc.).
                i += 1;
                if i < len {
                    let c2 = bytes[i];
                    if (b == c2 && matches!(b, b'+' | b'-' | b'&' | b'|' | b'<' | b'>'))
                        || c2 == b'='
                    {
                        i += 1;
                        if i < len
                            && (bytes[i] == b'=' || (b == b'>' && c2 == b'>' && bytes[i] == b'>'))
                        {
                            i += 1;
                            if b == b'>' && i < len && bytes[i] == b'=' {
                                i += 1;
                            }
                        }
                    }
                }
                out.push(Tok {
                    kind: TokKind::OtherOp,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            _ => {
                // Unknown character (e.g. `@` decorator, stray non-ASCII punctuation):
                // bail to tree-sitter for exact handling.
                return None;
            }
        }
    }

    if !delim_stack.is_empty() {
        return None;
    }
    if close_of.len() < out.len() {
        close_of.resize(out.len(), u32::MAX);
    }
    out.push(Tok {
        kind: TokKind::Eof,
        start: len as u32,
        end: len as u32,
        line,
        col: (len - line_start) as u32,
        end_line: line,
        end_col: (len - line_start) as u32,
    });
    Some(())
}

/// Reserved words are ordinary names after `.` / `?.` (`map.delete(k)`,
/// `p.catch(f)`, `key.export()`) and as method names (`delete(key) { .. }`,
/// `get class() { .. }`, `async import(..) { .. }`). Lexed as keywords there,
/// those methods and the calls to them were lost. A keyword is a method name
/// when it follows `{`, `}`, `;`, `,`, `*` or a member modifier and is
/// followed by `( .. )` and then `{`.
fn demote_keyword_names(toks: &mut [Tok], close_of: &[u32]) {
    for i in 0..toks.len() {
        let TokKind::Kw(kw) = toks[i].kind else {
            continue;
        };
        let prev = i.checked_sub(1).map(|p| toks[p].kind);
        let name = if matches!(prev, Some(TokKind::Dot | TokKind::QDot)) {
            true
        } else {
            let after_modifier = matches!(
                prev,
                Some(
                    TokKind::Star | TokKind::Kw(JsKw::Get | JsKw::Set | JsKw::Static | JsKw::Async)
                )
            );
            let statement_kw = matches!(
                kw,
                JsKw::If
                    | JsKw::Else
                    | JsKw::For
                    | JsKw::While
                    | JsKw::Do
                    | JsKw::Switch
                    | JsKw::Catch
                    | JsKw::With
                    | JsKw::Case
                    | JsKw::New
            );
            let method_start = after_modifier
                || matches!(
                    prev,
                    None | Some(TokKind::LBrace | TokKind::RBrace | TokKind::Semi | TokKind::Comma)
                );
            method_start
                && !matches!(kw, JsKw::Function)
                && (after_modifier || !statement_kw)
                && toks.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen)
                && close_of
                    .get(i + 1)
                    .and_then(|&c| toks.get(c as usize + 1))
                    .is_some_and(|t| t.kind == TokKind::LBrace)
        };
        if name {
            toks[i].kind = TokKind::Ident;
        }
    }
}

#[inline]
fn is_prop_name(kind: TokKind) -> bool {
    matches!(kind, TokKind::Ident | TokKind::Kw(_))
}

#[inline]
fn is_control_kw(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::Kw(
            JsKw::If
                | JsKw::Else
                | JsKw::For
                | JsKw::While
                | JsKw::Do
                | JsKw::Switch
                | JsKw::Catch
                | JsKw::With
                | JsKw::Function
                | JsKw::Class
                | JsKw::Return
                | JsKw::Throw
                | JsKw::New
                | JsKw::Delete
                | JsKw::Typeof
                | JsKw::Void
                | JsKw::Yield
                | JsKw::Await
                | JsKw::Import
                | JsKw::Export
                | JsKw::Case
        )
    )
}

#[inline]
fn unquote_js_str(s: &str) -> &str {
    s.trim_matches(|c| c == '"' || c == '\'' || c == '`')
}

#[inline]
fn is_ident_like(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::Ident
            | TokKind::Kw(
                JsKw::Get | JsKw::Set | JsKw::From | JsKw::Async | JsKw::Static | JsKw::Of
            )
    )
}

/// If `toks[rhs..]` starts a function expression (`[async] function[*][name](...){...}`)
/// or arrow function (`[async] (...) => ...` or `[async] ident => ...`), return
/// `Some(end_tok_idx)` for the declaration's closing span.
fn match_fn_or_arrow(toks: &[Tok], close_of: &[u32], mut j: usize) -> Option<usize> {
    let n = toks.len();
    if j >= n {
        return None;
    }
    if toks[j].kind == TokKind::Kw(JsKw::Async) {
        j += 1;
        if j >= n {
            return None;
        }
    }
    match toks[j].kind {
        TokKind::Kw(JsKw::Function) => {
            j += 1;
            if j < n && toks[j].kind == TokKind::Star {
                j += 1;
            }
            if j < n && is_ident_like(toks[j].kind) {
                j += 1;
            }
            if j < n && toks[j].kind == TokKind::LParen {
                let rp = close_of[j] as usize;
                if rp + 1 < n && toks[rp + 1].kind == TokKind::LBrace {
                    return Some(close_of[rp + 1] as usize);
                }
            }
            None
        }
        TokKind::LParen => {
            let rp = close_of[j] as usize;
            if rp + 1 < n && toks[rp + 1].kind == TokKind::Arrow {
                let body = rp + 2;
                if body < n && toks[body].kind == TokKind::LBrace {
                    return Some(close_of[body] as usize);
                }
                return Some(find_expr_end(toks, close_of, body));
            }
            None
        }
        k if is_ident_like(k) => {
            if j + 1 < n && toks[j + 1].kind == TokKind::Arrow {
                let body = j + 2;
                if body < n && toks[body].kind == TokKind::LBrace {
                    return Some(close_of[body] as usize);
                }
                return Some(find_expr_end(toks, close_of, body));
            }
            None
        }
        _ => None,
    }
}

/// Approximate end token of a single-expression arrow body (up to `;`, `,`, `)`,
/// `]`, `}`, or newline on the same nesting level).
fn find_expr_end(toks: &[Tok], close_of: &[u32], start: usize) -> usize {
    let mut k = start;
    let n = toks.len().saturating_sub(1); // exclude Eof
    while k < n {
        match toks[k].kind {
            TokKind::LBrace | TokKind::LParen | TokKind::LBracket => {
                k = close_of[k] as usize + 1;
            }
            TokKind::Semi
            | TokKind::Comma
            | TokKind::RParen
            | TokKind::RBracket
            | TokKind::RBrace => {
                break;
            }
            _ => {
                k += 1;
            }
        }
    }
    k.saturating_sub(1).max(start.min(n.saturating_sub(1)))
}

#[inline]
fn span_between(start_tok: &Tok, end_tok: &Tok) -> Span {
    Span {
        start_line: start_tok.line as usize,
        start_column: start_tok.col as usize,
        end_line: end_tok.end_line as usize,
        end_column: end_tok.end_col as usize,
    }
}

/// Extract symbols, imports, and (optionally) references from JavaScript source
/// without invoking tree-sitter. Returns `None` on malformed or unsupported
/// syntax so the caller falls back to tree-sitter.
#[allow(clippy::type_complexity)]
pub(super) fn extract_js_source(
    source: &str,
    extract_refs: bool,
) -> Option<(Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>)> {
    thread_local! {
        static TOKS: std::cell::RefCell<Vec<Tok>> = const { std::cell::RefCell::new(Vec::new()) };
        static CLOSE_OF: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    TOKS.with(|toks_cell| {
        CLOSE_OF.with(|close_cell| {
            let mut toks = toks_cell.borrow_mut();
            let mut close_of = close_cell.borrow_mut();
            lex_js(source, &mut toks, &mut close_of)?;
            demote_keyword_names(&mut toks, &close_of);
            let n = toks.len().saturating_sub(1); // exclude Eof

            let mut symbols: Vec<Symbol> = Vec::new();
            let mut imports: Vec<ImportStatement> = Vec::new();
            let mut refs: Vec<SymbolRef> = Vec::new();

            let mut def_ranges: FxHashSet<(u32, u32)> = FxHashSet::default();
            let mut seen_refs: FxHashMap<(u32, u32), usize> = FxHashMap::default();
            let mut ref_ranges: Vec<(u32, u32)> = Vec::new();
            let mut class_bodies: FxHashSet<usize> = FxHashSet::default();

            macro_rules! record_def {
                ($tok:expr, $sym_type:expr, $span:expr) => {{
                    let t: &Tok = $tok;
                    let name = t.text(source);
                    if !name.is_empty() && def_ranges.insert((t.start, t.end)) {
                        symbols.push(Symbol {
                            name: name.to_string(),
                            symbol_type: $sym_type,
                            line: t.line as usize,
                            column: t.col as usize,
                            is_definition: true,
                            container: None,
                            span: Some($span),
                        });
                    }
                }};
            }

            macro_rules! record_ref {
                ($start:expr, $end:expr, $line:expr, $col:expr, $name:expr, $kind:expr) => {{
                    let name: &str = $name;
                    if extract_refs && !name.is_empty() {
                        let key = ($start, $end);
                        if let Some(&idx) = seen_refs.get(&key) {
                            if $kind.rank() > refs[idx].kind.rank() {
                                refs[idx].kind = $kind;
                            }
                        } else {
                            let idx = refs.len();
                            seen_refs.insert(key, idx);
                            ref_ranges.push(key);
                            refs.push(SymbolRef {
                                name: name.to_string(),
                                line: $line,
                                column: $col,
                                kind: $kind,
                            });
                        }
                    }
                }};
            }

            // Track open `{` token indices so we know if we're directly inside a class body.
            let mut open_braces: Vec<usize> = Vec::with_capacity(16);
            // Track ternary `?` depth per paren/brace level so `a ? b : () => {}` isn't
            // mistaken for an object literal `key: () => {}`.
            let mut ternary_depth = 0u32;

            let mut i = 0usize;
            while i < n {
                let tok = toks[i];
                match tok.kind {
                    TokKind::LBrace => {
                        open_braces.push(i);
                        i += 1;
                        continue;
                    }
                    TokKind::RBrace => {
                        open_braces.pop();
                        i += 1;
                        continue;
                    }
                    TokKind::Question => {
                        ternary_depth += 1;
                        i += 1;
                        continue;
                    }
                    TokKind::Semi => {
                        ternary_depth = 0;
                        i += 1;
                        continue;
                    }
                    // 1. `class Name [extends ...] { ... }`
                    TokKind::Kw(JsKw::Class) => {
                        let class_start = i;
                        let mut j = i + 1;
                        let name_tok = if j < n && is_ident_like(toks[j].kind) {
                            let t = j;
                            j += 1;
                            Some(t)
                        } else {
                            None
                        };
                        // Advance to the class body `{`, skipping `extends <expr>`.
                        while j < n && toks[j].kind != TokKind::LBrace {
                            match toks[j].kind {
                                TokKind::LParen | TokKind::LBracket => {
                                    j = close_of[j] as usize + 1;
                                }
                                TokKind::Semi => break,
                                _ => j += 1,
                            }
                        }
                        if j < n && toks[j].kind == TokKind::LBrace {
                            let end_brace = close_of[j] as usize;
                            class_bodies.insert(j);
                            if let Some(nt) = name_tok {
                                record_def!(
                                    &toks[nt],
                                    SymbolType::Class,
                                    span_between(&toks[class_start], &toks[end_brace])
                                );
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 2. `[async] function [*] Name (...) { ... }`
                    TokKind::Kw(JsKw::Function) => {
                        let fn_start = if i > 0 && toks[i - 1].kind == TokKind::Kw(JsKw::Async) {
                            i - 1
                        } else {
                            i
                        };
                        let mut j = i + 1;
                        if j < n && toks[j].kind == TokKind::Star {
                            j += 1;
                        }
                        if j < n && is_ident_like(toks[j].kind) {
                            let nt = j;
                            j += 1;
                            if j < n && toks[j].kind == TokKind::LParen {
                                let rp = close_of[j] as usize;
                                if rp + 1 < n && toks[rp + 1].kind == TokKind::LBrace {
                                    let end_brace = close_of[rp + 1] as usize;
                                    record_def!(
                                        &toks[nt],
                                        SymbolType::Function,
                                        span_between(&toks[fn_start], &toks[end_brace])
                                    );
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 3. `import ... from '...'` / `import '...'` / `import('...')`
                    TokKind::Kw(JsKw::Import) => {
                        let prev_kind = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let is_member_access =
                            matches!(prev_kind, Some(TokKind::Dot | TokKind::QDot));
                        if !is_member_access {
                            if i + 1 < n && toks[i + 1].kind == TokKind::LParen {
                                // Dynamic `import('...')` / `import(\`...\`)`
                                if i + 3 < n
                                    && matches!(toks[i + 2].kind, TokKind::Str | TokKind::TplPlain)
                                    && matches!(toks[i + 3].kind, TokKind::RParen | TokKind::Comma)
                                {
                                    let p = unquote_js_str(toks[i + 2].text(source));
                                    if !p.is_empty() {
                                        imports.push(ImportStatement {
                                            path: p.to_string(),
                                            line: tok.line as usize,
                                            import_type: ImportType::JavaScript,
                                        });
                                    }
                                }
                            } else if i + 1 < n && toks[i + 1].kind == TokKind::Str {
                                // Side-effect `import './poly'`
                                let p = unquote_js_str(toks[i + 1].text(source));
                                if !p.is_empty() {
                                    imports.push(ImportStatement {
                                        path: p.to_string(),
                                        line: tok.line as usize,
                                        import_type: ImportType::JavaScript,
                                    });
                                }
                            } else if i + 1 < n && toks[i + 1].kind != TokKind::Dot {
                                // `import ... from '...'`
                                let mut j = i + 1;
                                while j < n {
                                    match toks[j].kind {
                                        TokKind::LBrace => {
                                            j = close_of[j] as usize + 1;
                                        }
                                        TokKind::Kw(JsKw::From) => {
                                            if j + 1 < n && toks[j + 1].kind == TokKind::Str {
                                                let p = unquote_js_str(toks[j + 1].text(source));
                                                if !p.is_empty() {
                                                    imports.push(ImportStatement {
                                                        path: p.to_string(),
                                                        line: tok.line as usize,
                                                        import_type: ImportType::JavaScript,
                                                    });
                                                }
                                            }
                                            break;
                                        }
                                        TokKind::Semi | TokKind::RBrace => break,
                                        _ => j += 1,
                                    }
                                }
                            }
                            i += 1;
                            continue;
                        }
                    }
                    // 4. `export ... from '...'` and `export name = <val>`
                    TokKind::Kw(JsKw::Export) => {
                        if i + 1 < n && matches!(toks[i + 1].kind, TokKind::LBrace | TokKind::Star)
                        {
                            let mut j = i + 1;
                            while j < n {
                                match toks[j].kind {
                                    TokKind::LBrace => {
                                        j = close_of[j] as usize + 1;
                                    }
                                    TokKind::Kw(JsKw::From) => {
                                        if j + 1 < n && toks[j + 1].kind == TokKind::Str {
                                            let p = unquote_js_str(toks[j + 1].text(source));
                                            if !p.is_empty() {
                                                imports.push(ImportStatement {
                                                    path: p.to_string(),
                                                    line: tok.line as usize,
                                                    import_type: ImportType::JavaScript,
                                                });
                                            }
                                        }
                                        break;
                                    }
                                    TokKind::Semi | TokKind::RBrace => break,
                                    _ => j += 1,
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 5. `new Ctor(...)` / `new a.b.Ctor(...)` -> `@reference.class` (`RefKind::Type`)
                    TokKind::Kw(JsKw::New) => {
                        if extract_refs && i + 1 < n && toks[i + 1].kind == TokKind::Ident {
                            // Skip `new.target`
                            let start_tok = toks[i + 1];
                            let mut end_tok = start_tok;
                            let mut j = i + 2;
                            while j + 1 < n
                                && toks[j].kind == TokKind::Dot
                                && is_prop_name(toks[j + 1].kind)
                            {
                                end_tok = toks[j + 1];
                                j += 2;
                            }
                            let name = &source[start_tok.start as usize..end_tok.end as usize];
                            record_ref!(
                                start_tok.start,
                                end_tok.end,
                                start_tok.line,
                                start_tok.col,
                                name,
                                RefKind::Type
                            );
                        }
                        i += 1;
                        continue;
                    }
                    // 6. `=` assignment or variable declarator to function/arrow:
                    //    `const f = () => {}`, `f = function() {}`, `a.b = () => {}`
                    TokKind::Eq => {
                        if i > 0 && is_prop_name(toks[i - 1].kind) {
                            let lhs = toks[i - 1];
                            let is_member = i >= 2 && toks[i - 2].kind == TokKind::Dot;
                            // `x = function x() {}`: the named function records
                            // itself; recording `x` here too made a duplicate
                            // that sat inside itself (`init.init`).
                            let mut f = i + 1;
                            if f < n && toks[f].kind == TokKind::Kw(JsKw::Async) {
                                f += 1;
                            }
                            let same_named_fn = f + 1 < n
                                && toks[f].kind == TokKind::Kw(JsKw::Function)
                                && toks[f + 1].text(source) == lhs.text(source);
                            if (is_member || is_ident_like(lhs.kind)) && !same_named_fn {
                                if let Some(end_idx) = match_fn_or_arrow(&toks, &close_of, i + 1) {
                                    let decl_start = if i >= 2
                                        && matches!(
                                            toks[i - 2].kind,
                                            TokKind::Kw(JsKw::Const | JsKw::Let | JsKw::Var)
                                        ) {
                                        i - 2
                                    } else {
                                        i - 1
                                    };
                                    record_def!(
                                        &lhs,
                                        SymbolType::Function,
                                        span_between(&toks[decl_start], &toks[end_idx])
                                    );
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 7. `:` object literal pair `key: () => {}` / `key: function() {}`
                    TokKind::Colon => {
                        if ternary_depth > 0 {
                            ternary_depth -= 1;
                        } else if i > 0 && is_prop_name(toks[i - 1].kind) {
                            let prev_before = if i >= 2 { Some(toks[i - 2].kind) } else { None };
                            if matches!(prev_before, Some(TokKind::LBrace | TokKind::Comma))
                                && match_fn_or_arrow(&toks, &close_of, i + 1).is_some()
                            {
                                // Match `scope::declaration_of`, which does not climb
                                // `pair.key`, so object-literal pairs don't enclose nested defs.
                                record_def!(
                                    &toks[i - 1],
                                    SymbolType::Function,
                                    span_between(&toks[i - 1], &toks[i - 1])
                                );
                            }
                        }
                        i += 1;
                        continue;
                    }
                    _ => {}
                }

                // 8. Method definitions (`foo(...) { ... }`) & call references (`foo(...)`, `a.b(...)`)
                if is_prop_name(tok.kind) && i + 1 < n && toks[i + 1].kind == TokKind::LParen {
                    let rp = close_of[i + 1] as usize;
                    let prev_kind = if i > 0 { Some(toks[i - 1].kind) } else { None };
                    let is_member_access = matches!(prev_kind, Some(TokKind::Dot | TokKind::QDot));
                    let in_class_body = open_braces
                        .last()
                        .is_some_and(|b_idx| class_bodies.contains(b_idx));

                    // Check for method definition: `[static] [async] [get|set] [*] name(...) { ... }`
                    let followed_by_brace = rp + 1 < n && toks[rp + 1].kind == TokKind::LBrace;
                    let is_method_def = followed_by_brace
                        && !is_member_access
                        && !is_control_kw(tok.kind)
                        && (in_class_body
                            || matches!(
                                prev_kind,
                                Some(
                                    TokKind::LBrace
                                        | TokKind::Comma
                                        | TokKind::Kw(
                                            JsKw::Async | JsKw::Get | JsKw::Set | JsKw::Static
                                        )
                                        | TokKind::Star
                                )
                            ));

                    if is_method_def {
                        // Walk back over modifiers (`static`, `async`, `get`, `set`, `*`) for span start.
                        let mut m_start = i;
                        while m_start > 0
                            && matches!(
                                toks[m_start - 1].kind,
                                TokKind::Kw(JsKw::Static | JsKw::Async | JsKw::Get | JsKw::Set)
                                    | TokKind::Star
                            )
                        {
                            m_start -= 1;
                        }
                        let end_brace = close_of[rp + 1] as usize;
                        record_def!(
                            &tok,
                            SymbolType::Method,
                            span_between(&toks[m_start], &toks[end_brace])
                        );
                    } else if is_member_access {
                        // `obj.method(...)` -> `@reference.call`
                        // Skip if preceded by `new` (`new a.b()` already captured as `RefKind::Type`).
                        let mut k = i;
                        let mut after_new = false;
                        while k >= 2 && matches!(toks[k - 1].kind, TokKind::Dot | TokKind::QDot) {
                            k -= 2;
                        }
                        if k > 0 && toks[k - 1].kind == TokKind::Kw(JsKw::New) {
                            after_new = true;
                        }
                        if !after_new {
                            record_ref!(
                                tok.start,
                                tok.end,
                                tok.line,
                                tok.col,
                                tok.text(source),
                                RefKind::Call
                            );
                        }
                    } else if is_ident_like(tok.kind) {
                        let name = tok.text(source);
                        if name == "require" {
                            // `require('...')` / `require(\`...\`)` -> import (not a call ref, per JS tags.scm `#not-match? @name "^(require)$"`).
                            if i + 3 < n
                                && matches!(toks[i + 2].kind, TokKind::Str | TokKind::TplPlain)
                                && matches!(toks[i + 3].kind, TokKind::RParen | TokKind::Comma)
                            {
                                let p = unquote_js_str(toks[i + 2].text(source));
                                if !p.is_empty() {
                                    imports.push(ImportStatement {
                                        path: p.to_string(),
                                        line: tok.line as usize,
                                        import_type: ImportType::JavaScript,
                                    });
                                }
                            }
                        } else if !matches!(
                            prev_kind,
                            Some(
                                TokKind::Kw(JsKw::Function | JsKw::New | JsKw::Class)
                                    | TokKind::Star
                            )
                        ) {
                            record_ref!(tok.start, tok.end, tok.line, tok.col, name, RefKind::Call);
                        }
                    }
                }

                i += 1;
            }

            // Tagged templates (`dedent`...``, `String.raw`...``) are calls.
            for k in 0..n.saturating_sub(1) {
                let tok = toks[k];
                if tok.kind == TokKind::Ident
                    && matches!(toks[k + 1].kind, TokKind::TplPlain | TokKind::TplHead)
                {
                    record_ref!(
                        tok.start,
                        tok.end,
                        tok.line,
                        tok.col,
                        tok.text(source),
                        RefKind::Call
                    );
                }
            }

            // Drop references that coincide with a definition's name byte range.
            if !def_ranges.is_empty() && !refs.is_empty() {
                let mut write = 0usize;
                for (read, range) in ref_ranges.iter().enumerate().take(refs.len()) {
                    if !def_ranges.contains(range) {
                        if write != read {
                            refs.swap(write, read);
                        }
                        write += 1;
                    }
                }
                refs.truncate(write);
            }

            symbols.sort_by_key(|s| s.line);
            super::scope::link(&mut symbols);
            refs.sort_by_key(|r| (r.line, r.column));
            if toks.capacity() > 8_192 {
                toks.clear();
                toks.shrink_to(8_192);
            }
            if close_of.capacity() > 8_192 {
                close_of.clear();
                close_of.shrink_to(8_192);
            }
            Some((symbols, imports, refs))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `x = function x() {}` is one definition, not two nested in each
    /// other (Express's `app.init = function init()` showed as `init.init`).
    #[test]
    fn same_named_function_expression_is_one_definition() {
        let src = "app.init = function init() {\n  return 1;\n};\nvar isWindow = function isWindow(o) { return o; };\nvar other = function inner() {};\n";
        let (syms, _, _) = extract_js_source(src, true).expect("fast path");
        let got: Vec<(&str, Option<&str>)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.container.as_deref()))
            .collect();
        assert_eq!(
            got.iter().filter(|(n, _)| *n == "init").count(),
            1,
            "{got:?}"
        );
        assert!(
            got.contains(&("init", None)) && got.contains(&("isWindow", None)),
            "{got:?}"
        );
        assert!(got.iter().any(|(n, _)| *n == "other"), "{got:?}");
    }
    use crate::symbols::SymbolExtractor;
    use std::path::Path;

    #[test]
    fn test_js_fast_parity_with_tree_sitter() {
        let source = r#"
import foo from './foo';
import { a, b } from './bar';
export { c } from './baz';
const dep = require('./dep');

class Store {
    constructor() { this.items = []; }
    add(item) { this.items.push(item); }
    get size() { return this.items.length; }
    static create() { return new Store(); }
    async fetchAll() { return await helper(this.items); }
}

const onClick = (e) => e.preventDefault();
const legacy = function (x) { return x + 1; };
function* ids() { yield 1; }
function topLevel(a, b) {
    const re = /foo\/[a-z]+\/bar/gi;
    const msg = `hello ${formatName(a)} world`;
    return new Map(a.entries());
}
const obj = {
    handler: () => doWork(),
    shorthand(x) { return process(x); },
};
obj.dynamic = function () { return 42; };
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_js_source(source, true).expect("js_fast should succeed");
        let ext = SymbolExtractor::new(Path::new("test.js"));
        let (ts_syms, ts_imps, ts_refs) = ext
            .extract_all_with_refs_tree_sitter(source)
            .expect("tree-sitter should succeed");

        let norm_syms = |v: &[Symbol]| -> Vec<(String, SymbolType, usize, Option<String>)> {
            let mut out: Vec<_> = v
                .iter()
                .map(|s| (s.name.clone(), s.symbol_type, s.line, s.container.clone()))
                .collect();
            out.sort_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)));
            out
        };
        assert_eq!(norm_syms(&fast_syms), norm_syms(&ts_syms));

        let norm_imps = |v: &[ImportStatement]| -> Vec<(String, usize)> {
            let mut out: Vec<_> = v.iter().map(|i| (i.path.clone(), i.line)).collect();
            out.sort();
            out
        };
        assert_eq!(norm_imps(&fast_imps), norm_imps(&ts_imps));

        let norm_refs = |v: &[SymbolRef]| -> Vec<(String, u32, u32, RefKind)> {
            let mut out: Vec<_> = v
                .iter()
                .map(|r| (r.name.clone(), r.line, r.column, r.kind))
                .collect();
            out.sort_by(|a, b| a.1.cmp(&b.1).then(a.2.cmp(&b.2)).then(a.0.cmp(&b.0)));
            out
        };
        assert_eq!(norm_refs(&fast_refs), norm_refs(&ts_refs));
    }

    #[test]
    fn test_js_fast_import_edge_cases() {
        let source = "\u{feff}import dep from './dep.js';\n\
export async function run(runner) {\n\
  await runner.import('/fixtures/not-a-module.js');\n\
  await import('./real-dynamic.js');\n\
}\n";
        let (_, fast_imps, _) = extract_js_source(source, true).expect("js_fast should succeed");
        let ext = SymbolExtractor::new(Path::new("edge.js"));
        let (_, ts_imps, _) = ext
            .extract_all_with_refs_tree_sitter(source)
            .expect("tree-sitter should succeed");
        let mut fast_paths: Vec<&str> = fast_imps.iter().map(|i| i.path.as_str()).collect();
        let mut ts_paths: Vec<&str> = ts_imps.iter().map(|i| i.path.as_str()).collect();
        fast_paths.sort();
        ts_paths.sort();
        assert_eq!(fast_paths, ts_paths);
        assert_eq!(fast_paths, vec!["./dep.js", "./real-dynamic.js"]);
    }

    #[test]
    fn test_js_fast_malformed_falls_back_cleanly() {
        assert!(extract_js_source("function broken( { return 1;", true).is_none());
        assert!(extract_js_source("const s = 'unterminated\n", true).is_none());
        assert!(extract_js_source("/* unclosed comment", true).is_none());
        assert!(extract_js_source("const t = `unclosed ${x}", true).is_none());
    }

    fn has_def(v: &[Symbol], name: &str, line: usize) -> bool {
        v.iter().any(|s| s.name == name && s.line == line)
    }

    fn has_call(v: &[SymbolRef], name: &str, line: u32) -> bool {
        v.iter()
            .any(|r| r.name == name && r.line == line && r.kind == RefKind::Call)
    }

    /// Reserved words are method names and member names: they were lexed as
    /// keywords and the methods and calls disappeared.
    #[test]
    fn test_js_fast_reserved_word_method_names() {
        let src = r#"class Store {
  delete(key) { return this.map.delete(key); }
  get class() { return 1; }
  async import(spec) { return spec; }
  return() { return { done: true }; }
}
const api = { export(fmt) { return fmt; }, delete() {} };
p.catch(onError).finally(done);
key.export();
cb?.();
const s = dedent`text`;
try { run(); } catch (e) { report(e); }
"#;
        let (syms, _, refs) = extract_js_source(src, true).expect("fast path");
        for (name, line) in [
            ("delete", 1),
            ("class", 2),
            ("import", 3),
            ("return", 4),
            ("export", 6),
            ("delete", 6),
        ] {
            assert!(
                has_def(&syms, name, line),
                "{name}:{line} missing: {syms:?}"
            );
        }
        assert!(!syms.iter().any(|s| s.name == "catch"), "{syms:?}");
        for (name, line) in [
            ("delete", 1),
            ("catch", 7),
            ("finally", 7),
            ("export", 8),
            ("dedent", 10),
            ("run", 11),
            ("report", 11),
        ] {
            assert!(
                has_call(&refs, name, line),
                "call {name}:{line} missing: {refs:?}"
            );
        }
    }
}
