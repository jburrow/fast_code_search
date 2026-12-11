//! Native single-pass Go symbol and reference extractor.
//!
//! On Go code tree-sitter was about 95% of an index build (Kubernetes
//! v1.31: 10.6 s with symbols, 0.5 s without): the GLR parse of every
//! file, then the upstream `tags.scm` query and a walk of the tree. This
//! lexes the file once (with Go's automatic semicolons) and reads the
//! declarations and type positions straight from the tokens.
//!
//! It reproduces what the tree-sitter path reports for Go
//! (`SymbolExtractor::symbols_and_refs_generic`):
//!
//! - definitions: functions and methods (a method's container is its
//!   receiver type), `type` specs (struct, interface or type) and aliases,
//!   and the first name of each `const` spec and of each ungrouped `var`
//!   spec, at any depth (a `var ( ... )` group has none: the walker only
//!   looks at `var_spec` children of `var_declaration`, and a group is a
//!   `var_spec_list`); local ones get the enclosing function as container;
//! - references: calls (`f()`, `x.f()`, `(f)()`, `(x.f)()`, conversions
//!   such as `string(b)`) and every type name in a type position.
//!
//! Anything it does not understand (unbalanced brackets, an unterminated
//! literal, a construct out of place) returns `None`, and the caller falls
//! back to tree-sitter. `symbols::corpus_parity` checks it against
//! tree-sitter on Kubernetes in CI.

