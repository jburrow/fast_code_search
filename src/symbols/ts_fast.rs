//! Native zero-AST single-pass TypeScript (`.ts`, `.mts`, `.cts`, `.tsx`)
//! symbol, reference, and import extractor.
//!
//! Replaces tree-sitter's GLR parser, `QueryCursor`, and multiple AST walks on
//! valid TypeScript files with a direct byte-level lexer and single-pass
//! structural scanner (~25-40x faster). On malformed or ambiguous syntax
//! (unclosed strings/comments/regexes/templates, unbalanced delimiters, or
//! JSX text containing unescaped quotes) returns `None` so the caller
//! transparently falls back to `tree-sitter-typescript`.

use super::extractor::{ImportStatement, ImportType, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsKw {
    Function,
    Class,
    Interface,
    Type,
    Enum,
    Namespace,
    Module,
    Abstract,
    Declare,
    Readonly,
    Public,
    Private,
    Protected,
    Override,
    Implements,
    As,
    Satisfies,
    Keyof,
    Infer,
    Is,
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
    Kw(TsKw),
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
    Lt,
    Gt,
    LtSlash,
    SlashGt,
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
    Pipe,
    Amp,
    Bang,
    At,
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

/// Lookup table for TS/JS identifier continuation bytes (`[A-Za-z0-9_$]` or non-ASCII).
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
fn classify_kw(s: &str) -> Option<TsKw> {
    match s.len() {
        2 => match s {
            "if" => Some(TsKw::If),
            "in" => Some(TsKw::In),
            "of" => Some(TsKw::Of),
            "do" => Some(TsKw::Do),
            "as" => Some(TsKw::As),
            "is" => Some(TsKw::Is),
            _ => None,
        },
        3 => match s {
            "var" => Some(TsKw::Var),
            "let" => Some(TsKw::Let),
            "new" => Some(TsKw::New),
            "for" => Some(TsKw::For),
            "try" => Some(TsKw::Try),
            "get" => Some(TsKw::Get),
            "set" => Some(TsKw::Set),
            _ => None,
        },
        4 => match s {
            "type" => Some(TsKw::Type),
            "enum" => Some(TsKw::Enum),
            "else" => Some(TsKw::Else),
            "case" => Some(TsKw::Case),
            "this" => Some(TsKw::This),
            "void" => Some(TsKw::Void),
            "with" => Some(TsKw::With),
            "from" => Some(TsKw::From),
            "true" => Some(TsKw::True),
            "null" => Some(TsKw::Null),
            _ => None,
        },
        5 => match s {
            "const" => Some(TsKw::Const),
            "class" => Some(TsKw::Class),
            "async" => Some(TsKw::Async),
            "await" => Some(TsKw::Await),
            "while" => Some(TsKw::While),
            "catch" => Some(TsKw::Catch),
            "throw" => Some(TsKw::Throw),
            "yield" => Some(TsKw::Yield),
            "super" => Some(TsKw::Super),
            "false" => Some(TsKw::False),
            "break" => Some(TsKw::Break),
            "keyof" => Some(TsKw::Keyof),
            "infer" => Some(TsKw::Infer),
            _ => None,
        },
        6 => match s {
            "return" => Some(TsKw::Return),
            "import" => Some(TsKw::Import),
            "export" => Some(TsKw::Export),
            "static" => Some(TsKw::Static),
            "switch" => Some(TsKw::Switch),
            "typeof" => Some(TsKw::Typeof),
            "delete" => Some(TsKw::Delete),
            "module" => Some(TsKw::Module),
            "public" => Some(TsKw::Public),
            _ => None,
        },
        7 => match s {
            "default" => Some(TsKw::Default),
            "finally" => Some(TsKw::Finally),
            "extends" => Some(TsKw::Extends),
            "declare" => Some(TsKw::Declare),
            "private" => Some(TsKw::Private),
            _ => None,
        },
        8 => match s {
            "function" => Some(TsKw::Function),
            "continue" => Some(TsKw::Continue),
            "debugger" => Some(TsKw::Debugger),
            "abstract" => Some(TsKw::Abstract),
            "readonly" => Some(TsKw::Readonly),
            "override" => Some(TsKw::Override),
            _ => None,
        },
        9 => match s {
            "interface" => Some(TsKw::Interface),
            "namespace" => Some(TsKw::Namespace),
            "protected" => Some(TsKw::Protected),
            "satisfies" => Some(TsKw::Satisfies),
            "undefined" => Some(TsKw::Undefined),
            _ => None,
        },
        10 => match s {
            "implements" => Some(TsKw::Implements),
            "instanceof" => Some(TsKw::Instanceof),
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
                | TokKind::Pipe
                | TokKind::Amp
                | TokKind::Bang
                | TokKind::Lt
                | TokKind::OtherOp
                | TokKind::TplHead
                | TokKind::Spread
                | TokKind::Kw(
                    TsKw::Return
                        | TsKw::Case
                        | TsKw::Throw
                        | TsKw::In
                        | TsKw::Of
                        | TsKw::Typeof
                        | TsKw::Void
                        | TsKw::Delete
                        | TsKw::New
                        | TsKw::Yield
                        | TsKw::Await
                        | TsKw::Else
                        | TsKw::Do
                        | TsKw::Export
                        | TsKw::Default
                        | TsKw::Instanceof
                        | TsKw::As
                        | TsKw::Satisfies
                        | TsKw::Keyof
                )
        )
    )
}

#[inline]
fn is_ts_predefined_type(s: &str) -> bool {
    matches!(
        s,
        "any"
            | "number"
            | "boolean"
            | "string"
            | "symbol"
            | "void"
            | "unknown"
            | "never"
            | "object"
            | "bigint"
            | "undefined"
            | "null"
            | "true"
            | "false"
            | "this"
    )
}

#[inline]
fn is_ident_like(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::Ident
            | TokKind::Kw(
                TsKw::Get
                    | TsKw::Set
                    | TsKw::From
                    | TsKw::Async
                    | TsKw::Static
                    | TsKw::Of
                    | TsKw::Type
                    | TsKw::Namespace
                    | TsKw::Module
                    | TsKw::Abstract
                    | TsKw::Declare
                    | TsKw::Readonly
                    | TsKw::Override
                    | TsKw::As
                    | TsKw::Satisfies
                    | TsKw::Keyof
                    | TsKw::Infer
                    | TsKw::Is
                    | TsKw::Public
                    | TsKw::Private
                    | TsKw::Protected
                    | TsKw::Interface
                    | TsKw::Implements
            )
    )
}

/// Reserved words are ordinary names after `.` / `?.` (`map.delete(k)`,
/// `p.catch(f)`, `key.export()`) and as method names (`delete(key) { .. }`,
/// `get class() { .. }`, `async import(..) { .. }`). Lexed as keywords there,
/// those methods and the calls to them were lost. A keyword is a method name
/// when it follows `{`, `}`, `;`, `,`, `*` or a member modifier and is
/// followed by `( .. )` and then `{` or `:` (a return type).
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
                    TokKind::Star
                        | TokKind::Kw(
                            TsKw::Public
                                | TsKw::Private
                                | TsKw::Protected
                                | TsKw::Static
                                | TsKw::Override
                                | TsKw::Readonly
                                | TsKw::Abstract
                                | TsKw::Async
                                | TsKw::Get
                                | TsKw::Set
                                | TsKw::Declare
                        )
                )
            );
            let statement_kw = matches!(
                kw,
                TsKw::If
                    | TsKw::Else
                    | TsKw::For
                    | TsKw::While
                    | TsKw::Do
                    | TsKw::Switch
                    | TsKw::Catch
                    | TsKw::Case
                    | TsKw::New
            );
            // `with` is no statement in TypeScript (modules are strict), so
            // `{ with() { .. } }` is a method. A generic method
            // (`static const<T>(v: T)`) has its `(` after the `<..>`.
            let paren = match toks.get(i + 1).map(|t| t.kind) {
                Some(TokKind::Lt) if after_modifier => skip_angles(toks, close_of, i + 1),
                _ => Some(i + 1),
            };
            let method_start = after_modifier
                || matches!(
                    prev,
                    None | Some(TokKind::LBrace | TokKind::RBrace | TokKind::Semi | TokKind::Comma)
                );
            method_start
                && !matches!(kw, TsKw::Function)
                && (after_modifier || !statement_kw)
                && paren.is_some_and(|p| toks.get(p).is_some_and(|t| t.kind == TokKind::LParen))
                && paren
                    .and_then(|p| close_of.get(p))
                    .map(|&c| c as usize + 1)
                    .is_some_and(|after| match toks.get(after).map(|t| t.kind) {
                        Some(TokKind::LBrace) => true,
                        // `return (x): T => { .. }` is a statement returning
                        // an arrow function, not a method `return` with a
                        // return type: a method's type is followed by `{`.
                        Some(TokKind::Colon) => !arrow_follows_type(toks, close_of, after + 1),
                        _ => false,
                    })
        };
        if name {
            toks[i].kind = TokKind::Ident;
        }
    }
}

/// Whether the type annotation starting at `j` ends in `=>` (an arrow
/// function's return type) rather than `{` (a method body). A `=>` right
/// after `)` belongs to a function type (`publish(..): () => void { .. }`)
/// and the scan goes on to its return type.
fn arrow_follows_type(toks: &[Tok], close_of: &[u32], mut j: usize) -> bool {
    while j < toks.len() {
        match toks[j].kind {
            TokKind::Arrow if j > 0 && toks[j - 1].kind == TokKind::RParen => j += 1,
            TokKind::Arrow => return true,
            TokKind::LBrace | TokKind::Semi | TokKind::RBrace | TokKind::Comma | TokKind::Eof => {
                return false
            }
            TokKind::LParen | TokKind::LBracket => {
                j = close_of
                    .get(j)
                    .map_or(j + 1, |&c| c as usize + 1)
                    .max(j + 1);
            }
            TokKind::Lt => j = skip_angles(toks, close_of, j).unwrap_or(j + 1),
            _ => j += 1,
        }
    }
    false
}

#[inline]
fn is_prop_name(kind: TokKind) -> bool {
    matches!(kind, TokKind::Ident | TokKind::Kw(_))
}

#[inline]
fn is_member_modifier(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::Kw(
            TsKw::Public
                | TsKw::Private
                | TsKw::Protected
                | TsKw::Static
                | TsKw::Override
                | TsKw::Readonly
                | TsKw::Abstract
                | TsKw::Async
                | TsKw::Get
                | TsKw::Set
                | TsKw::Declare
        ) | TokKind::Star
    )
}

#[inline]
fn is_control_kw(kind: TokKind) -> bool {
    matches!(
        kind,
        TokKind::Kw(
            TsKw::If
                | TsKw::Else
                | TsKw::For
                | TsKw::While
                | TsKw::Do
                | TsKw::Switch
                | TsKw::Catch
                | TsKw::With
                | TsKw::Function
                | TsKw::Class
                | TsKw::Return
                | TsKw::Throw
                | TsKw::New
                | TsKw::Delete
                | TsKw::Typeof
                | TsKw::Void
                | TsKw::Yield
                | TsKw::Await
                | TsKw::Import
                | TsKw::Export
                | TsKw::Case
        )
    )
}

#[inline]
fn unquote_str(s: &str) -> &str {
    s.trim_matches(|c| c == '"' || c == '\'' || c == '`')
}

/// Scan a quoted string (`'...'` or `"..."`), positioned right after the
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
            if bytes[*i] == b'\r' && *i + 1 < len && bytes[*i + 1] == b'\n' {
                *i += 2;
                *line += 1;
                *line_start = *i;
            } else if bytes[*i] == b'\n' {
                *i += 1;
                *line += 1;
                *line_start = *i;
            } else {
                *i += 1;
            }
            continue;
        }
        if b == b'\n' || b == b'\r' {
            return None;
        }
        *i += 1;
    }
    None
}

/// Scan a regex literal `/pattern/flags`, positioned right after the opening `/`.
/// Returns `None` on unclosed regex or unescaped newline.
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
            continue;
        }
        if b == b'[' {
            in_class = true;
            *i += 1;
            continue;
        }
        if b == b']' {
            in_class = false;
            *i += 1;
            continue;
        }
        if b == b'/' && !in_class {
            *i += 1;
            while *i < len && bytes[*i].is_ascii_alphabetic() {
                *i += 1;
            }
            return Some(());
        }
        if b == b'\n' || b == b'\r' {
            return None;
        }
        *i += 1;
    }
    None
}

/// Scan a template literal part positioned right after `` ` `` or `}`.
/// Returns `Some(true)` if stopped at `${` (expression follows), `Some(false)`
/// if closed by `` ` ``, or `None` if unterminated.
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
            continue;
        }
        if b == b'\n' {
            *line += 1;
            *line_start = *i + 1;
        }
        *i += 1;
    }
    None
}