use super::extractor::{ImportStatement, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::FxHashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kw {
    Break,
    Case,
    Chan,
    Const,
    Continue,
    Default,
    Defer,
    Else,
    Fallthrough,
    For,
    Func,
    Go,
    Goto,
    If,
    Import,
    Interface,
    Map,
    Package,
    Range,
    Return,
    Select,
    Struct,
    Switch,
    Type,
    Var,
}

fn keyword(s: &[u8]) -> Option<Kw> {
    Some(match s {
        b"break" => Kw::Break,
        b"case" => Kw::Case,
        b"chan" => Kw::Chan,
        b"const" => Kw::Const,
        b"continue" => Kw::Continue,
        b"default" => Kw::Default,
        b"defer" => Kw::Defer,
        b"else" => Kw::Else,
        b"fallthrough" => Kw::Fallthrough,
        b"for" => Kw::For,
        b"func" => Kw::Func,
        b"go" => Kw::Go,
        b"goto" => Kw::Goto,
        b"if" => Kw::If,
        b"import" => Kw::Import,
        b"interface" => Kw::Interface,
        b"map" => Kw::Map,
        b"package" => Kw::Package,
        b"range" => Kw::Range,
        b"return" => Kw::Return,
        b"select" => Kw::Select,
        b"struct" => Kw::Struct,
        b"switch" => Kw::Switch,
        b"type" => Kw::Type,
        b"var" => Kw::Var,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum K {
    Ident,
    Kw(Kw),
    /// Number, string, raw string or rune literal.
    Lit,
    LParen,
    RParen,
    LBrack,
    RBrack,
    LBrace,
    RBrace,
    /// `;`, written or inserted at a line end.
    Semi,
    Comma,
    Dot,
    Ellipsis,
    Colon,
    Define,
    Assign,
    Star,
    Arrow,
    Tilde,
    Pipe,
    Inc,
    /// Any other operator.
    Op,
    Eof,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    k: K,
    start: u32,
    end: u32,
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
}

/// Tokens of `src`, with the semicolons Go inserts at line ends. `None`
/// for an unterminated comment or literal, or a byte Go has no token for.
fn lex(src: &[u8], out: &mut Vec<Tok>) -> Option<()> {
    out.clear();
    let n = src.len();
    let mut i = 0usize;
    let mut line = 0u32;
    let mut line_start = 0usize;
    // Whether a newline here ends a statement (Go spec, "Semicolons").
    let mut semi_ok = false;
    macro_rules! newline {
        ($at:expr) => {{
            if semi_ok {
                let c = ($at - line_start) as u32;
                out.push(Tok {
                    k: K::Semi,
                    start: $at as u32,
                    end: $at as u32,
                    line,
                    col: c,
                    end_line: line,
                    end_col: c,
                });
                semi_ok = false;
            }
        }};
    }
    while i < n {
        let b = src[i];
        match b {
            b'\n' => {
                newline!(i);
                i += 1;
                line += 1;
                line_start = i;
                continue;
            }
            b' ' | b'\t' | b'\r' | 0x0c => {
                i += 1;
                continue;
            }
            b'/' if i + 1 < n && src[i + 1] == b'/' => {
                while i < n && src[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < n && src[i + 1] == b'*' => {
                let close = memchr::memmem::find(&src[i + 2..], b"*/")? + i + 2;
                let body = &src[i..close];
                if let Some(last_nl) = memchr::memrchr(b'\n', body) {
                    newline!(i);
                    line += memchr::memchr_iter(b'\n', body).count() as u32;
                    line_start = i + last_nl + 1;
                }
                i = close + 2;
                continue;
            }
            _ => {}
        }
        let start = i;
        let (sline, scol) = (line, (i - line_start) as u32);
        let k = match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | 0x80..=0xff => {
                while i < n
                    && matches!(src[i], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | 0x80..=0xff)
                {
                    i += 1;
                }
                match keyword(&src[start..i]) {
                    Some(kw) => K::Kw(kw),
                    None => K::Ident,
                }
            }
            b'0'..=b'9' => {
                i = number_end(src, i);
                K::Lit
            }
            b'.' if i + 1 < n && src[i + 1].is_ascii_digit() => {
                i = number_end(src, i);
                K::Lit
            }
            b'"' => {
                i += 1;
                loop {
                    match *src.get(i)? {
                        b'\\' => i += 2,
                        b'"' => break,
                        b'\n' => return None,
                        _ => i += 1,
                    }
                }
                i += 1;
                K::Lit
            }
            b'\'' => {
                i += 1;
                loop {
                    match *src.get(i)? {
                        b'\\' => i += 2,
                        b'\'' => break,
                        b'\n' => return None,
                        _ => i += 1,
                    }
                }
                i += 1;
                K::Lit
            }
            b'`' => {
                let close = memchr::memchr(b'`', &src[i + 1..])? + i + 1;
                for nl in memchr::memchr_iter(b'\n', &src[i..close]) {
                    line += 1;
                    line_start = i + nl + 1;
                }
                i = close + 1;
                K::Lit
            }
            _ => {
                let two = if i + 1 < n { src[i + 1] } else { 0 };
                let three = if i + 2 < n { src[i + 2] } else { 0 };
                let (k, len) = match (b, two, three) {
                    (b'(', _, _) => (K::LParen, 1),
                    (b')', _, _) => (K::RParen, 1),
                    (b'[', _, _) => (K::LBrack, 1),
                    (b']', _, _) => (K::RBrack, 1),
                    (b'{', _, _) => (K::LBrace, 1),
                    (b'}', _, _) => (K::RBrace, 1),
                    (b';', _, _) => (K::Semi, 1),
                    (b',', _, _) => (K::Comma, 1),
                    (b'.', b'.', b'.') => (K::Ellipsis, 3),
                    (b'.', _, _) => (K::Dot, 1),
                    (b':', b'=', _) => (K::Define, 2),
                    (b':', _, _) => (K::Colon, 1),
                    (b'=', b'=', _) => (K::Op, 2),
                    (b'=', _, _) => (K::Assign, 1),
                    (b'<', b'-', _) => (K::Arrow, 2),
                    (b'~', _, _) => (K::Tilde, 1),
                    (b'+', b'+', _) | (b'-', b'-', _) => (K::Inc, 2),
                    (b'|', b'|', _) => (K::Op, 2),
                    (b'|', b'=', _) => (K::Op, 2),
                    (b'|', _, _) => (K::Pipe, 1),
                    (b'*', b'=', _) => (K::Op, 2),
                    (b'*', _, _) => (K::Star, 1),
                    (b'&', b'^', b'=') | (b'<', b'<', b'=') | (b'>', b'>', b'=') => (K::Op, 3),
                    (b'&', b'&' | b'^' | b'=', _)
                    | (b'<', b'<' | b'=', _)
                    | (b'>', b'>' | b'=', _)
                    | (b'!', b'=', _)
                    | (b'+' | b'-' | b'/' | b'%' | b'^', b'=', _) => (K::Op, 2),
                    (b'&' | b'<' | b'>' | b'!' | b'+' | b'-' | b'/' | b'%' | b'^', _, _) => {
                        (K::Op, 1)
                    }
                    _ => return None,
                };
                i += len;
                k
            }
        };
        semi_ok = matches!(
            k,
            K::Ident | K::Lit | K::RParen | K::RBrack | K::RBrace | K::Inc
        ) || matches!(
            k,
            K::Kw(Kw::Break | Kw::Continue | Kw::Fallthrough | Kw::Return)
        );
        out.push(Tok {
            k,
            start: start as u32,
            end: i as u32,
            line: sline,
            col: scol,
            end_line: line,
            end_col: (i - line_start) as u32,
        });
    }
    let c = (n - line_start) as u32;
    if semi_ok {
        out.push(Tok {
            k: K::Semi,
            start: n as u32,
            end: n as u32,
            line,
            col: c,
            end_line: line,
            end_col: c,
        });
    }
    out.push(Tok {
        k: K::Eof,
        start: n as u32,
        end: n as u32,
        line,
        col: c,
        end_line: line,
        end_col: c,
    });
    Some(())
}

fn number_end(src: &[u8], start: usize) -> usize {
    let n = src.len();
    let hex = matches!(src.get(start..start + 2), Some(b"0x" | b"0X"));
    let mut i = start;
    while i < n {
        let c = src[i];
        let exponent_sign = (c == b'+' || c == b'-')
            && (matches!(src[i - 1], b'p' | b'P') || (!hex && matches!(src[i - 1], b'e' | b'E')));
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || exponent_sign {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Not understood: fall back to tree-sitter.
struct Bail;
type R<T> = Result<T, Bail>;

struct Parser<'a> {
    src: &'a str,
    toks: &'a [Tok],
    /// Index of the matching closer of each opener.
    close: &'a [u32],
    symbols: Vec<Symbol>,
    refs: Vec<SymbolRef>,
    want_refs: bool,
    ref_seen: FxHashSet<u32>,
    /// Start byte of each reference in `refs`.
    ref_starts: Vec<u32>,
    /// A trial parse: record nothing.
    dry: bool,
    /// Name ranges (start bytes) of the definitions tree-sitter's tags
    /// query reports: a reference there is dropped.
    tag_defs: FxHashSet<u32>,
}

/// What ends an expression scan at depth 0, besides its closing bracket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// A statement: `;`.
    Semi,
    /// A control clause header: the `{` that opens the body (a composite
    /// literal of a bare type name is not allowed here).
    Header,
    /// A `case` list: `:`.
    Colon,
    /// Only the closing bracket.
    Close,
    /// An element of a list: `,` (or the closing bracket).
    Comma,
}

impl<'a> Parser<'a> {
    #[inline]
    fn k(&self, i: usize) -> K {
        self.toks.get(i).map_or(K::Eof, |t| t.k)
    }

    fn text(&self, i: usize) -> &'a str {
        let t = &self.toks[i];
        &self.src[t.start as usize..t.end as usize]
    }

    fn closer(&self, i: usize) -> R<usize> {
        match self.close.get(i) {
            Some(&c) if c != u32::MAX => Ok(c as usize),
            _ => Err(Bail),
        }
    }

    fn reference(&mut self, i: usize, kind: RefKind) {
        if !self.want_refs || self.dry {
            return;
        }
        let t = self.toks[i];
        if self.ref_seen.insert(t.start) {
            self.ref_starts.push(t.start);
            self.refs.push(SymbolRef {
                name: self.text(i).to_string(),
                line: t.line,
                column: t.col,
                kind,
            });
        }
    }

    fn define(&mut self, i: usize, kind: SymbolType, span_from: usize, span_to: usize) {
        let t = self.toks[i];
        let (a, b) = (self.toks[span_from], self.toks[span_to.max(span_from)]);
        self.symbols.push(Symbol {
            name: self.text(i).to_string(),
            symbol_type: kind,
            line: t.line as usize,
            column: t.col as usize,
            is_definition: true,
            container: None,
            span: Some(Span {
                start_line: a.line as usize,
                start_column: a.col as usize,
                end_line: b.end_line as usize,
                end_column: b.end_col as usize,
            }),
        });
    }

    fn file(&mut self) -> R<()> {
        let mut i = 0usize;
        loop {
            match self.k(i) {
                K::Eof => return Ok(()),
                K::Semi => i += 1,
                K::Kw(Kw::Package) => {
                    if self.k(i + 1) != K::Ident {
                        return Err(Bail);
                    }
                    i += 2;
                }
                K::Kw(Kw::Import) => {
                    i += 1;
                    if self.k(i) == K::LParen {
                        i = self.closer(i)? + 1;
                    } else {
                        while !matches!(self.k(i), K::Semi | K::Eof) {
                            i += 1;
                        }
                    }
                }
                K::Kw(Kw::Func) => i = self.func_decl(i)?,
                K::Kw(Kw::Type | Kw::Var | Kw::Const) => i = self.decl(i)?,
                _ => return Err(Bail),
            }
        }
    }

    /// `func` at the top level: a function or method declaration.
    fn func_decl(&mut self, at: usize) -> R<usize> {
        let mut i = at + 1;
        let mut receiver_type: Option<usize> = None;
        let method = self.k(i) == K::LParen;
        if method {
            let close = self.closer(i)?;
            receiver_type = self.receiver_type(i + 1, close);
            i = self.params(i)?;
        }
        if self.k(i) != K::Ident {
            return Err(Bail);
        }
        let name = i;
        i += 1;
        if !method && self.k(i) == K::LBrack {
            i = self.type_params(i)?;
        }
        if self.k(i) != K::LParen {
            return Err(Bail);
        }
        i = self.params(i)?;
        i = self.result(i, false)?;
        let mut last = i - 1;
        if self.k(i) == K::LBrace {
            let close = self.closer(i)?;
            let first_sym = self.symbols.len();
            self.block(i, false)?;
            last = close;
            i = close + 1;
            // Symbols declared inside: placed before the function's own
            // below, then linked by span.
            let _ = first_sym;
        }
        self.tag_defs.insert(self.toks[name].start);
        let kind = if method {
            SymbolType::Method
        } else {
            SymbolType::Function
        };
        self.define(name, kind, at, last);
        if let Some(t) = receiver_type {
            let container = self.text(t).to_string();
            if let Some(s) = self.symbols.last_mut() {
                s.container = Some(container);
            }
        }
        Ok(i)
    }

    /// The last type name in a receiver, outside type arguments
    /// (`(s *Server[T])` is `Server`).
    fn receiver_type(&self, from: usize, to: usize) -> Option<usize> {
        let mut found = None;
        let mut i = from;
        while i < to {
            match self.k(i) {
                K::LBrack => {
                    i = self.closer(i).ok()? + 1;
                    continue;
                }
                K::Ident => {
                    // A name followed by a type is the receiver's name.
                    let next = self.k(i + 1);
                    if !(matches!(next, K::Ident | K::Star | K::LParen)) {
                        found = Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        found
    }

    /// A parameter list at `(`; returns the index after `)`.
    fn params(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        // Entries at depth 0.
        let mut entries: Vec<(usize, usize)> = Vec::new();
        let mut i = open + 1;
        let mut start = i;
        while i < close {
            match self.k(i) {
                K::LParen | K::LBrack | K::LBrace => i = self.closer(i)? + 1,
                K::Comma => {
                    entries.push((start, i));
                    i += 1;
                    start = i;
                }
                _ => i += 1,
            }
        }
        if start < close {
            entries.push((start, close));
        }
        let named = |p: &Self, (a, b): (usize, usize)| -> bool {
            b - a >= 2
                && p.k(a) == K::Ident
                && !matches!(p.k(a + 1), K::Dot)
                && !(p.k(a + 1) == K::LBrack && p.k(a + 2) != K::RBrack && {
                    // `T[int]` (a generic type) vs `a [4]int` (a name and
                    // an array): an array has an element type after `]`.
                    p.closer(a + 1).is_ok_and(|c| c + 1 >= b)
                })
        };
        let any_named = entries.iter().any(|&e| named(self, e));
        for &(a, b) in &entries {
            let mut t = a;
            if any_named {
                if b - a == 1 && self.k(a) == K::Ident {
                    continue;
                }
                if self.k(a) == K::Ident {
                    t = a + 1;
                }
            }
            if self.k(t) == K::Ellipsis {
                t += 1;
            }
            let end = self.ty(t)?;
            if end != b {
                return Err(Bail);
            }
        }
        Ok(close + 1)
    }

    /// An optional result after a signature: a parameter list or a type.
    /// `literal` is set for a function literal, whose body `{` follows.
    fn result(&mut self, i: usize, _literal: bool) -> R<usize> {
        match self.k(i) {
            K::LParen => self.params(i),
            K::Ident
            | K::Star
            | K::LBrack
            | K::Arrow
            | K::Kw(Kw::Map | Kw::Chan | Kw::Func | Kw::Struct | Kw::Interface) => self.ty(i),
            _ => Ok(i),
        }
    }

    /// Type parameters at `[`: `[K comparable, V any]`, `[T, U any]`.
    fn type_params(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        let mut i = open + 1;
        while i < close {
            match self.k(i) {
                K::Ident if matches!(self.k(i + 1), K::Comma) => i += 2,
                K::Ident => {
                    i = self.constraint(i + 1)?;
                    if self.k(i) == K::Comma {
                        i += 1;
                    }
                }
                _ => return Err(Bail),
            }
        }
        if i != close {
            return Err(Bail);
        }
        Ok(close + 1)
    }

    /// A constraint or interface type element: `~int | string`.
    fn constraint(&mut self, mut i: usize) -> R<usize> {
        i = self.ty(i)?;
        while self.k(i) == K::Pipe {
            i = self.ty(i + 1)?;
        }
        Ok(i)
    }

    /// A type at `i`; returns the index after it.
    fn ty(&mut self, i: usize) -> R<usize> {
        match self.k(i) {
            K::Ident => {
                let mut j = i;
                if self.k(i + 1) == K::Dot && self.k(i + 2) == K::Ident {
                    j = i + 2;
                }
                self.reference(j, RefKind::Type);
                j += 1;
                if self.k(j) == K::LBrack {
                    j = self.type_list(j)?;
                }
                Ok(j)
            }
            K::Star | K::Tilde => self.ty(i + 1),
            K::LParen => {
                let close = self.closer(i)?;
                let end = self.ty(i + 1)?;
                if end != close {
                    return Err(Bail);
                }
                Ok(close + 1)
            }
            K::LBrack => {
                let close = self.closer(i)?;
                if close == i + 1 || (close == i + 2 && self.k(i + 1) == K::Ellipsis) {
                } else {
                    self.expr(i + 1, close, Stop::Close)?;
                }
                self.ty(close + 1)
            }
            K::Kw(Kw::Map) => {
                if self.k(i + 1) != K::LBrack {
                    return Err(Bail);
                }
                let close = self.closer(i + 1)?;
                if self.ty(i + 2)? != close {
                    return Err(Bail);
                }
                self.ty(close + 1)
            }
            K::Kw(Kw::Chan) => {
                if self.k(i + 1) == K::Arrow {
                    self.ty(i + 2)
                } else {
                    self.ty(i + 1)
                }
            }
            K::Arrow if self.k(i + 1) == K::Kw(Kw::Chan) => self.ty(i + 2),
            K::Kw(Kw::Func) => {
                if self.k(i + 1) != K::LParen {
                    return Err(Bail);
                }
                let j = self.params(i + 1)?;
                self.result(j, false)
            }
            K::Kw(Kw::Struct) => {
                if self.k(i + 1) != K::LBrace {
                    return Err(Bail);
                }
                self.struct_body(i + 1)
            }
            K::Kw(Kw::Interface) => {
                if self.k(i + 1) != K::LBrace {
                    return Err(Bail);
                }
                self.interface_body(i + 1)
            }
            _ => Err(Bail),
        }
    }

    /// Type arguments at `[`: a comma-separated list of type elements.
    fn type_list(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        let mut i = open + 1;
        while i < close {
            i = self.constraint(i)?;
            match self.k(i) {
                K::Comma => i += 1,
                _ if i == close => {}
                _ => return Err(Bail),
            }
        }
        Ok(close + 1)
    }

    /// Items between `{` and its `}`, split at depth-0 `;`.
    fn items(&self, open: usize) -> R<Vec<(usize, usize)>> {
        let close = self.closer(open)?;
        let mut out = Vec::new();
        let mut i = open + 1;
        let mut start = i;
        while i < close {
            match self.k(i) {
                K::LParen | K::LBrack | K::LBrace => i = self.closer(i)? + 1,
                K::Semi => {
                    if start < i {
                        out.push((start, i));
                    }
                    i += 1;
                    start = i;
                }
                _ => i += 1,
            }
        }
        if start < close {
            out.push((start, close));
        }
        Ok(out)
    }

    fn struct_body(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        for (a, mut b) in self.items(open)? {
            if self.k(b - 1) == K::Lit && b - 1 > a {
                b -= 1; // the tag
            }
            let start = match (self.k(a), self.k(a + 1)) {
                (K::Star, _) => a,
                (K::Ident, K::Comma) => {
                    let mut i = a;
                    while self.k(i) == K::Ident && self.k(i + 1) == K::Comma {
                        i += 2;
                    }
                    if self.k(i) != K::Ident {
                        return Err(Bail);
                    }
                    i + 1
                }
                (K::Ident, K::Dot) => a,
                (K::Ident, _) if b - a == 1 => a,
                (K::Ident, K::LBrack) => {
                    let c = self.closer(a + 1)?;
                    if c + 1 >= b && self.k(a + 2) != K::RBrack {
                        a // `T[int]`: an embedded generic type
                    } else {
                        a + 1
                    }
                }
                (K::Ident, _) => a + 1,
                _ => return Err(Bail),
            };
            if self.ty(start)? != b {
                return Err(Bail);
            }
        }
        Ok(close + 1)
    }

    fn interface_body(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        for (a, b) in self.items(open)? {
            let end = if self.k(a) == K::Ident && self.k(a + 1) == K::LParen {
                let j = self.params(a + 1)?;
                self.result(j, false)?
            } else {
                self.constraint(a)?
            };
            if end != b {
                return Err(Bail);
            }
        }
        Ok(close + 1)
    }

    /// `type`, `var` or `const` at `at`, at the top level or as a
    /// statement; returns the index after it.
    fn decl(&mut self, at: usize) -> R<usize> {
        let kw = self.k(at);
        let i = at + 1;
        let group = self.k(i) == K::LParen;
        let specs: Vec<(usize, usize)> = if group {
            let close = self.closer(i)?;
            let mut out = Vec::new();
            let mut j = i + 1;
            let mut start = j;
            while j < close {
                match self.k(j) {
                    K::LParen | K::LBrack | K::LBrace => j = self.closer(j)? + 1,
                    K::Semi => {
                        if start < j {
                            out.push((start, j));
                        }
                        j += 1;
                        start = j;
                    }
                    _ => j += 1,
                }
            }
            if start < close {
                out.push((start, close));
            }
            out
        } else {
            let mut j = i;
            loop {
                match self.k(j) {
                    K::LParen | K::LBrack | K::LBrace => j = self.closer(j)? + 1,
                    K::Semi | K::Eof | K::RBrace | K::RParen => break,
                    _ => j += 1,
                }
            }
            vec![(i, j)]
        };
        let end = if group {
            self.closer(i)? + 1
        } else {
            specs[0].1
        };
        for (a, b) in specs {
            match kw {
                K::Kw(Kw::Type) => self.type_spec(a, b)?,
                K::Kw(Kw::Var) => {
                    self.value_spec(a, b, (!group).then_some(SymbolType::Variable))?
                }
                _ => self.value_spec(a, b, Some(SymbolType::Constant))?,
            }
        }
        Ok(end)
    }

    fn type_spec(&mut self, a: usize, b: usize) -> R<()> {
        if self.k(a) != K::Ident {
            return Err(Bail);
        }
        let mut i = a + 1;
        if self.k(i) == K::LBrack && self.looks_like_type_params(i) {
            i = self.type_params(i)?;
        }
        if self.k(i) == K::Assign {
            // `type A = B`: the walker's definition; tree-sitter's tags
            // query also reports the name as a type reference.
            self.reference(a, RefKind::Type);
            if self.ty(i + 1)? != b {
                return Err(Bail);
            }
            self.define(a, SymbolType::Type, a, b - 1);
            return Ok(());
        }
        let kind = match self.k(i) {
            K::Kw(Kw::Struct) => SymbolType::Struct,
            K::Kw(Kw::Interface) => SymbolType::Interface,
            _ => SymbolType::Type,
        };
        let first_sym = self.symbols.len();
        if self.ty(i)? != b {
            return Err(Bail);
        }
        let _ = first_sym;
        self.tag_defs.insert(self.toks[a].start);
        self.define(a, kind, a, b - 1);
        Ok(())
    }

    /// `[T any]` after a type name (type parameters) rather than `[N]`
    /// (an array length).
    fn looks_like_type_params(&self, open: usize) -> bool {
        self.k(open + 1) == K::Ident
            && matches!(
                self.k(open + 2),
                K::Ident
                    | K::Comma
                    | K::Tilde
                    | K::LBrack
                    | K::Kw(Kw::Interface | Kw::Func | Kw::Map | Kw::Chan | Kw::Struct)
            )
    }

    /// A `var` or `const` spec: names, an optional type, optional values.
    /// The first name is a definition of `kind` when given.
    fn value_spec(&mut self, a: usize, b: usize, kind: Option<SymbolType>) -> R<()> {
        let mut i = a;
        loop {
            if self.k(i) != K::Ident {
                return Err(Bail);
            }
            i += 1;
            if self.k(i) == K::Comma {
                i += 1;
            } else {
                break;
            }
        }
        if i < b && self.k(i) != K::Assign {
            i = self.ty(i)?;
        }
        if i < b {
            if self.k(i) != K::Assign {
                return Err(Bail);
            }
            self.expr(i + 1, b, Stop::Close)?;
        }
        if let Some(kind) = kind {
            self.define(a, kind, a, b - 1);
        }
        Ok(())
    }

    /// A block at `{`: statements up to its `}`. `type_switch` is set for
    /// the body of a type switch, whose `case` lists are types.
    fn block(&mut self, open: usize, type_switch: bool) -> R<()> {
        let close = self.closer(open)?;
        let mut i = open + 1;
        while i < close {
            i = self.statement(i, close, type_switch)?;
        }
        Ok(())
    }

    /// One statement at `i` (before `end`); returns where the next starts.
    fn statement(&mut self, i: usize, end: usize, type_switch: bool) -> R<usize> {
        match self.k(i) {
            K::Semi => Ok(i + 1),
            K::Kw(Kw::Type | Kw::Var | Kw::Const) => self.decl(i),
            K::LBrace => {
                self.block(i, false)?;
                Ok(self.closer(i)? + 1)
            }
            K::Kw(Kw::If | Kw::For | Kw::Switch | Kw::Select) => self.control(i),
            K::Kw(Kw::Case) => {
                let colon = self.find_colon(i + 1, end)?;
                if type_switch {
                    let mut j = i + 1;
                    while j < colon {
                        j = self.ty(j)?;
                        match self.k(j) {
                            K::Comma => j += 1,
                            _ if j == colon => {}
                            _ => return Err(Bail),
                        }
                    }
                } else {
                    self.expr(i + 1, colon, Stop::Close)?;
                }
                Ok(colon + 1)
            }
            K::Kw(Kw::Default) => {
                if self.k(i + 1) != K::Colon {
                    return Err(Bail);
                }
                Ok(i + 2)
            }
            K::Ident if self.k(i + 1) == K::Colon => Ok(i + 2), // a label
            K::Kw(
                Kw::Go
                | Kw::Defer
                | Kw::Return
                | Kw::Goto
                | Kw::Break
                | Kw::Continue
                | Kw::Fallthrough,
            ) => self.expr(i + 1, end, Stop::Semi),
            K::Kw(Kw::Func) | K::Kw(Kw::Struct | Kw::Map | Kw::Chan | Kw::Interface) => {
                self.expr(i, end, Stop::Semi)
            }
            K::Kw(_) => Err(Bail),
            _ => self.expr(i, end, Stop::Semi),
        }
    }

    /// The `:` that ends a `case` list.
    fn find_colon(&self, mut i: usize, end: usize) -> R<usize> {
        while i < end {
            match self.k(i) {
                K::LParen | K::LBrack | K::LBrace => i = self.closer(i)? + 1,
                K::Colon => return Ok(i),
                _ => i += 1,
            }
        }
        Err(Bail)
    }

    /// `if`, `for`, `switch` or `select` at `at`, with its body (and an
    /// `else` chain).
    fn control(&mut self, at: usize) -> R<usize> {
        let kw = self.k(at);
        let body = self.expr(at + 1, usize::MAX, Stop::Header)?;
        if self.k(body) != K::LBrace {
            return Err(Bail);
        }
        let type_switch = kw == K::Kw(Kw::Switch) && self.has_type_guard(at + 1, body);
        self.block(body, type_switch)?;
        let mut i = self.closer(body)? + 1;
        if kw == K::Kw(Kw::If) && self.k(i) == K::Kw(Kw::Else) {
            match self.k(i + 1) {
                K::Kw(Kw::If) => i = self.control(i + 1)?,
                K::LBrace => {
                    self.block(i + 1, false)?;
                    i = self.closer(i + 1)? + 1;
                }
                _ => return Err(Bail),
            }
        }
        Ok(i)
    }

    /// Whether a switch header holds `.(type)`.
    fn has_type_guard(&self, from: usize, to: usize) -> bool {
        (from..to).any(|j| {
            self.k(j) == K::Dot
                && self.k(j + 1) == K::LParen
                && self.k(j + 2) == K::Kw(Kw::Type)
                && self.k(j + 3) == K::RParen
        })
    }

    /// Whether `from..to` is exactly one type (tried without recording).
    fn is_type(&mut self, from: usize, to: usize) -> bool {
        let was = std::mem::replace(&mut self.dry, true);
        let ok = self.ty(from).is_ok_and(|e| e == to);
        self.dry = was;
        ok
    }

    /// Whether `[` at `open` holds a list of types (tried without
    /// recording).
    fn is_type_list(&mut self, open: usize) -> bool {
        let was = std::mem::replace(&mut self.dry, true);
        let ok = self.type_list(open).is_ok();
        self.dry = was;
        ok
    }

    /// The end of the first argument in the list at `open`: the index of
    /// the depth-0 `,` or of `)`.
    fn first_arg_end(&self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        let mut i = open + 1;
        while i < close {
            match self.k(i) {
                K::LParen | K::LBrack | K::LBrace => i = self.closer(i)? + 1,
                K::Comma => return Ok(i),
                _ => i += 1,
            }
        }
        Ok(close)
    }

    /// Whether the token before `i` ends an operand (so `[` indexes it).
    fn after_operand(&self, i: usize, from: usize) -> bool {
        i > from
            && matches!(
                self.k(i - 1),
                K::Ident | K::Lit | K::RParen | K::RBrack | K::RBrace
            )
    }

    /// Expressions from `i` up to the depth-0 token `stop` names (or
    /// `end`, a closing bracket); returns the index of that token (for
    /// `Semi`, the one after it).
    fn expr(&mut self, from: usize, end: usize, stop: Stop) -> R<usize> {
        let mut i = from;
        loop {
            if i >= end {
                return Ok(end);
            }
            let k = self.k(i);
            match k {
                K::Eof => return if end == usize::MAX { Err(Bail) } else { Ok(i) },
                K::RBrace | K::RParen | K::RBrack => return Ok(i),
                K::Semi if stop == Stop::Semi => return Ok(i + 1),
                K::Semi if stop == Stop::Header => i += 1,
                K::Colon if stop == Stop::Colon => return Ok(i),
                K::Comma if stop == Stop::Comma => return Ok(i),
                K::LBrace if stop == Stop::Header => return Ok(i),
                K::LBrace => {
                    // A literal value without a type (an element of an
                    // outer composite literal).
                    i = self.literal(i)?;
                }
                K::Ident => {
                    let next = self.k(i + 1);
                    if next == K::LParen {
                        self.reference(i, RefKind::Call);
                        if matches!(self.text(i), "new" | "make") {
                            // The first argument of `new` / `make` is a
                            // type when it can be one.
                            let arg_end = self.first_arg_end(i + 1)?;
                            if arg_end > i + 2 && self.is_type(i + 2, arg_end) {
                                self.ty(i + 2)?;
                                let close = self.closer(i + 1)?;
                                if arg_end < close {
                                    self.expr(arg_end + 1, close, Stop::Close)?;
                                }
                                i = close + 1;
                                continue;
                            }
                        }
                        i += 1;
                    } else if next == K::LBrace && stop != Stop::Header {
                        self.reference(i, RefKind::Type);
                        i = self.literal(i + 1)?;
                    } else if next == K::Dot
                        && self.k(i + 2) == K::Ident
                        && self.k(i + 3) == K::LBrace
                        && stop != Stop::Header
                    {
                        self.reference(i + 2, RefKind::Type);
                        i = self.literal(i + 3)?;
                    } else {
                        i += 1;
                    }
                }
                K::Dot => match self.k(i + 1) {
                    K::Ident => {
                        if self.k(i + 2) == K::LParen {
                            self.reference(i + 1, RefKind::Call);
                        }
                        i += 2;
                    }
                    K::LParen => {
                        let close = self.closer(i + 1)?;
                        if !(self.k(i + 2) == K::Kw(Kw::Type) && close == i + 3)
                            && self.ty(i + 2)? != close
                        {
                            return Err(Bail);
                        }
                        i = close + 1;
                    }
                    _ => return Err(Bail),
                },
                K::LParen => {
                    let close = self.closer(i)?;
                    if self.k(close + 1) == K::LParen && !self.after_operand(i, from) {
                        // `(f)(x)`, `(x.f)(y)`: the callee is named.
                        let inner = &self.toks[i + 1..close];
                        let selector = !inner.is_empty()
                            && inner.len() % 2 == 1
                            && inner.iter().enumerate().all(|(n, t)| {
                                if n % 2 == 0 {
                                    t.k == K::Ident
                                } else {
                                    t.k == K::Dot
                                }
                            });
                        if selector {
                            self.reference(close - 1, RefKind::Call);
                            i = close + 1;
                            continue;
                        }
                    }
                    self.expr(i + 1, close, Stop::Close)?;
                    i = close + 1;
                }
                K::LBrack => {
                    let close = self.closer(i)?;
                    if self.after_operand(i, from) {
                        // `T[int]{...}` (a composite literal) and
                        // `T[int](x)` (a conversion, one operand) name a
                        // generic type `T` or `pkg.T`; anything else is an
                        // index or slice (`f[T]()` and `f[T](a, b)` too,
                        // as tree-sitter reads them).
                        let name = i - 1;
                        let generic_name = self.k(name) == K::Ident
                            && (self.k(name.wrapping_sub(1)) != K::Dot
                                || (name >= 2
                                    && self.k(name - 2) == K::Ident
                                    && self.k(name.wrapping_sub(3)) != K::Dot));
                        let after = self.k(close + 1);
                        let one_operand = after == K::LParen && {
                            let args = self.closer(close + 1)?;
                            let first = self.first_arg_end(close + 1)?;
                            first > close + 2
                                && self.k(first - 1) != K::Ellipsis
                                && (first == args
                                    || (first + 1 == args && self.k(first) == K::Comma))
                        };
                        // A single plain name is read as an index unless
                        // the form forces a type; a list, or a pointer,
                        // qualified or composite type, is type arguments.
                        let plain = (close == i + 2 && self.k(i + 1) == K::Ident)
                            || (close == i + 3
                                && self.k(i + 1) == K::Star
                                && self.k(i + 2) == K::Ident);
                        let generic = generic_name
                            && ((after == K::LBrace && stop != Stop::Header) || one_operand)
                            && self.is_type_list(i);
                        let type_args = !generic
                            && after == K::LParen
                            && !plain
                            && self.k(name) == K::Ident
                            && self.is_type_list(i);
                        if generic {
                            self.reference(name, RefKind::Type);
                            self.type_list(i)?;
                            i = close + 1;
                            if after == K::LBrace {
                                i = self.literal(i)?;
                            }
                        } else if type_args {
                            self.reference(name, RefKind::Call);
                            self.type_list(i)?;
                            i = close + 1;
                        } else {
                            self.expr(i + 1, close, Stop::Close)?;
                            i = close + 1;
                        }
                    } else {
                        i = self.ty(i)?;
                        if self.k(i) == K::LBrace {
                            i = self.literal(i)?;
                        }
                    }
                }
                K::Kw(Kw::Func) => {
                    if self.k(i + 1) != K::LParen {
                        return Err(Bail);
                    }
                    let j = self.params(i + 1)?;
                    let j = self.result(j, true)?;
                    if self.k(j) == K::LBrace {
                        self.block(j, false)?;
                        i = self.closer(j)? + 1;
                    } else {
                        i = j;
                    }
                }
                K::Kw(Kw::Struct | Kw::Map) => {
                    i = self.ty(i)?;
                    if self.k(i) == K::LBrace {
                        i = self.literal(i)?;
                    }
                }
                K::Kw(Kw::Interface | Kw::Chan) => i = self.ty(i)?,
                K::Arrow if self.k(i + 1) == K::Kw(Kw::Chan) => i = self.ty(i)?,
                K::Kw(Kw::Range) => i += 1,
                K::Kw(Kw::Type) => return Err(Bail),
                K::Kw(_) => return Err(Bail),
                _ => i += 1,
            }
        }
    }

    /// A literal value at `{`: elements and keys, any of which may be a
    /// literal value itself. Returns the index after `}`.
    fn literal(&mut self, open: usize) -> R<usize> {
        let close = self.closer(open)?;
        self.expr(open + 1, close, Stop::Close)?;
        Ok(close + 1)
    }
}

/// Bracket pairs of `toks`: `close[i]` is the index of the closer of the
/// opener at `i` (`u32::MAX` elsewhere). `None` when unbalanced.
fn match_brackets(toks: &[Tok], close: &mut Vec<u32>) -> Option<()> {
    close.clear();
    close.resize(toks.len(), u32::MAX);
    let mut stack: Vec<(usize, K)> = Vec::with_capacity(64);
    for (i, t) in toks.iter().enumerate() {
        match t.k {
            K::LParen | K::LBrack | K::LBrace => stack.push((i, t.k)),
            K::RParen | K::RBrack | K::RBrace => {
                let (o, ok) = stack.pop()?;
                let want = match ok {
                    K::LParen => K::RParen,
                    K::LBrack => K::RBrack,
                    _ => K::RBrace,
                };
                if t.k != want {
                    return None;
                }
                close[o] = i as u32;
            }
            _ => {}
        }
    }
    stack.is_empty().then_some(())
}

/// Symbols, imports (none for Go: the graph does not resolve Go imports)
/// and references of a Go file, or `None` to use tree-sitter instead.
#[allow(clippy::type_complexity)]
pub(super) fn extract_go_source(
    source: &str,
    extract_refs: bool,
) -> Option<(Vec<Symbol>, Vec<ImportStatement>, Vec<SymbolRef>)> {
    thread_local! {
        static TOKS: std::cell::RefCell<Vec<Tok>> = const { std::cell::RefCell::new(Vec::new()) };
        static CLOSE: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    TOKS.with(|tc| {
        CLOSE.with(|cc| {
            let mut toks = tc.borrow_mut();
            let mut close = cc.borrow_mut();
            lex(source.as_bytes(), &mut toks)?;
            match_brackets(&toks, &mut close)?;
            let mut p = Parser {
                src: source,
                toks: &toks,
                close: &close,
                symbols: Vec::new(),
                refs: Vec::new(),
                want_refs: extract_refs,
                ref_seen: FxHashSet::default(),
                ref_starts: Vec::new(),
                dry: false,
                tag_defs: FxHashSet::default(),
            };
            p.file().ok()?;
            let Parser {
                mut symbols,
                mut refs,
                ref_starts,
                tag_defs,
                ..
            } = p;
            if !tag_defs.is_empty() && !refs.is_empty() {
                // A definition's name is never a reference to itself.
                let mut keep = ref_starts.iter().map(|s| !tag_defs.contains(s));
                refs.retain(|_| keep.next().unwrap_or(true));
            }
            symbols.sort_by_key(|s| (s.line, s.column));
            super::scope::link(&mut symbols);
            refs.sort_by_key(|r| (r.line, r.column));
            if toks.capacity() > 65_536 {
                *toks = Vec::new();
                *close = Vec::new();
            }
            Some((symbols, Vec::new(), refs))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::SymbolExtractor;
    use std::collections::BTreeSet;
    use std::path::Path;

    #[allow(clippy::type_complexity)]
    fn both(
        src: &str,
    ) -> (
        (Vec<Symbol>, Vec<SymbolRef>),
        Option<(Vec<Symbol>, Vec<SymbolRef>)>,
    ) {
        let (ts, _, ts_refs) = SymbolExtractor::new(Path::new("a.go"))
            .extract_all_with_refs_tree_sitter(src)
            .unwrap();
        let fast = extract_go_source(src, true).map(|(s, _, r)| (s, r));
        ((ts, ts_refs), fast)
    }

    type DefKey = (String, usize, String, Option<String>);
    type RefKey = (String, u32, u32, String);

    fn def_keys(v: &[Symbol]) -> BTreeSet<DefKey> {
        v.iter()
            .map(|s| {
                (
                    s.name.clone(),
                    s.line,
                    format!("{:?}", s.symbol_type),
                    s.container.clone(),
                )
            })
            .collect()
    }

    fn ref_keys(v: &[SymbolRef]) -> BTreeSet<RefKey> {
        v.iter()
            .map(|r| (r.name.clone(), r.line, r.column, format!("{:?}", r.kind)))
            .collect()
    }

    const SAMPLE: &str = r#"package p

import (
	"fmt"
	ctx "context"
)

// Server serves.
type Server struct {
	Port, Backup int
	*Embedded
	pkg.Other
	List[int]
	F    func(a, b string) (int, error) `json:"f"`
	M    map[Key][]*Value
	C    <-chan struct{}
}

type (
	ID    string
	Alias = fmt.Stringer
	Set[T comparable] map[T]struct{}
	Arr   [N]int
	I     interface {
		fmt.Stringer
		~int | ~string
		Do(x int) (err error)
	}
)

const (
	A = iota
	B
	C, D = 1, 2
)

var x, y int = f(), g()

var (
	grouped = 1
	other   Server
)

func (s *Server) Run(c ctx.Context, args ...string) error {
	var local = Server{Port: 1}
	type inner struct{ v []byte }
	const k = 3
	switch v := any(s).(type) {
	case *Server, nil:
		_ = v
	case []int:
	}
	for _, it := range []ID{"a"} {
		fmt.Println(it, string(it), []byte("x"))
	}
	if ok := s.check(func(v int) bool { return v > 0 }); ok {
		m := make(map[string]Set[int], 3)
		p := new(Server)
		q := ptr.To[int64](5)
		r := sets.New[string]()
		t := Map[ID, int](items, fn)
		(s.helper)(m, p, q, r, t)
		(run)()
	} else if x := <-make(chan int); x > 0 {
		goto done
	}
done:
	return fmt.Errorf("%v", local)
}

func Generic[K comparable, V any](m map[K]V) (out []V) {
	f := func() {
		var deep = 1
		_ = deep
	}
	f()
	return
}

func (Server) Stop() {}
"#;

    #[test]
    fn matches_tree_sitter_on_sample() {
        let ((ts, ts_refs), fast) = both(SAMPLE);
        let (fs, fr) = fast.expect("fast path refused the sample");
        assert_eq!(def_keys(&fs), def_keys(&ts));
        assert_eq!(ref_keys(&fr), ref_keys(&ts_refs));
        // Spot checks, so the test fails if both sides lose something.
        let defs = def_keys(&fs);
        let has = |name: &str, kind: &str, container: Option<&str>| {
            defs.iter()
                .any(|d| d.0 == name && d.2 == kind && d.3.as_deref() == container)
        };
        assert!(has("Run", "Method", Some("Server")));
        assert!(has("Stop", "Method", Some("Server")));
        assert!(has("local", "Variable", Some("Server.Run")));
        assert!(has("inner", "Struct", Some("Server.Run")));
        assert!(has("Set", "Type", None));
        assert!(has("I", "Interface", None));
        assert!(has("Alias", "Type", None));
        assert!(has("C", "Constant", None));
        assert!(has("deep", "Variable", Some("Generic")));
        // A `var ( ... )` group has no definitions (as tree-sitter's walker).
        assert!(!defs.iter().any(|d| d.0 == "grouped"));
    }

    /// Cut anywhere, the extractor neither panics nor loops: it answers or
    /// refuses.
    #[test]
    fn truncated_input_is_refused_or_read() {
        for end in (0..SAMPLE.len()).filter(|&e| SAMPLE.is_char_boundary(e)) {
            let _ = extract_go_source(&SAMPLE[..end], true);
        }
        for bad in [
            "package p
func f() {",
            "package p
var s = \"x",
            "package p
/* x",
            "x := 1",
            "package p
func (a) {}",
        ] {
            let _ = extract_go_source(bad, true);
        }
    }

    /// Detailed comparison with tree-sitter over a corpus of Go files:
    /// `FCS_GO_CORPUS=bench-corpus/kubernetes cargo test --release --lib
    /// go_fast::tests::corpus_diff -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs FCS_GO_CORPUS"]
    fn corpus_diff() {
        let root = std::env::var("FCS_GO_CORPUS").expect("FCS_GO_CORPUS");
        let mut files = Vec::new();
        fn walk(d: &Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = std::fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() && p.file_name().is_some_and(|n| n != ".git") {
                    walk(&p, out);
                } else if ft.is_file() && p.extension().is_some_and(|x| x == "go") {
                    out.push(p);
                }
            }
        }
        walk(Path::new(&root), &mut files);
        files.sort();
        let (mut n, mut fallback, mut def_bad, mut ref_missing, mut ref_extra, mut ref_total) =
            (0, 0, 0, 0, 0, 0);
        let mut def_samples = Vec::new();
        let mut miss: std::collections::BTreeMap<String, (usize, String)> = Default::default();
        let mut extra: std::collections::BTreeMap<String, (usize, String)> = Default::default();
        let mut fb_samples = Vec::new();
        for f in &files {
            let Ok(src) = std::fs::read_to_string(f) else {
                continue;
            };
            n += 1;
            let ((ts, ts_refs), fast) = both(&src);
            let Some((fs, fr)) = fast else {
                fallback += 1;
                if fb_samples.len() < 15 {
                    fb_samples.push(f.display().to_string());
                }
                continue;
            };
            let (a, b) = (def_keys(&ts), def_keys(&fs));
            if a != b {
                def_bad += 1;
                if def_samples.len() < 30 {
                    let lost: Vec<_> = a.difference(&b).take(3).collect();
                    let added: Vec<_> = b.difference(&a).take(3).collect();
                    def_samples.push(format!("{}: lost {lost:?} added {added:?}", f.display()));
                }
            }
            let (a, b) = (ref_keys(&ts_refs), ref_keys(&fr));
            ref_total += a.len();
            let lines: Vec<&str> = src.lines().collect();
            for k in a.difference(&b) {
                ref_missing += 1;
                let e = miss
                    .entry(format!("{} {}", k.3, k.0))
                    .or_insert((0, String::new()));
                e.0 += 1;
                if e.1.is_empty() {
                    e.1 = format!(
                        "{}:{} `{}`",
                        f.display(),
                        k.1 + 1,
                        lines.get(k.1 as usize).unwrap_or(&"").trim()
                    );
                }
            }
            for k in b.difference(&a) {
                ref_extra += 1;
                let e = extra
                    .entry(format!("{} {}", k.3, k.0))
                    .or_insert((0, String::new()));
                e.0 += 1;
                if e.1.is_empty() {
                    e.1 = format!(
                        "{}:{} `{}`",
                        f.display(),
                        k.1 + 1,
                        lines.get(k.1 as usize).unwrap_or(&"").trim()
                    );
                }
            }
        }
        eprintln!("{n} files, {fallback} fell back, {def_bad} with different definitions");
        eprintln!("refs: {ref_total} from tree-sitter, {ref_missing} missing, {ref_extra} extra");
        for s in &fb_samples {
            eprintln!("  fallback: {s}");
        }
        for s in &def_samples {
            eprintln!("  defs: {s}");
        }
        let mut m: Vec<_> = miss.into_iter().collect();
        m.sort_by_key(|a| std::cmp::Reverse(a.1 .0));
        for (k, (c, ex)) in m.iter().take(25) {
            eprintln!("  missing {c:6} {k}: {ex}");
        }
        let mut x: Vec<_> = extra.into_iter().collect();
        x.sort_by_key(|a| std::cmp::Reverse(a.1 .0));
        for (k, (c, ex)) in x.iter().take(25) {
            eprintln!("  extra   {c:6} {k}: {ex}");
        }
    }
}