/// Tokenize TypeScript/TSX source into `out` and populate `close_of` for
/// balanced `()`, `[]`, `{}`. Returns `None` on malformed or unsupported syntax.
fn lex_ts(source: &str, is_jsx: bool, out: &mut Vec<Tok>, close_of: &mut Vec<u32>) -> Option<()> {
    out.clear();
    close_of.clear();
    let bytes = source.as_bytes();
    let len = bytes.len();
    out.reserve((len / 4).clamp(32, 65536));

    let mut i = 0usize;
    let mut line = 0u32;
    let mut line_start = 0usize;

    // Skip leading UTF-8 BOM (`\u{feff}`).
    if len >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        i = 3;
    }

    // Hashbang at start of file (`#!/usr/bin/env ...`).
    if i + 1 < len && bytes[i] == b'#' && bytes[i + 1] == b'!' {
        if let Some(nl) = memchr::memchr(b'\n', &bytes[i..]) {
            i += nl + 1;
            line = 1;
            line_start = i;
        } else {
            out.push(Tok {
                kind: TokKind::Eof,
                start: len as u32,
                end: len as u32,
                line: 0,
                col: len as u32,
                end_line: 0,
                end_col: len as u32,
            });
            return Some(());
        }
    }

    // Stack of open delimiters: `(tok_idx, kind, is_template_expr)`.
    let mut delim_stack: Vec<(u32, TokKind, bool)> = Vec::with_capacity(32);

    while i < len {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | 0x0B | 0x0C => {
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
                if let Some(rel) = memchr::memchr(b'\n', &bytes[i + 2..]) {
                    i = i + 2 + rel + 1;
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

        // JSX self-closing `/>` vs regex literal `/.../` vs division `/` / `/=`.
        if b == b'/' {
            if is_jsx && i + 1 < len && bytes[i + 1] == b'>' {
                i += 2;
                out.push(Tok {
                    kind: TokKind::SlashGt,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
                continue;
            }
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

        // Punctuation & operators.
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
                    let tpl_idx = out.len() as u32;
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
                        delim_stack.push((tpl_idx, TokKind::LBrace, true));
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
            b'<' => {
                let kind = if is_jsx && i + 1 < len && bytes[i + 1] == b'/' {
                    i += 2;
                    TokKind::LtSlash
                } else if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokKind::OtherOp
                } else if i + 1 < len && bytes[i + 1] == b'<' {
                    i += if i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Lt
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
            b'>' => {
                // Emit individual `Gt` tokens even for `>>`/`>>>` so nested
                // generics like `Array<Promise<Foo>>` balance cleanly.
                let kind = if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 2;
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Gt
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
            b'|' => {
                let kind = if i + 1 < len && (bytes[i + 1] == b'|' || bytes[i + 1] == b'=') {
                    i += if bytes[i + 1] == b'|' && i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Pipe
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
            b'&' => {
                let kind = if i + 1 < len && (bytes[i + 1] == b'&' || bytes[i + 1] == b'=') {
                    i += if bytes[i + 1] == b'&' && i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Amp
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
            b'!' => {
                let kind = if i + 1 < len && bytes[i + 1] == b'=' {
                    i += if i + 2 < len && bytes[i + 2] == b'=' {
                        3
                    } else {
                        2
                    };
                    TokKind::OtherOp
                } else {
                    i += 1;
                    TokKind::Bang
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
            b'@' => {
                i += 1;
                out.push(Tok {
                    kind: TokKind::At,
                    start: start as u32,
                    end: i as u32,
                    line,
                    col,
                    end_line: line,
                    end_col: (i - line_start) as u32,
                });
            }
            b'+' | b'-' | b'%' | b'^' | b'~' => {
                i += 1;
                if i < len {
                    let c = bytes[i];
                    if c == b'=' || (b == b'+' && c == b'+') || (b == b'-' && c == b'-') {
                        i += 1;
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
                // Unexpected byte (e.g. stray Unicode punctuation in JSX text):
                // in JSX, skip inert text; otherwise bail out to tree-sitter.
                if !is_jsx {
                    return None;
                }
                i += 1;
                while i < len && (bytes[i] & 0xC0) == 0x80 {
                    i += 1;
                }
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

/// Skip balanced `<...>` generic type parameters/arguments starting at `toks[j] == Lt`.
/// Returns `Some(next_idx_after_gt)` if balanced; `None` if it looks like a
/// comparison expression (`;` or unbalanced) rather than a generic list.
fn skip_angles(toks: &[Tok], close_of: &[u32], mut j: usize) -> Option<usize> {
    let n = toks.len();
    if j >= n || toks[j].kind != TokKind::Lt {
        return None;
    }
    let mut depth = 0usize;
    while j < n {
        match toks[j].kind {
            TokKind::Lt => {
                depth += 1;
                j += 1;
            }
            TokKind::Gt => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                let c = close_of[j] as usize;
                if c == u32::MAX as usize {
                    return None;
                }
                j = c + 1;
            }
            TokKind::Semi | TokKind::RBrace | TokKind::RParen | TokKind::RBracket => {
                return None;
            }
            _ => j += 1,
        }
    }
    None
}

/// Skip an optional `: ReturnType` annotation after `)` of a function/method
/// header, stopping right before the body `{`, `=>`, `;`, `,`, `}`, or ASI newline.
/// Distinguishes object-type return literals (`function f(): { a: number } { ... }`)
/// from the function body `{`.
fn skip_return_type_for_body(toks: &[Tok], close_of: &[u32], mut j: usize) -> usize {
    let n = toks.len();
    if j >= n || toks[j].kind != TokKind::Colon {
        return j;
    }
    j += 1;
    while j < n {
        match toks[j].kind {
            TokKind::LBrace => {
                let c = close_of[j] as usize;
                // If `{ ... }` is followed by `{`, `|`, `&`, `=>`, or same-line `[`,
                // it is an object return type literal, not the function body.
                if c + 1 < n
                    && (matches!(
                        toks[c + 1].kind,
                        TokKind::LBrace | TokKind::Pipe | TokKind::Amp | TokKind::Arrow
                    ) || (toks[c + 1].kind == TokKind::LBracket
                        && toks[c + 1].line == toks[c].end_line))
                {
                    j = c + 1;
                    continue;
                }
                return j;
            }
            TokKind::LParen | TokKind::LBracket => {
                j = close_of[j] as usize + 1;
            }
            TokKind::Lt => {
                if let Some(after) = skip_angles(toks, close_of, j) {
                    j = after;
                } else {
                    j += 1;
                }
            }
            TokKind::Arrow => {
                // `foo(): (x: number) => void { ... }` has `=>` inside a function
                // return type, whereas `const f = (): Ret => ...` stops at `=>`.
                // We only enter this helper for `function`/method bodies, or for
                // arrows where we check `Arrow` explicitly in `match_fn_or_arrow`.
                return j;
            }
            TokKind::Semi | TokKind::Comma | TokKind::RBrace | TokKind::Eof => return j,
            _ => j += 1,
        }
    }
    j
}

/// Skip a `: ReturnType` annotation on a `function` declaration or `method_definition`
/// (which may contain function types like `(): () => void { ... }`), returning the
/// index of the body `{` if one is found before `;` / `}` / `Eof`.
fn find_body_brace_after_params(toks: &[Tok], close_of: &[u32], mut j: usize) -> Option<usize> {
    let n = toks.len();
    if j >= n {
        return None;
    }
    if toks[j].kind == TokKind::LBrace {
        return Some(j);
    }
    if toks[j].kind != TokKind::Colon {
        return None;
    }
    j += 1;
    while j < n {
        match toks[j].kind {
            TokKind::LBrace => {
                let c = close_of[j] as usize;
                if c + 1 < n
                    && (matches!(
                        toks[c + 1].kind,
                        TokKind::LBrace | TokKind::Pipe | TokKind::Amp | TokKind::Arrow
                    ) || (toks[c + 1].kind == TokKind::LBracket
                        && toks[c + 1].line == toks[c].end_line))
                {
                    j = c + 1;
                    continue;
                }
                return Some(j);
            }
            TokKind::LParen | TokKind::LBracket => {
                j = close_of[j] as usize + 1;
            }
            TokKind::Lt => {
                if let Some(after) = skip_angles(toks, close_of, j) {
                    j = after;
                } else {
                    j += 1;
                }
            }
            TokKind::Semi | TokKind::RBrace | TokKind::Eof => return None,
            // ASI: if a new declaration keyword starts on a new line, this was a signature without body.
            TokKind::Kw(
                TsKw::Export
                | TsKw::Import
                | TsKw::Function
                | TsKw::Class
                | TsKw::Interface
                | TsKw::Enum
                | TsKw::Namespace
                | TsKw::Declare
                | TsKw::Const
                | TsKw::Let
                | TsKw::Var
                | TsKw::Public
                | TsKw::Private
                | TsKw::Protected
                | TsKw::Static
                | TsKw::Abstract
                | TsKw::Override,
            ) if j > 0 && toks[j].line > toks[j - 1].end_line => return None,
            _ => j += 1,
        }
    }
    None
}

/// Find the end token index of an arrow function's expression body starting at `start`.
fn find_expr_end(toks: &[Tok], close_of: &[u32], start: usize) -> usize {
    let n = toks.len();
    let mut k = start;
    while k < n {
        match toks[k].kind {
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                k = close_of[k] as usize + 1;
            }
            TokKind::Semi
            | TokKind::Comma
            | TokKind::RParen
            | TokKind::RBracket
            | TokKind::RBrace
            | TokKind::Eof => {
                break;
            }
            _ => {
                k += 1;
            }
        }
    }
    k.saturating_sub(1).max(start.min(n.saturating_sub(1)))
}

/// If `toks[j..]` starts a TS/JS function expression (`[async] function[*][name][<T>](...)[: Ret]{...}`)
/// or arrow function (`[async] [<T>](...)[: Ret] => ...` or `[async] ident => ...`),
/// return `Some(end_tok_idx)` for the declaration's closing span.
fn match_fn_or_arrow(toks: &[Tok], close_of: &[u32], mut j: usize) -> Option<usize> {
    let n = toks.len();
    if j >= n {
        return None;
    }
    if toks[j].kind == TokKind::Kw(TsKw::Async) {
        j += 1;
        if j >= n {
            return None;
        }
    }
    match toks[j].kind {
        TokKind::Kw(TsKw::Function) => {
            j += 1;
            if j < n && toks[j].kind == TokKind::Star {
                j += 1;
            }
            if j < n && is_ident_like(toks[j].kind) {
                j += 1;
            }
            if j < n && toks[j].kind == TokKind::Lt {
                j = skip_angles(toks, close_of, j)?;
            }
            if j < n && toks[j].kind == TokKind::LParen {
                let rp = close_of[j] as usize;
                if let Some(body) = find_body_brace_after_params(toks, close_of, rp + 1) {
                    return Some(close_of[body] as usize);
                }
            }
            None
        }
        TokKind::Lt => {
            // Generic arrow function `<T,>(x: T): R => ...`
            let after_t = skip_angles(toks, close_of, j)?;
            if after_t < n && toks[after_t].kind == TokKind::LParen {
                let rp = close_of[after_t] as usize;
                let after_ret = skip_return_type_for_body(toks, close_of, rp + 1);
                if after_ret < n && toks[after_ret].kind == TokKind::Arrow {
                    let body = after_ret + 1;
                    if body < n && toks[body].kind == TokKind::LBrace {
                        return Some(close_of[body] as usize);
                    }
                    return Some(find_expr_end(toks, close_of, body));
                }
            }
            None
        }
        TokKind::LParen => {
            let rp = close_of[j] as usize;
            let after_ret = skip_return_type_for_body(toks, close_of, rp + 1);
            if after_ret < n && toks[after_ret].kind == TokKind::Arrow {
                let body = after_ret + 1;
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

/// Walk backwards over `export`, `default`, `declare`, `abstract`, `async`, `const`
/// (and leading decorators `@foo` / `@foo(...)`) to find the declaration's span start,
/// matching `scope::declaration_of`.
fn decl_start_back(toks: &[Tok], mut idx: usize) -> usize {
    while idx > 0 {
        match toks[idx - 1].kind {
            TokKind::Kw(
                TsKw::Export
                | TsKw::Default
                | TsKw::Declare
                | TsKw::Abstract
                | TsKw::Async
                | TsKw::Const,
            ) => {
                idx -= 1;
            }
            _ => break,
        }
    }
    idx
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

/// Extract symbols, imports, and (optionally) references from TypeScript/TSX
/// source without invoking tree-sitter. Returns `None` on malformed or
/// unsupported syntax so the caller falls back to `tree-sitter-typescript`.
#[allow(clippy::type_complexity)]
pub(super) fn extract_ts_source(
    source: &str,
    is_jsx: bool,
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
            lex_ts(source, is_jsx, &mut toks, &mut close_of)?;
            demote_keyword_names(&mut toks, &close_of);
            let n = toks.len().saturating_sub(1); // exclude Eof

            let mut symbols: Vec<Symbol> = Vec::new();
            let mut imports: Vec<ImportStatement> = Vec::new();
            let mut refs: Vec<SymbolRef> = Vec::new();

            let mut def_ranges: FxHashSet<(u32, u32)> = FxHashSet::default();
            let mut seen_refs: FxHashMap<(u32, u32), usize> = FxHashMap::default();
            let mut ref_ranges: Vec<(u32, u32)> = Vec::new();
            let mut class_bodies: FxHashSet<usize> = FxHashSet::default();
            let mut interface_bodies: FxHashSet<usize> = FxHashSet::default();
            // `type Name = { .. }`: like an interface, its members are signatures.
            let mut type_literal_bodies: FxHashSet<usize> = FxHashSet::default();
            // `switch (..) { .. }`: a `case (x):` there is a case label, not
            // a method `case` with a return type.
            let switch_bodies: FxHashSet<usize> = (0..n.saturating_sub(1))
                .filter(|&j| {
                    toks[j].kind == TokKind::Kw(TsKw::Switch) && toks[j + 1].kind == TokKind::LParen
                })
                .map(|j| close_of[j + 1] as usize + 1)
                .filter(|&b| b < n && toks[b].kind == TokKind::LBrace)
                .collect();
            // Variable declarators marked as `const`/`let`/`var` name -> decl_start_idx
            // (handled directly at `const`/`let`/`var` so `const x: Type = () => {}` works!).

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

            let mut open_braces: Vec<usize> = Vec::with_capacity(16);
            let mut ternary_depth = 0usize;
            let mut ternary_stack: Vec<usize> = Vec::with_capacity(16);

            let mut i = 0usize;
            'toks: while i < n {
                let tok = toks[i];

                match tok.kind {
                    TokKind::LBrace => {
                        open_braces.push(i);
                        ternary_stack.push(ternary_depth);
                        ternary_depth = 0;
                        i += 1;
                        continue;
                    }
                    TokKind::RBrace => {
                        open_braces.pop();
                        ternary_depth = ternary_stack.pop().unwrap_or(0);
                        i += 1;
                        continue;
                    }
                    TokKind::LBracket => {
                        // Computed property method `[Symbol.iterator]() { ... }` inside a class/interface/object.
                        let rb = close_of[i] as usize;
                        let prev_kind = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let in_class_or_iface = open_braces.last().is_some_and(|b_idx| {
                            class_bodies.contains(b_idx) || interface_bodies.contains(b_idx)
                        });
                        if (in_class_or_iface
                            || matches!(prev_kind, Some(TokKind::LBrace | TokKind::Comma))
                            || prev_kind.is_some_and(is_member_modifier))
                            && rb + 1 < n
                        {
                            let mut after = rb + 1;
                            if after < n && toks[after].kind == TokKind::Question {
                                after += 1;
                            }
                            if after < n && toks[after].kind == TokKind::Lt {
                                if let Some(a) = skip_angles(&toks, &close_of, after) {
                                    after = a;
                                }
                            }
                            if after < n && toks[after].kind == TokKind::LParen {
                                let rp = close_of[after] as usize;
                                let body_brace =
                                    find_body_brace_after_params(&toks, &close_of, rp + 1);
                                let has_ret_colon = rp + 1 < n
                                    && toks[rp + 1].kind == TokKind::Colon
                                    && ternary_depth == 0;
                                if let Some(body) = body_brace {
                                    let mut m_start = i;
                                    while m_start > 0 && is_member_modifier(toks[m_start - 1].kind)
                                    {
                                        m_start -= 1;
                                    }
                                    let end_brace = close_of[body] as usize;
                                    let name_span_tok = Tok {
                                        kind: TokKind::Ident,
                                        start: toks[i].start,
                                        end: toks[rb].end,
                                        line: toks[i].line,
                                        col: toks[i].col,
                                        end_line: toks[rb].end_line,
                                        end_col: toks[rb].end_col,
                                    };
                                    record_def!(
                                        &name_span_tok,
                                        SymbolType::Method,
                                        span_between(&toks[m_start], &toks[end_brace])
                                    );
                                } else if in_class_or_iface || has_ret_colon {
                                    let mut m_start = i;
                                    while m_start > 0 && is_member_modifier(toks[m_start - 1].kind)
                                    {
                                        m_start -= 1;
                                    }
                                    let end_tok =
                                        skip_return_type_for_body(&toks, &close_of, rp + 1)
                                            .saturating_sub(1)
                                            .max(rp);
                                    let name_span_tok = Tok {
                                        kind: TokKind::Ident,
                                        start: toks[i].start,
                                        end: toks[rb].end,
                                        line: toks[i].line,
                                        col: toks[i].col,
                                        end_line: toks[rb].end_line,
                                        end_col: toks[rb].end_col,
                                    };
                                    record_def!(
                                        &name_span_tok,
                                        SymbolType::Method,
                                        span_between(&toks[m_start], &toks[end_tok])
                                    );
                                }
                            }
                        }
                        ternary_stack.push(ternary_depth);
                        ternary_depth = 0;
                        i += 1;
                        continue;
                    }
                    TokKind::LParen => {
                        ternary_stack.push(ternary_depth);
                        ternary_depth = 0;
                        i += 1;
                        continue;
                    }
                    TokKind::RParen | TokKind::RBracket => {
                        ternary_depth = ternary_stack.pop().unwrap_or(0);
                        i += 1;
                        continue;
                    }
                    TokKind::Question => {
                        // In TS, `?` after an identifier/RParen/RBracket can be an optional
                        // property/param (`x?: T`) rather than a ternary operator.
                        let is_optional = i + 1 < n
                            && matches!(
                                toks[i + 1].kind,
                                TokKind::Colon
                                    | TokKind::Comma
                                    | TokKind::RParen
                                    | TokKind::Semi
                                    | TokKind::Eq
                                    | TokKind::Lt
                                    | TokKind::LParen
                            );
                        if !is_optional {
                            ternary_depth += 1;
                        }
                        i += 1;
                        continue;
                    }
                    TokKind::Semi => {
                        ternary_depth = 0;
                        i += 1;
                        continue;
                    }
                    // 1. `[export] [declare] [abstract] class Name[<T>] [extends ...] [implements ...] { ... }`
                    TokKind::Kw(TsKw::Class) => {
                        let class_start = decl_start_back(&toks, i);
                        let mut j = i + 1;
                        // `class implements X { .. }` is an anonymous class
                        // expression, not a class named `implements`.
                        let name_tok = if j < n
                            && is_ident_like(toks[j].kind)
                            && toks[j].kind != TokKind::Kw(TsKw::Implements)
                        {
                            let t = j;
                            j += 1;
                            Some(t)
                        } else {
                            None
                        };
                        while j < n && toks[j].kind != TokKind::LBrace {
                            match toks[j].kind {
                                TokKind::LParen | TokKind::LBracket => {
                                    j = close_of[j] as usize + 1;
                                }
                                TokKind::Lt => {
                                    if let Some(after) = skip_angles(&toks, &close_of, j) {
                                        j = after;
                                    } else {
                                        j += 1;
                                    }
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
                    // 2. `[export] [declare] interface Name[<T>] [extends ...] { ... }`
                    TokKind::Kw(TsKw::Interface) => {
                        let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let not_member = !matches!(prev, Some(TokKind::Dot | TokKind::QDot));
                        if not_member && i + 1 < n && is_ident_like(toks[i + 1].kind) {
                            let iface_start = decl_start_back(&toks, i);
                            let nt = i + 1;
                            let mut j = nt + 1;
                            while j < n && toks[j].kind != TokKind::LBrace {
                                match toks[j].kind {
                                    TokKind::LParen | TokKind::LBracket => {
                                        j = close_of[j] as usize + 1;
                                    }
                                    TokKind::Lt => {
                                        if let Some(after) = skip_angles(&toks, &close_of, j) {
                                            j = after;
                                        } else {
                                            j += 1;
                                        }
                                    }
                                    TokKind::Semi | TokKind::RBrace => break,
                                    _ => j += 1,
                                }
                            }
                            if j < n && toks[j].kind == TokKind::LBrace {
                                let end_brace = close_of[j] as usize;
                                interface_bodies.insert(j);
                                record_def!(
                                    &toks[nt],
                                    SymbolType::Interface,
                                    span_between(&toks[iface_start], &toks[end_brace])
                                );
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 3. `[export] [declare] type Name[<T>] = ...`
                    TokKind::Kw(TsKw::Type) => {
                        let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let valid_pos = matches!(
                            prev,
                            None | Some(
                                TokKind::Semi
                                    | TokKind::LBrace
                                    | TokKind::RBrace
                                    | TokKind::Kw(TsKw::Export | TsKw::Declare)
                            )
                        ) || (i > 0
                            && toks[i].line > toks[i - 1].end_line
                            && !matches!(
                                prev,
                                Some(
                                    TokKind::Dot
                                        | TokKind::QDot
                                        | TokKind::Colon
                                        | TokKind::Comma
                                        | TokKind::Kw(TsKw::Import)
                                )
                            ));
                        if valid_pos && i + 1 < n && is_ident_like(toks[i + 1].kind) {
                            let nt = i + 1;
                            let mut j = nt + 1;
                            if j < n && toks[j].kind == TokKind::Lt {
                                if let Some(after) = skip_angles(&toks, &close_of, j) {
                                    j = after;
                                }
                            }
                            if j < n && toks[j].kind == TokKind::Eq {
                                if j + 1 < n && toks[j + 1].kind == TokKind::LBrace {
                                    type_literal_bodies.insert(j + 1);
                                }
                                let type_start = decl_start_back(&toks, i);
                                record_def!(
                                    &toks[nt],
                                    SymbolType::Type,
                                    span_between(&toks[type_start], &toks[nt])
                                );
                                i += 1;
                                continue;
                            }
                        }
                        // Fall through so `get type() {}` / `type()` are handled in step 12.
                    }
                    // 4. `[export] [declare] [const] enum Name { ... }`
                    TokKind::Kw(TsKw::Enum) => {
                        let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        if !matches!(prev, Some(TokKind::Dot | TokKind::QDot))
                            && i + 1 < n
                            && is_ident_like(toks[i + 1].kind)
                            && i + 2 < n
                            && toks[i + 2].kind == TokKind::LBrace
                        {
                            let enum_start = decl_start_back(&toks, i);
                            let end_brace = close_of[i + 2] as usize;
                            record_def!(
                                &toks[i + 1],
                                SymbolType::Enum,
                                span_between(&toks[enum_start], &toks[end_brace])
                            );
                        }
                        i += 1;
                        continue;
                    }
                    // 5. `[export] [declare] namespace Name { ... }` / `module Name|'str' { ... }`
                    TokKind::Kw(TsKw::Namespace | TsKw::Module) => {
                        let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        if !matches!(prev, Some(TokKind::Dot | TokKind::QDot))
                            && i + 1 < n
                            && (is_ident_like(toks[i + 1].kind) || toks[i + 1].kind == TokKind::Str)
                        {
                            let ns_start = decl_start_back(&toks, i);
                            let nt = i + 1;
                            let mut j = nt + 1;
                            if toks[nt].kind != TokKind::Str {
                                while j + 1 < n
                                    && toks[j].kind == TokKind::Dot
                                    && is_ident_like(toks[j + 1].kind)
                                {
                                    j += 2;
                                }
                            }
                            if j < n && toks[j].kind == TokKind::LBrace {
                                let end_brace = close_of[j] as usize;
                                // `namespace monaco.editor { .. }` is one
                                // namespace named `monaco.editor`, as
                                // tree-sitter has it.
                                let mut name_tok = toks[nt];
                                name_tok.end = toks[j - 1].end;
                                name_tok.end_line = toks[j - 1].end_line;
                                name_tok.end_col = toks[j - 1].end_col;
                                record_def!(
                                    &name_tok,
                                    SymbolType::Module,
                                    span_between(&toks[ns_start], &toks[end_brace])
                                );
                                i += 1;
                                continue;
                            }
                        }
                        // Fall through so `get module() {}` / `module()` are handled in step 12.
                    }
                    // 6. `[export] [default] [declare] [async] function [*] Name[<T>](...)[: Ret] { ... } | ;`
                    TokKind::Kw(TsKw::Function) => {
                        let fn_start = decl_start_back(&toks, i);
                        let mut j = i + 1;
                        if j < n && toks[j].kind == TokKind::Star {
                            j += 1;
                        }
                        if j < n && is_ident_like(toks[j].kind) {
                            let nt = j;
                            j += 1;
                            if j < n && toks[j].kind == TokKind::Lt {
                                if let Some(after) = skip_angles(&toks, &close_of, j) {
                                    j = after;
                                }
                            }
                            if j < n && toks[j].kind == TokKind::LParen {
                                let rp = close_of[j] as usize;
                                // `const x: T = function x() {}` is one
                                // definition, already recorded at `x`.
                                let same_named = i > 0
                                    && toks[i - 1].kind == TokKind::Eq
                                    && symbols
                                        .last()
                                        .is_some_and(|s| s.name == toks[nt].text(source));
                                if let Some(body) =
                                    find_body_brace_after_params(&toks, &close_of, rp + 1)
                                        .filter(|_| !same_named)
                                {
                                    let end_brace = close_of[body] as usize;
                                    record_def!(
                                        &toks[nt],
                                        SymbolType::Function,
                                        span_between(&toks[fn_start], &toks[end_brace])
                                    );
                                } else {
                                    // Overload or ambient `function_signature` (no `{}` body).
                                    // Must be a statement, not a function expression missing a body.
                                    let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                                    if !matches!(
                                        prev,
                                        Some(
                                            TokKind::Eq
                                                | TokKind::Colon
                                                | TokKind::Comma
                                                | TokKind::LParen
                                                | TokKind::LBracket
                                                | TokKind::Kw(TsKw::Return)
                                        )
                                    ) {
                                        let end_tok =
                                            skip_return_type_for_body(&toks, &close_of, rp + 1)
                                                .saturating_sub(1)
                                                .max(rp);
                                        record_def!(
                                            &toks[nt],
                                            SymbolType::Function,
                                            span_between(&toks[fn_start], &toks[end_tok])
                                        );
                                    }
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 7. `const | let | var name[: Type] = <fn_or_arrow>` (handles comma lists!)
                    TokKind::Kw(TsKw::Const | TsKw::Let | TsKw::Var) => {
                        // Skip `const enum` (handled by `Enum`) and `as const`.
                        if (i + 1 < n && toks[i + 1].kind == TokKind::Kw(TsKw::Enum))
                            || (i > 0 && toks[i - 1].kind == TokKind::Kw(TsKw::As))
                        {
                            i += 1;
                            continue;
                        }
                        let stmt_start = decl_start_back(&toks, i);
                        let mut j = i + 1;
                        while j < n {
                            if is_ident_like(toks[j].kind) {
                                let name_idx = j;
                                let mut k = j + 1;
                                // Optional `!` definite assignment assertion
                                if k < n && toks[k].kind == TokKind::Bang {
                                    k += 1;
                                }
                                // Optional `: Type` annotation
                                if k < n && toks[k].kind == TokKind::Colon {
                                    k += 1;
                                    while k < n {
                                        match toks[k].kind {
                                            TokKind::Eq
                                            | TokKind::Semi
                                            | TokKind::Comma
                                            | TokKind::RBrace
                                            | TokKind::Eof => break,
                                            TokKind::LParen
                                            | TokKind::LBracket
                                            | TokKind::LBrace => {
                                                k = close_of[k] as usize + 1;
                                            }
                                            TokKind::Lt => {
                                                if let Some(after) =
                                                    skip_angles(&toks, &close_of, k)
                                                {
                                                    k = after;
                                                } else {
                                                    k += 1;
                                                }
                                            }
                                            _ => k += 1,
                                        }
                                    }
                                }
                                if k < n && toks[k].kind == TokKind::Eq {
                                    if let Some(end_idx) =
                                        match_fn_or_arrow(&toks, &close_of, k + 1)
                                    {
                                        // Include trailing `;` if present for span parity.
                                        let span_end = if end_idx + 1 < n
                                            && toks[end_idx + 1].kind == TokKind::Semi
                                        {
                                            end_idx + 1
                                        } else {
                                            end_idx
                                        };
                                        record_def!(
                                            &toks[name_idx],
                                            SymbolType::Function,
                                            span_between(&toks[stmt_start], &toks[span_end])
                                        );
                                    }
                                }
                            }
                            // Advance to next comma-separated declarator or end of statement.
                            let mut next_decl = None;
                            while j < n {
                                match toks[j].kind {
                                    TokKind::LParen | TokKind::LBracket | TokKind::LBrace => {
                                        j = close_of[j] as usize + 1;
                                    }
                                    TokKind::Comma => {
                                        next_decl = Some(j + 1);
                                        break;
                                    }
                                    TokKind::Semi | TokKind::RBrace | TokKind::Eof => break,
                                    TokKind::Kw(
                                        TsKw::Export
                                        | TsKw::Import
                                        | TsKw::Function
                                        | TsKw::Class
                                        | TsKw::Interface
                                        | TsKw::Enum
                                        | TsKw::Namespace
                                        | TsKw::Declare
                                        | TsKw::Const
                                        | TsKw::Let
                                        | TsKw::Var
                                        | TsKw::Return
                                        | TsKw::If
                                        | TsKw::For
                                        | TsKw::While
                                        | TsKw::Switch
                                        | TsKw::Try
                                        | TsKw::Throw,
                                    ) if j > i + 1 && toks[j].line > toks[j - 1].end_line => {
                                        break;
                                    }
                                    _ => j += 1,
                                }
                            }
                            if let Some(nd) = next_decl {
                                j = nd;
                            } else {
                                break;
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 8. `import ... from '...'` / `import '...'` / `import('...')` / `import x = require('...')`
                    TokKind::Kw(TsKw::Import) => {
                        let prev_kind = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let is_member_access =
                            matches!(prev_kind, Some(TokKind::Dot | TokKind::QDot));
                        let at_member_start = matches!(
                            prev_kind,
                            Some(
                                TokKind::LBrace | TokKind::Semi | TokKind::Comma | TokKind::RBrace
                            )
                        ) || prev_kind.is_some_and(is_member_modifier)
                            || (i > 0
                                && toks[i].line > toks[i - 1].end_line
                                && !matches!(
                                    prev_kind,
                                    Some(
                                        TokKind::Colon
                                            | TokKind::Eq
                                            | TokKind::Pipe
                                            | TokKind::Amp
                                            | TokKind::Lt
                                            | TokKind::LParen
                                            | TokKind::LBracket
                                            | TokKind::Question
                                            | TokKind::Arrow
                                            | TokKind::OtherOp
                                    )
                                ));
                        let is_inline_obj_method =
                            !open_braces.is_empty() && ternary_depth == 0 && {
                                let mut k = i + 1;
                                if k < n && toks[k].kind == TokKind::Question {
                                    k += 1;
                                }
                                if k < n && toks[k].kind == TokKind::Lt {
                                    if let Some(after) = skip_angles(&toks, &close_of, k) {
                                        k = after;
                                    }
                                }
                                k < n && toks[k].kind == TokKind::LParen && {
                                    let rp = close_of[k] as usize;
                                    rp + 1 < n
                                        && matches!(
                                            toks[rp + 1].kind,
                                            TokKind::Colon | TokKind::LBrace
                                        )
                                }
                            };
                        let is_method_pos = !is_member_access
                            && at_member_start
                            && (open_braces.last().is_some_and(|b| {
                                class_bodies.contains(b) || interface_bodies.contains(b)
                            }) || prev_kind.is_some_and(is_member_modifier)
                                || is_inline_obj_method)
                            && i + 1 < n
                            && matches!(
                                toks[i + 1].kind,
                                TokKind::LParen | TokKind::Lt | TokKind::Question
                            );
                        if !is_method_pos && !is_member_access {
                            if i + 1 < n && toks[i + 1].kind == TokKind::LParen {
                                // Dynamic `import('...')` / `import(\`...\`)` / `import('...').Type`
                                if i + 3 < n
                                    && matches!(toks[i + 2].kind, TokKind::Str | TokKind::TplPlain)
                                    && matches!(toks[i + 3].kind, TokKind::RParen | TokKind::Comma)
                                {
                                    let p = unquote_str(toks[i + 2].text(source));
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
                                let p = unquote_str(toks[i + 1].text(source));
                                if !p.is_empty() {
                                    imports.push(ImportStatement {
                                        path: p.to_string(),
                                        line: tok.line as usize,
                                        import_type: ImportType::JavaScript,
                                    });
                                }
                            } else if i + 1 < n && toks[i + 1].kind != TokKind::Dot {
                                // `import [type] ... from '...'` OR `import x = require('...')`
                                let mut j = i + 1;
                                while j < n {
                                    match toks[j].kind {
                                        TokKind::LBrace => {
                                            j = close_of[j] as usize + 1;
                                        }
                                        TokKind::Kw(TsKw::From) => {
                                            if j + 1 < n && toks[j + 1].kind == TokKind::Str {
                                                let p = unquote_str(toks[j + 1].text(source));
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
                                        TokKind::Eq => {
                                            // `import fs = require('./fs-shim')`
                                            if j + 4 < n
                                                && toks[j + 1].kind == TokKind::Ident
                                                && toks[j + 1].text(source) == "require"
                                                && toks[j + 2].kind == TokKind::LParen
                                                && matches!(
                                                    toks[j + 3].kind,
                                                    TokKind::Str | TokKind::TplPlain
                                                )
                                            {
                                                let p = unquote_str(toks[j + 3].text(source));
                                                if !p.is_empty() {
                                                    imports.push(ImportStatement {
                                                        path: p.to_string(),
                                                        line: tok.line as usize,
                                                        import_type: ImportType::JavaScript,
                                                    });
                                                }
                                                // Advance past `require(...)` so the call handler
                                                // doesn't emit a duplicate import for it.
                                                i = close_of[j + 2] as usize + 1;
                                                continue 'toks;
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
                    // 9. `export [type] { ... } from '...'` / `export [type] * [as ns] from '...'`
                    TokKind::Kw(TsKw::Export) => {
                        let mut j = i + 1;
                        if j < n && toks[j].kind == TokKind::Kw(TsKw::Type) {
                            j += 1;
                        }
                        if j < n && matches!(toks[j].kind, TokKind::LBrace | TokKind::Star) {
                            while j < n {
                                match toks[j].kind {
                                    TokKind::LBrace => {
                                        j = close_of[j] as usize + 1;
                                    }
                                    TokKind::Kw(TsKw::From) => {
                                        if j + 1 < n && toks[j + 1].kind == TokKind::Str {
                                            let p = unquote_str(toks[j + 1].text(source));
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
                    // 10. `new Ctor(...)` -> `@reference.class` (`RefKind::Type`)
                    TokKind::Kw(TsKw::New) => {
                        if extract_refs && i + 1 < n && is_ident_like(toks[i + 1].kind) {
                            // `tree-sitter-typescript` tags.scm matches bare identifier
                            // constructors only: `(new_expression constructor: (identifier) @name)`.
                            let next2 = if i + 2 < n {
                                Some(toks[i + 2].kind)
                            } else {
                                None
                            };
                            if !matches!(next2, Some(TokKind::Dot | TokKind::QDot)) {
                                let nt = toks[i + 1];
                                record_ref!(
                                    nt.start,
                                    nt.end,
                                    nt.line,
                                    nt.col,
                                    nt.text(source),
                                    RefKind::Type
                                );
                            }
                        }
                        i += 1;
                        continue;
                    }
                    // 11. `: TypeIdent` -> `(type_annotation (type_identifier) @name) @reference.type`
                    TokKind::Colon => {
                        if ternary_depth > 0 {
                            ternary_depth -= 1;
                        } else if extract_refs && i + 1 < n && toks[i + 1].kind == TokKind::Ident {
                            let prev = if i > 0 { Some(toks[i - 1].kind) } else { None };
                            let valid_lhs =
                                matches!(
                                    prev,
                                    Some(
                                        TokKind::Ident
                                            | TokKind::RParen
                                            | TokKind::RBracket
                                            | TokKind::RBrace
                                            | TokKind::Question
                                            | TokKind::Kw(_)
                                    )
                                ) && !matches!(prev, Some(TokKind::Kw(TsKw::Case | TsKw::Default)));
                            let next2 = if i + 2 < n {
                                Some(toks[i + 2].kind)
                            } else {
                                None
                            };
                            // Direct `(type_annotation (type_identifier))` is NOT followed
                            // by `.`, `<`, `[`, `|`, `&`, `=>`, `(`, `?`, or binary ops
                            // (which wrap the identifier in `nested_type_identifier`,
                            // `generic_type`, `array_type`, `union_type`, etc.).
                            let is_bare_type_end = matches!(
                                next2,
                                None | Some(
                                    TokKind::Comma
                                        | TokKind::RParen
                                        | TokKind::Semi
                                        | TokKind::Eq
                                        | TokKind::LBrace
                                        | TokKind::RBrace
                                        | TokKind::Arrow
                                )
                            ) || (i + 2 < n
                                && toks[i + 2].line > toks[i + 1].end_line
                                && !matches!(
                                    next2,
                                    Some(
                                        TokKind::Pipe
                                            | TokKind::Amp
                                            | TokKind::Dot
                                            | TokKind::Lt
                                            | TokKind::LBracket
                                            | TokKind::Question
                                            | TokKind::OtherOp
                                    )
                                ));
                            if valid_lhs && is_bare_type_end {
                                // Exclude object literal `{ key: value }` where `key` is
                                // immediately preceded by `{` or `,` NOT in a class/interface
                                // body and NOT inside `(...)` parameters.
                                let in_type_container = open_braces.last().is_some_and(|b| {
                                    class_bodies.contains(b) || interface_bodies.contains(b)
                                });
                                let in_parens = ternary_stack.len() > open_braces.len();
                                let after_rparen = prev == Some(TokKind::RParen);
                                let is_var_or_param = (i >= 2
                                    && matches!(
                                        toks[i - 2].kind,
                                        TokKind::Kw(TsKw::Const | TsKw::Let | TsKw::Var)
                                            | TokKind::Spread
                                    ))
                                    || (i >= 3
                                        && prev == Some(TokKind::Question)
                                        && (in_type_container || in_parens));
                                if in_type_container || in_parens || after_rparen || is_var_or_param
                                {
                                    let t = toks[i + 1];
                                    let name = t.text(source);
                                    if !is_ts_predefined_type(name) {
                                        record_ref!(
                                            t.start,
                                            t.end,
                                            t.line,
                                            t.col,
                                            name,
                                            RefKind::Type
                                        );
                                    }
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    _ => {}
                }

                // 12. Method definitions, method signatures (`m[?][<T>](...)[: Ret] { ... } | ;`),
                //     and call references (`foo[<T>](...)`, `obj.method[<T>](...)`).
                if is_prop_name(tok.kind) || tok.kind == TokKind::Str {
                    let mut after_name = i + 1;
                    let has_optional = after_name < n && toks[after_name].kind == TokKind::Question;
                    if has_optional {
                        after_name += 1;
                    }
                    // Optional call `f?.()` / `obj.m?.()`: a call, never a definition.
                    let optional_call = !has_optional
                        && after_name + 1 < n
                        && toks[after_name].kind == TokKind::QDot
                        && toks[after_name + 1].kind == TokKind::LParen;
                    if optional_call {
                        after_name += 1;
                    }
                    let mut after_generics = after_name;
                    let mut had_generics = false;
                    if after_generics < n && toks[after_generics].kind == TokKind::Lt {
                        if let Some(after) = skip_angles(&toks, &close_of, after_generics) {
                            after_generics = after;
                            had_generics = true;
                        }
                    }
                    if after_generics < n && toks[after_generics].kind == TokKind::LParen {
                        let rp = close_of[after_generics] as usize;
                        let prev_kind = if i > 0 { Some(toks[i - 1].kind) } else { None };
                        let is_member_access =
                            matches!(prev_kind, Some(TokKind::Dot | TokKind::QDot));
                        let in_class_body = open_braces
                            .last()
                            .is_some_and(|b_idx| class_bodies.contains(b_idx));
                        let in_interface_body = open_braces
                            .last()
                            .is_some_and(|b_idx| interface_bodies.contains(b_idx));
                        let has_modifier = prev_kind.is_some_and(is_member_modifier);
                        // `method_signature` / `abstract_method_signature`:
                        // inside an interface body, class body, or object type literal
                        // (`{ close(): Promise<void> }`, where `:` directly follows `)`).
                        let has_return_colon = rp + 1 < n
                            && toks[rp + 1].kind == TokKind::Colon
                            && ternary_depth == 0
                            && !open_braces.is_empty();
                        // `x(args): T => { .. }` (as in `return (b: T): R => ..`)
                        // is an arrow function's return type, never a method.
                        let arrow_after_type =
                            has_return_colon && arrow_follows_type(&toks, &close_of, rp + 2);
                        let has_return_colon = has_return_colon && !arrow_after_type;
                        // Inside a class/interface body, object type literal (`m(): T`),
                        // or after a member modifier, even keywords like `import`/`delete`/`default`
                        // are valid method names.
                        let in_switch_body = open_braces
                            .last()
                            .is_some_and(|b_idx| switch_bodies.contains(b_idx));
                        let disallowed_kw = is_control_kw(tok.kind)
                            && (in_switch_body
                                || !(in_class_body
                                    || in_interface_body
                                    || has_modifier
                                    || has_return_colon));

                        let body_brace = find_body_brace_after_params(&toks, &close_of, rp + 1);
                        // In an interface every member is a signature: `{ .. }` after
                        // `:` is an object return type (`sizes(): { a: number };`).
                        let in_type_literal = open_braces
                            .last()
                            .is_some_and(|b_idx| type_literal_bodies.contains(b_idx));
                        let body_brace =
                            body_brace.filter(|_| !in_interface_body && !in_type_literal);
                        let is_method_def = body_brace.is_some()
                            && !arrow_after_type
                            && !optional_call
                            && !is_member_access
                            && !disallowed_kw
                            && (in_class_body
                                || has_modifier
                                || matches!(prev_kind, Some(TokKind::LBrace | TokKind::Comma))
                                || (tok.kind == TokKind::Str
                                    && i > 0
                                    && toks[i].line > toks[i - 1].end_line));

                        let is_method_sig = body_brace.is_none()
                            && !optional_call
                            && !is_member_access
                            && !disallowed_kw
                            && (in_interface_body || in_class_body || has_return_colon)
                            && (matches!(
                                prev_kind,
                                Some(TokKind::LBrace | TokKind::Semi | TokKind::Comma)
                            ) || has_modifier
                                || (i > 0 && toks[i].line > toks[i - 1].end_line));

                        if let Some(body) = body_brace.filter(|_| is_method_def) {
                            let mut m_start = i;
                            while m_start > 0 && is_member_modifier(toks[m_start - 1].kind) {
                                m_start -= 1;
                            }
                            let end_brace = close_of[body] as usize;
                            record_def!(
                                &tok,
                                SymbolType::Method,
                                span_between(&toks[m_start], &toks[end_brace])
                            );
                        } else if is_method_sig {
                            let mut m_start = i;
                            while m_start > 0 && is_member_modifier(toks[m_start - 1].kind) {
                                m_start -= 1;
                            }
                            let end_tok = skip_return_type_for_body(&toks, &close_of, rp + 1)
                                .saturating_sub(1)
                                .max(rp);
                            record_def!(
                                &tok,
                                SymbolType::Method,
                                span_between(&toks[m_start], &toks[end_tok])
                            );
                        } else if tok.kind != TokKind::Str
                            && !has_optional
                            && !is_control_kw(tok.kind)
                        {
                            // Call expression (`foo(...)` / `foo<T>(...)` / `obj.m(...)` / `obj.m<T>(...)`).
                            if is_member_access {
                                // Skip if preceded by `new` (`new a.b()`).
                                let mut k = i;
                                let mut after_new = false;
                                while k >= 2
                                    && matches!(toks[k - 1].kind, TokKind::Dot | TokKind::QDot)
                                {
                                    k -= 2;
                                }
                                if k > 0 && toks[k - 1].kind == TokKind::Kw(TsKw::New) {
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
                                if name == "require" && !had_generics {
                                    if after_generics + 2 < n
                                        && matches!(
                                            toks[after_generics + 1].kind,
                                            TokKind::Str | TokKind::TplPlain
                                        )
                                        && matches!(
                                            toks[after_generics + 2].kind,
                                            TokKind::RParen | TokKind::Comma
                                        )
                                    {
                                        let p = unquote_str(toks[after_generics + 1].text(source));
                                        if !p.is_empty() {
                                            imports.push(ImportStatement {
                                                path: p.to_string(),
                                                line: tok.line as usize,
                                                import_type: ImportType::JavaScript,
                                            });
                                        }
                                    }
                                    // `typescript_tags_source` does not exclude `require` from call refs.
                                    record_ref!(
                                        tok.start,
                                        tok.end,
                                        tok.line,
                                        tok.col,
                                        name,
                                        RefKind::Call
                                    );
                                } else if !matches!(
                                    prev_kind,
                                    Some(
                                        TokKind::Kw(
                                            TsKw::Function
                                                | TsKw::New
                                                | TsKw::Class
                                                | TsKw::Interface
                                                | TsKw::Type
                                                | TsKw::Enum
                                        ) | TokKind::Star
                                    )
                                ) {
                                    record_ref!(
                                        tok.start,
                                        tok.end,
                                        tok.line,
                                        tok.col,
                                        name,
                                        RefKind::Call
                                    );
                                }
                            }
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
    use crate::symbols::SymbolExtractor;
    use std::path::Path;

    #[test]
    fn test_ts_fast_parity_with_tree_sitter() {
        let source = r#"
import foo from './foo';
import type { Bar } from './bar';
import fs = require('./fs-shim');
export { baz } from './baz';
export type * as ns from './ns';
const dyn = await import('./dyn');

export interface Service<T> {
    run(item: T): Promise<void>;
    stop?(): void;
}

export type UserId = string | number;

export const enum Status {
    Active,
    Inactive,
}

export abstract class BaseService<T> implements Service<T> {
    private count = 0;
    abstract run(item: T): Promise<void>;
    public async fetchAll(user: User): Promise<Result> {
        const res = await helper(user);
        return new Result(res.value());
    }
    get size(): number { return this.count; }
    get type(): string { return 'svc'; }
    async import(id: string): Promise<void> {}
    [Symbol.iterator]() { return []; }
}

namespace Util {
    export function greet(name: string): string {
        return formatName(name);
    }
    export const handler: (e: Event) => void = (e) => {
        function inner() { return 1; }
        e.preventDefault();
        inner();
    };
}

declare module '*.css' {
    const classes: { readonly [key: string]: string };
    export default classes;
}

export async function serve(): Promise<{ close(): Promise<void> }> {
    return { close: () => Promise.resolve() };
}

export function overload(x: string): string;
export function overload(x: number): number;
export function overload(x: string | number): string | number {
    return x;
}
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_ts_source(source, false, true).expect("ts_fast should succeed");
        let ext = SymbolExtractor::new(Path::new("test.ts"));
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
    fn test_ts_fast_tsx_parity() {
        let source = r#"
import React from "react";

export const Button = ({ label }: { label: string }) => {
    return <button className="btn">{label}</button>;
};

export function Card(props: { title: string }) {
    return <div><h1>{props.title}</h1></div>;
}

class Widget extends React.Component {
    render() {
        return <span />;
    }
}
"#;
        let (fast_syms, fast_imps, fast_refs) =
            extract_ts_source(source, true, true).expect("tsx should succeed");
        let ext = SymbolExtractor::new(Path::new("App.tsx"));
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
        assert_eq!(
            fast_imps.iter().map(|i| &i.path).collect::<Vec<_>>(),
            ts_imps.iter().map(|i| &i.path).collect::<Vec<_>>()
        );
        assert_eq!(fast_refs.len(), ts_refs.len());
    }

    #[test]
    fn test_ts_fast_import_edge_cases() {
        // UTF-8 BOM, member-access `runner.import(...)`, and TS `import('...').Type`
        // inside an interface body must match tree-sitter exactly.
        let source = "\u{feff}import { a } from './a';\n\
interface ImportMeta {\n\
  readonly hot?: import('./hot').ViteHotContext;\n\
  glob: import('./importGlob').ImportGlobFunction;\n\
}\n\
export async function run(runner: { import(id: string): Promise<void> }) {\n\
  await runner.import('/fixtures/not-a-module.ts');\n\
  await import('./real-dynamic');\n\
}\n";
        let (fast_syms, fast_imps, _) =
            extract_ts_source(source, false, true).expect("ts_fast should succeed");
        let ext = SymbolExtractor::new(Path::new("edge.ts"));
        let (ts_syms, ts_imps, _) = ext
            .extract_all_with_refs_tree_sitter(source)
            .expect("tree-sitter should succeed");

        let norm_syms = |v: &[Symbol]| -> Vec<(String, SymbolType, usize)> {
            let mut out: Vec<_> = v
                .iter()
                .map(|s| (s.name.clone(), s.symbol_type, s.line))
                .collect();
            out.sort_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)));
            out
        };
        assert_eq!(norm_syms(&fast_syms), norm_syms(&ts_syms));

        let mut fast_paths: Vec<&str> = fast_imps.iter().map(|i| i.path.as_str()).collect();
        let mut ts_paths: Vec<&str> = ts_imps.iter().map(|i| i.path.as_str()).collect();
        fast_paths.sort();
        ts_paths.sort();
        assert_eq!(fast_paths, ts_paths);
        assert_eq!(
            fast_paths,
            vec!["./a", "./hot", "./importGlob", "./real-dynamic"]
        );
    }

    #[test]
    fn test_ts_fast_malformed_falls_back_cleanly() {
        assert!(extract_ts_source("function broken( { return 1;", false, true).is_none());
        assert!(extract_ts_source("const s = 'unterminated\n", false, true).is_none());
        assert!(extract_ts_source("/* unclosed comment", false, true).is_none());
        assert!(extract_ts_source("const t = `unclosed ${x}", false, true).is_none());
    }

    fn has_def(v: &[Symbol], name: &str, line: usize) -> bool {
        v.iter().any(|s| s.name == name && s.line == line)
    }

    fn has_call(v: &[SymbolRef], name: &str, line: u32) -> bool {
        v.iter()
            .any(|r| r.name == name && r.line == line && r.kind == RefKind::Call)
    }

    /// `namespace a.b { }` is one namespace named `a.b`, its members inside
    /// it (tree-sitter's reading; found by the wide-corpus parity check).
    #[test]
    fn test_ts_fast_dotted_namespace() {
        let src = "declare namespace monaco.editor {\n\
                   \texport function create(): void;\n\
                   }\n";
        let (syms, _, _) = extract_ts_source(src, false, true).expect("fast path");
        let got: Vec<(&str, Option<&str>)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.container.as_deref()))
            .collect();
        assert_eq!(
            got,
            [("monaco.editor", None), ("create", Some("monaco.editor"))],
            "{syms:?}"
        );
    }

    /// Keyword-named members and case labels (found by the wide-corpus
    /// parity check on VS Code).
    #[test]
    fn test_ts_fast_keyword_members_and_case_labels() {
        let src = "export class V<T> {\n\
                   \tpublic static const<T>(value: T): V<T> { return new V(); }\n\
                   \tmode(x: string) {\n\
                   \t\tswitch (x) {\n\
                   \t\t\tcase ('classic'):\n\
                   \t\t\t\tbreak;\n\
                   \t\t}\n\
                   \t}\n\
                   }\n\
                   const u = { query: '', with() { return this; } };\n\
                   export const add: Sig = function add(a: number): number { return a; };\n";
        let (syms, _, _) = extract_ts_source(src, false, true).expect("fast path");
        let got: Vec<(&str, usize)> = syms.iter().map(|s| (s.name.as_str(), s.line)).collect();
        assert_eq!(
            got,
            [
                ("V", 0),
                ("const", 1),
                ("mode", 2),
                ("with", 9),
                ("add", 10)
            ],
            "{syms:?}"
        );
    }

    /// Anonymous class expressions and returned arrow functions with a
    /// return type define nothing extra (found on Nest by the two-way
    /// parity check: phantom `implements` and `return` definitions).
    #[test]
    fn test_ts_fast_anonymous_classes_and_returned_arrows() {
        let src = "export class Builder {\n\
  private static readonly Proxy = class implements Config {\n\
    run(): void {}\n\
  };\n\
}\n\
export const Mixin = <T>(data: { [k: string]: any }) => {\n\
  return (Base: T): any => {\n\
    const Type = class extends Base {};\n\
    return Type;\n\
  };\n\
};\n\
class Store {\n\
  delete(key: string): boolean { return true; }\n\
  publish(packet: string): () => void { return () => {}; }\n\
}\n";
        let (syms, _, _) = extract_ts_source(src, false, true).expect("fast path");
        let names: Vec<(&str, Option<&str>)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.container.as_deref()))
            .collect();
        assert!(
            !names
                .iter()
                .any(|(n, _)| *n == "implements" || *n == "return"),
            "{names:?}"
        );
        assert!(names.contains(&("delete", Some("Store"))), "{names:?}");
        assert!(names.contains(&("publish", Some("Store"))), "{names:?}");
        assert!(names.contains(&("run", Some("Builder"))), "{names:?}");
    }

    /// Reserved-word method names and member calls, optional calls, tagged
    /// templates, and signatures returning an object type, all of which the
    /// first version of this parser lost.
    #[test]
    fn test_ts_fast_reserved_words_optional_calls_and_object_returns() {
        let src = r#"interface Cache {
  delete(key: string): boolean;
  sizes(): { hits: number; misses: number };
  get(key: string): string;
}
type Cluster = {
  leaders(topic: string): { [leader: string]: number[] };
};
class Store implements Cache {
  delete(key: string): boolean { return this.map.delete(key); }
  sizes(): { hits: number; misses: number } { return { hits: 0, misses: 0 }; }
  get(key: string): string { return key; }
  get class(): string { return ''; }
}
host.getCurrentDirectory?.();
p.catch(onError);
const t = dedent`x`;
const v = cond ? delete obj.k : 0;
"#;
        let (syms, _, refs) = extract_ts_source(src, false, true).expect("fast path");
        for (name, line) in [
            ("delete", 1),
            ("sizes", 2),
            ("get", 3),
            ("leaders", 6),
            ("delete", 9),
            ("sizes", 10),
            ("get", 11),
            ("class", 12),
        ] {
            assert!(
                has_def(&syms, name, line),
                "{name}:{line} missing: {syms:?}"
            );
        }
        for (name, line) in [
            ("delete", 9),
            ("getCurrentDirectory", 14),
            ("catch", 15),
            ("dedent", 16),
        ] {
            assert!(
                has_call(&refs, name, line),
                "call {name}:{line} missing: {refs:?}"
            );
        }
    }
}
