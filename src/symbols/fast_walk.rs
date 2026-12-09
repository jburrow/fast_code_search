//! Single-pass `TreeCursor` extractors for Rust and Python.
//!
//! Replacing the multi-pass pipeline (`tags.scm` QueryCursor, `extract_functions`,
//! `extract_*_imports`, `extract_from_macro_bodies` walk, `python_locals` walk,
//! and `scope::assign` `Node::parent` climbs) with one depth-first walk over
//! named nodes using cached `u16` `kind_id()` and `field_id()` eliminates ~40%
//! of index build instructions while producing identical symbols, spans,
//! containers, references and imports.

use super::extractor::{ImportStatement, ImportType, RefKind, Span, Symbol, SymbolRef, SymbolType};
use rustc_hash::FxHashSet;
use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::OnceLock;
use tree_sitter::{Language, Node};

/// Matches `scope::MAX_DECL_CHILDREN`.
const MAX_DECL_CHILDREN: u32 = 48;

#[inline]
fn span_of(node: Node) -> Span {
    let (a, b) = (node.start_position(), node.end_position());
    Span {
        start_line: a.row,
        start_column: a.column,
        end_line: b.row,
        end_column: b.column,
    }
}

#[inline]
fn kind_id(lang: &Language, kind: &str) -> u16 {
    let id = lang.id_for_node_kind(kind, true);
    debug_assert_ne!(id, 0, "unknown tree-sitter node kind: {kind}");
    id
}

#[inline]
fn field_id(lang: &Language, name: &str) -> u16 {
    let id = lang.field_id_for_name(name).map_or(0, NonZeroU16::get);
    debug_assert_ne!(id, 0, "unknown tree-sitter field name: {name}");
    id
}

// ============================================================================
// Rust single-pass extractor
// ============================================================================

struct RustIds {
    struct_item: u16,
    enum_item: u16,
    union_item: u16,
    type_item: u16,
    trait_item: u16,
    mod_item: u16,
    macro_definition: u16,
    function_item: u16,
    function_signature_item: u16,
    const_item: u16,
    static_item: u16,
    impl_item: u16,
    declaration_list: u16,
    call_expression: u16,
    field_expression: u16,
    scoped_identifier: u16,
    scoped_type_identifier: u16,
    generic_function: u16,
    macro_invocation: u16,
    token_tree: u16,
    use_declaration: u16,
    identifier: u16,
    type_identifier: u16,
    field_identifier: u16,
    // Fields
    f_name: u16,
    f_type: u16,
    f_function: u16,
    f_field: u16,
    f_macro: u16,
    f_argument: u16,
}

fn rust_ids() -> &'static RustIds {
    static IDS: OnceLock<RustIds> = OnceLock::new();
    IDS.get_or_init(|| {
        let lang: Language = tree_sitter_rust::LANGUAGE.into();
        RustIds {
            struct_item: kind_id(&lang, "struct_item"),
            enum_item: kind_id(&lang, "enum_item"),
            union_item: kind_id(&lang, "union_item"),
            type_item: kind_id(&lang, "type_item"),
            trait_item: kind_id(&lang, "trait_item"),
            mod_item: kind_id(&lang, "mod_item"),
            macro_definition: kind_id(&lang, "macro_definition"),
            function_item: kind_id(&lang, "function_item"),
            function_signature_item: kind_id(&lang, "function_signature_item"),
            const_item: kind_id(&lang, "const_item"),
            static_item: kind_id(&lang, "static_item"),
            impl_item: kind_id(&lang, "impl_item"),
            declaration_list: kind_id(&lang, "declaration_list"),
            call_expression: kind_id(&lang, "call_expression"),
            field_expression: kind_id(&lang, "field_expression"),
            scoped_identifier: kind_id(&lang, "scoped_identifier"),
            scoped_type_identifier: kind_id(&lang, "scoped_type_identifier"),
            generic_function: kind_id(&lang, "generic_function"),
            macro_invocation: kind_id(&lang, "macro_invocation"),
            token_tree: kind_id(&lang, "token_tree"),
            use_declaration: kind_id(&lang, "use_declaration"),
            identifier: kind_id(&lang, "identifier"),
            type_identifier: kind_id(&lang, "type_identifier"),
            field_identifier: kind_id(&lang, "field_identifier"),
            f_name: field_id(&lang, "name"),
            f_type: field_id(&lang, "type"),
            f_function: field_id(&lang, "function"),
            f_field: field_id(&lang, "field"),
            f_macro: field_id(&lang, "macro"),
            f_argument: field_id(&lang, "argument"),
        }
    })
}

/// Brace-delimited macro body discovered during a Rust walk that looks like it
/// contains Rust item definitions (`fn `, `struct `, ...).
pub(super) struct MacroBody {
    pub(super) range: Range<usize>,
    pub(super) row_offset: u32,
}

/// Extract Rust definitions (with spans & containers), references, optional
/// imports, and optional candidate macro bodies in a single `TreeCursor` walk.
pub(super) fn extract_rust(
    root: Node,
    source: &str,
    mut imports: Option<&mut Vec<ImportStatement>>,
    mut macro_bodies: Option<&mut Vec<MacroBody>>,
) -> (Vec<Symbol>, Vec<SymbolRef>) {
    let ids = rust_ids();
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut walker_only: Vec<Symbol> = Vec::new();
    let mut refs: Vec<SymbolRef> = Vec::new();
    let mut seen_tag_defs: FxHashSet<(usize, usize)> = FxHashSet::default();
    let mut inline_imports_seen: FxHashSet<&str> = FxHashSet::default();

    let mut kind_stack: Vec<u16> = Vec::with_capacity(32);
    let mut cursor = root.walk();

    #[inline]
    fn push_ref(refs: &mut Vec<SymbolRef>, node: Node, source: &str, kind: RefKind) {
        let range = node.byte_range();
        if let Some(name) = source.get(range) {
            if !name.is_empty() {
                let start = node.start_position();
                refs.push(SymbolRef {
                    name: name.to_string(),
                    line: start.row as u32,
                    column: start.column as u32,
                    kind,
                });
            }
        }
    }

    #[inline]
    fn decl_span(def_node: Node, name_node: Node) -> Span {
        if def_node.child_count() <= MAX_DECL_CHILDREN {
            span_of(def_node)
        } else {
            span_of(name_node)
        }
    }

    loop {
        let node = cursor.node();
        let mut descend = node.is_named();
        if descend {
            let k = node.kind_id();
            let parent_kind = kind_stack.last().copied().unwrap_or(0);

            if k == ids.use_declaration {
                if let Some(imps) = imports.as_deref_mut() {
                    if let Some(path_node) = node.child_by_field_id(ids.f_argument) {
                        let path = &source[path_node.byte_range()];
                        imps.push(ImportStatement {
                            path: path.to_string(),
                            line: node.start_position().row,
                            import_type: ImportType::Rust,
                        });
                    } else {
                        let text = &source[node.byte_range()];
                        let path = text.trim_start_matches("use").trim_end_matches(';').trim();
                        if !path.is_empty() {
                            imps.push(ImportStatement {
                                path: path.to_string(),
                                line: node.start_position().row,
                                import_type: ImportType::Rust,
                            });
                        }
                    }
                }
                // `use_declaration` contains no definitions, calls, macro
                // invocations, or `type_identifier`s, and its paths are the
                // import itself rather than inline uses.
                descend = false;
            } else if k == ids.type_identifier {
                let range = node.byte_range();
                if !seen_tag_defs.contains(&(range.start, range.end)) {
                    push_ref(&mut refs, node, source, RefKind::Type);
                }
                descend = false;
            } else if k == ids.identifier || k == ids.field_identifier {
                descend = false;
            } else if k == ids.call_expression {
                if let Some(fn_node) = node.child_by_field_id(ids.f_function) {
                    let fk = fn_node.kind_id();
                    if fk == ids.identifier {
                        push_ref(&mut refs, fn_node, source, RefKind::Call);
                    } else if fk == ids.field_expression {
                        if let Some(field) = fn_node.child_by_field_id(ids.f_field) {
                            if field.kind_id() == ids.field_identifier {
                                push_ref(&mut refs, field, source, RefKind::Call);
                            }
                        }
                    } else if fk == ids.scoped_identifier {
                        if let Some(name) = fn_node.child_by_field_id(ids.f_name) {
                            if name.kind_id() == ids.identifier {
                                push_ref(&mut refs, name, source, RefKind::Call);
                            }
                        }
                    } else if fk == ids.generic_function {
                        if let Some(inner) = fn_node.child_by_field_id(ids.f_function) {
                            let ik = inner.kind_id();
                            if ik == ids.identifier {
                                push_ref(&mut refs, inner, source, RefKind::Call);
                            } else if ik == ids.scoped_identifier {
                                if let Some(name) = inner.child_by_field_id(ids.f_name) {
                                    if name.kind_id() == ids.identifier {
                                        push_ref(&mut refs, name, source, RefKind::Call);
                                    }
                                }
                            }
                        }
                    }
                }
            } else if k == ids.macro_invocation {
                if let Some(mac) = node.child_by_field_id(ids.f_macro) {
                    if mac.kind_id() == ids.identifier {
                        push_ref(&mut refs, mac, source, RefKind::Call);
                    }
                }
                if let Some(bodies) = macro_bodies.as_deref_mut() {
                    let count = node.named_child_count() as u32;
                    for i in 0..count {
                        if let Some(ch) = node.named_child(i) {
                            if ch.kind_id() == ids.token_tree {
                                let range = ch.byte_range();
                                let text = &source[range.clone()];
                                if text.starts_with('{') && text.ends_with('}') {
                                    let inner = &text[1..text.len() - 1];
                                    if [
                                        "fn ", "struct ", "enum ", "trait ", "impl ", "type ",
                                        "const ", "static ", "mod ",
                                    ]
                                    .iter()
                                    .any(|kw| inner.contains(kw))
                                    {
                                        bodies.push(MacroBody {
                                            range,
                                            row_offset: ch.start_position().row as u32,
                                        });
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            } else if k == ids.function_item {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let range = name_node.byte_range();
                    if let Some(name) = source.get(range.clone()) {
                        if !name.is_empty() {
                            if name_node.kind_id() == ids.identifier {
                                seen_tag_defs.insert((range.start, range.end));
                            }
                            let start = name_node.start_position();
                            let symbol_type = if parent_kind == ids.declaration_list {
                                SymbolType::Method
                            } else {
                                SymbolType::Function
                            };
                            symbols.push(Symbol {
                                name: name.to_string(),
                                symbol_type,
                                line: start.row,
                                column: start.column,
                                is_definition: true,
                                container: None,
                                span: Some(decl_span(node, name_node)),
                            });
                        }
                    }
                }
            } else if k == ids.struct_item
                || k == ids.enum_item
                || k == ids.union_item
                || k == ids.type_item
                || k == ids.trait_item
            {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let is_ty = name_node.kind_id() == ids.type_identifier;
                    // `union_item` is only in TAGS_QUERY (requires `type_identifier`).
                    if is_ty || k != ids.union_item {
                        let range = name_node.byte_range();
                        if let Some(name) = source.get(range.clone()) {
                            if !name.is_empty() {
                                if is_ty {
                                    seen_tag_defs.insert((range.start, range.end));
                                }
                                let start = name_node.start_position();
                                let symbol_type = if k == ids.struct_item || k == ids.union_item {
                                    SymbolType::Struct
                                } else if k == ids.enum_item {
                                    SymbolType::Enum
                                } else if k == ids.type_item {
                                    SymbolType::Type
                                } else {
                                    SymbolType::Trait
                                };
                                symbols.push(Symbol {
                                    name: name.to_string(),
                                    symbol_type,
                                    line: start.row,
                                    column: start.column,
                                    is_definition: true,
                                    container: None,
                                    span: Some(decl_span(node, name_node)),
                                });
                            }
                        }
                    }
                }
            } else if k == ids.mod_item {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let range = name_node.byte_range();
                    if let Some(name) = source.get(range.clone()) {
                        if let Some(imps) = imports.as_deref_mut() {
                            imps.push(ImportStatement {
                                path: name.to_string(),
                                line: node.start_position().row,
                                import_type: ImportType::Rust,
                            });
                        }
                        if !name.is_empty() && name_node.kind_id() == ids.identifier {
                            seen_tag_defs.insert((range.start, range.end));
                            let start = name_node.start_position();
                            symbols.push(Symbol {
                                name: name.to_string(),
                                symbol_type: SymbolType::Module,
                                line: start.row,
                                column: start.column,
                                is_definition: true,
                                container: None,
                                span: Some(decl_span(node, name_node)),
                            });
                        }
                    }
                }
            } else if k == ids.macro_definition {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    if name_node.kind_id() == ids.identifier {
                        let range = name_node.byte_range();
                        if let Some(name) = source.get(range.clone()) {
                            if !name.is_empty() {
                                seen_tag_defs.insert((range.start, range.end));
                                let start = name_node.start_position();
                                symbols.push(Symbol {
                                    name: name.to_string(),
                                    symbol_type: SymbolType::Macro,
                                    line: start.row,
                                    column: start.column,
                                    is_definition: true,
                                    container: None,
                                    span: Some(decl_span(node, name_node)),
                                });
                            }
                        }
                    }
                }
            } else if k == ids.impl_item {
                if let Some(type_node) = node.child_by_field_id(ids.f_type) {
                    let name = &source[type_node.byte_range()];
                    let start = type_node.start_position();
                    // Multi-line generic impl targets had `span = None` in `scope::assign`
                    // because `end_column` stayed on `start.row`; single-line targets
                    // resolve to `impl_item`. Keep exact `decl_span` when single-line.
                    let span = if type_node.end_position().row == start.row {
                        Some(decl_span(node, type_node))
                    } else {
                        None
                    };
                    walker_only.push(Symbol {
                        name: name.to_string(),
                        symbol_type: SymbolType::Class,
                        line: start.row,
                        column: start.column,
                        is_definition: true,
                        container: None,
                        span,
                    });
                }
            } else if k == ids.function_signature_item {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let name = &source[name_node.byte_range()];
                    let start = name_node.start_position();
                    walker_only.push(Symbol {
                        name: name.to_string(),
                        symbol_type: SymbolType::Method,
                        line: start.row,
                        column: start.column,
                        is_definition: true,
                        container: None,
                        span: Some(decl_span(node, name_node)),
                    });
                }
            } else if k == ids.const_item || k == ids.static_item {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let name = &source[name_node.byte_range()];
                    let start = name_node.start_position();
                    walker_only.push(Symbol {
                        name: name.to_string(),
                        symbol_type: SymbolType::Constant,
                        line: start.row,
                        column: start.column,
                        is_definition: true,
                        container: None,
                        span: Some(decl_span(node, name_node)),
                    });
                }
            } else if (k == ids.scoped_identifier || k == ids.scoped_type_identifier)
                && imports.is_some()
                && parent_kind != ids.scoped_identifier
                && parent_kind != ids.scoped_type_identifier
            {
                let path = &source[node.byte_range()];
                if (path.starts_with("crate::")
                    || path.starts_with("super::")
                    || path.starts_with("self::"))
                    && !path.contains(char::is_whitespace)
                    && inline_imports_seen.insert(path)
                {
                    if let Some(imps) = imports.as_deref_mut() {
                        imps.push(ImportStatement {
                            path: path.to_string(),
                            line: node.start_position().row,
                            import_type: ImportType::Rust,
                        });
                    }
                }
            }
        }

        if descend {
            let k = node.kind_id();
            if cursor.goto_first_child() {
                kind_stack.push(k);
                continue;
            }
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                // Done walking; merge walker-only definitions, sort, link scopes.
                if !walker_only.is_empty() {
                    let mut seen: FxHashSet<(usize, String)> =
                        symbols.iter().map(|s| (s.line, s.name.clone())).collect();
                    for s in walker_only {
                        if seen.insert((s.line, s.name.clone())) {
                            symbols.push(s);
                        }
                    }
                }
                if !symbols.is_sorted_by_key(|s| s.line) {
                    symbols.sort_by_key(|s| s.line);
                }
                super::scope::link(&mut symbols);
                if !refs.is_sorted_by_key(|r| (r.line, r.column)) {
                    refs.sort_by_key(|r| (r.line, r.column));
                }
                return (symbols, refs);
            }
            kind_stack.pop();
        }
    }
}

/// Fast Rust import-only extraction (used by `SymbolExtractor::extract_imports`).
pub(super) fn extract_rust_imports_fast(
    root: Node,
    source: &str,
    imports: &mut Vec<ImportStatement>,
) {
    let ids = rust_ids();
    let mut inline_seen: FxHashSet<&str> = FxHashSet::default();
    let mut kind_stack: Vec<u16> = Vec::with_capacity(32);
    let mut cursor = root.walk();

    loop {
        let node = cursor.node();
        let mut descend = node.is_named();
        if descend {
            let k = node.kind_id();
            let parent_kind = kind_stack.last().copied().unwrap_or(0);
            if k == ids.use_declaration {
                if let Some(path_node) = node.child_by_field_id(ids.f_argument) {
                    let path = &source[path_node.byte_range()];
                    imports.push(ImportStatement {
                        path: path.to_string(),
                        line: node.start_position().row,
                        import_type: ImportType::Rust,
                    });
                } else {
                    let text = &source[node.byte_range()];
                    let path = text.trim_start_matches("use").trim_end_matches(';').trim();
                    if !path.is_empty() {
                        imports.push(ImportStatement {
                            path: path.to_string(),
                            line: node.start_position().row,
                            import_type: ImportType::Rust,
                        });
                    }
                }
                descend = false;
            } else if k == ids.mod_item {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let name = &source[name_node.byte_range()];
                    imports.push(ImportStatement {
                        path: name.to_string(),
                        line: node.start_position().row,
                        import_type: ImportType::Rust,
                    });
                }
            } else if (k == ids.scoped_identifier || k == ids.scoped_type_identifier)
                && parent_kind != ids.scoped_identifier
                && parent_kind != ids.scoped_type_identifier
            {
                let path = &source[node.byte_range()];
                if (path.starts_with("crate::")
                    || path.starts_with("super::")
                    || path.starts_with("self::"))
                    && !path.contains(char::is_whitespace)
                    && inline_seen.insert(path)
                {
                    imports.push(ImportStatement {
                        path: path.to_string(),
                        line: node.start_position().row,
                        import_type: ImportType::Rust,
                    });
                }
            } else if k == ids.identifier || k == ids.type_identifier || k == ids.field_identifier {
                descend = false;
            }
        }
        if descend {
            let k = node.kind_id();
            if cursor.goto_first_child() {
                kind_stack.push(k);
                continue;
            }
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
            kind_stack.pop();
        }
    }
}

// ============================================================================
// Python single-pass extractor
// ============================================================================

struct PyIds {
    module: u16,
    expression_statement: u16,
    assignment: u16,
    augmented_assignment: u16,
    class_definition: u16,
    function_definition: u16,
    decorated_definition: u16,
    identifier: u16,
    attribute: u16,
    call: u16,
    decorator: u16,
    argument_list: u16,
    keyword_argument: u16,
    comparison_operator: u16,
    return_statement: u16,
    tuple: u16,
    list: u16,
    set: u16,
    pair: u16,
    boolean_operator: u16,
    conditional_expression: u16,
    binary_operator: u16,
    subscript: u16,
    except_clause: u16,
    as_pattern: u16,
    as_pattern_target: u16,
    raise_statement: u16,
    ty: u16,
    generic_type: u16,
    // Scopes & binding targets
    lambda: u16,
    list_comprehension: u16,
    set_comprehension: u16,
    dictionary_comprehension: u16,
    generator_expression: u16,
    for_statement: u16,
    for_in_clause: u16,
    named_expression: u16,
    global_statement: u16,
    nonlocal_statement: u16,
    default_parameter: u16,
    typed_default_parameter: u16,
    typed_parameter: u16,
    list_splat_pattern: u16,
    dictionary_splat_pattern: u16,
    pattern_list: u16,
    tuple_pattern: u16,
    list_pattern: u16,
    parenthesized_expression: u16,
    // Imports
    import_statement: u16,
    import_from_statement: u16,
    aliased_import: u16,
    // Fields
    f_name: u16,
    f_name_nz: NonZeroU16,
    f_left: u16,
    f_right: u16,
    f_function: u16,
    f_attribute: u16,
    f_object: u16,
    f_superclasses: u16,
    f_value: u16,
    f_subscript: u16,
    f_parameters: u16,
    f_alias: u16,
    f_module_name: u16,
}

fn py_ids() -> &'static PyIds {
    static IDS: OnceLock<PyIds> = OnceLock::new();
    IDS.get_or_init(|| {
        let lang: Language = tree_sitter_python::LANGUAGE.into();
        let f_name = field_id(&lang, "name");
        PyIds {
            module: kind_id(&lang, "module"),
            expression_statement: kind_id(&lang, "expression_statement"),
            assignment: kind_id(&lang, "assignment"),
            augmented_assignment: kind_id(&lang, "augmented_assignment"),
            class_definition: kind_id(&lang, "class_definition"),
            function_definition: kind_id(&lang, "function_definition"),
            decorated_definition: kind_id(&lang, "decorated_definition"),
            identifier: kind_id(&lang, "identifier"),
            attribute: kind_id(&lang, "attribute"),
            call: kind_id(&lang, "call"),
            decorator: kind_id(&lang, "decorator"),
            argument_list: kind_id(&lang, "argument_list"),
            keyword_argument: kind_id(&lang, "keyword_argument"),
            comparison_operator: kind_id(&lang, "comparison_operator"),
            return_statement: kind_id(&lang, "return_statement"),
            tuple: kind_id(&lang, "tuple"),
            list: kind_id(&lang, "list"),
            set: kind_id(&lang, "set"),
            pair: kind_id(&lang, "pair"),
            boolean_operator: kind_id(&lang, "boolean_operator"),
            conditional_expression: kind_id(&lang, "conditional_expression"),
            binary_operator: kind_id(&lang, "binary_operator"),
            subscript: kind_id(&lang, "subscript"),
            except_clause: kind_id(&lang, "except_clause"),
            as_pattern: kind_id(&lang, "as_pattern"),
            as_pattern_target: kind_id(&lang, "as_pattern_target"),
            raise_statement: kind_id(&lang, "raise_statement"),
            ty: kind_id(&lang, "type"),
            generic_type: kind_id(&lang, "generic_type"),
            lambda: kind_id(&lang, "lambda"),
            list_comprehension: kind_id(&lang, "list_comprehension"),
            set_comprehension: kind_id(&lang, "set_comprehension"),
            dictionary_comprehension: kind_id(&lang, "dictionary_comprehension"),
            generator_expression: kind_id(&lang, "generator_expression"),
            for_statement: kind_id(&lang, "for_statement"),
            for_in_clause: kind_id(&lang, "for_in_clause"),
            named_expression: kind_id(&lang, "named_expression"),
            global_statement: kind_id(&lang, "global_statement"),
            nonlocal_statement: kind_id(&lang, "nonlocal_statement"),
            default_parameter: kind_id(&lang, "default_parameter"),
            typed_default_parameter: kind_id(&lang, "typed_default_parameter"),
            typed_parameter: kind_id(&lang, "typed_parameter"),
            list_splat_pattern: kind_id(&lang, "list_splat_pattern"),
            dictionary_splat_pattern: kind_id(&lang, "dictionary_splat_pattern"),
            pattern_list: kind_id(&lang, "pattern_list"),
            tuple_pattern: kind_id(&lang, "tuple_pattern"),
            list_pattern: kind_id(&lang, "list_pattern"),
            parenthesized_expression: kind_id(&lang, "parenthesized_expression"),
            import_statement: kind_id(&lang, "import_statement"),
            import_from_statement: kind_id(&lang, "import_from_statement"),
            aliased_import: kind_id(&lang, "aliased_import"),
            f_name,
            f_name_nz: NonZeroU16::new(f_name).expect("Python name field exists"),
            f_left: field_id(&lang, "left"),
            f_right: field_id(&lang, "right"),
            f_function: field_id(&lang, "function"),
            f_attribute: field_id(&lang, "attribute"),
            f_object: field_id(&lang, "object"),
            f_superclasses: field_id(&lang, "superclasses"),
            f_value: field_id(&lang, "value"),
            f_subscript: field_id(&lang, "subscript"),
            f_parameters: field_id(&lang, "parameters"),
            f_alias: field_id(&lang, "alias"),
            f_module_name: field_id(&lang, "module_name"),
        }
    })
}

struct PyFrame<'a> {
    node: Node<'a>,
    kind: u16,
    field: u16,
    named_children_seen: u32,
}

struct PyScope<'a> {
    parent: Option<usize>,
    bound: FxHashSet<&'a str>,
    declared_outer: FxHashSet<&'a str>,
}

/// Active binding scopes at each nesting depth. Matches `python_locals::bound_names`:
/// a `function_definition` or `lambda` starts a fresh binding set; `class_definition`
/// blocks outer scopes; a comprehension binds into itself AND any enclosing active
/// scopes (because `bound_names` descends into comprehensions).
struct BindingStack {
    /// Flattened scope indices across frames.
    scopes: Vec<usize>,
    /// Start offset in `scopes` for each pushed frame.
    starts: Vec<usize>,
}

impl BindingStack {
    fn new() -> Self {
        Self {
            scopes: Vec::with_capacity(8),
            starts: Vec::with_capacity(8),
        }
    }

    fn current(&self) -> &[usize] {
        match self.starts.last() {
            Some(&start) => &self.scopes[start..],
            None => &[],
        }
    }

    /// Push a fresh scope (function_definition / lambda).
    fn push_isolated(&mut self, scope_idx: usize) {
        self.starts.push(self.scopes.len());
        self.scopes.push(scope_idx);
    }

    /// Push an empty frame (class_definition blocks bindings from reaching outer function).
    fn push_blocked(&mut self) {
        self.starts.push(self.scopes.len());
    }

    /// Push a comprehension scope, inheriting the current frame's scopes too.
    fn push_comprehension(&mut self, scope_idx: usize) {
        let prev_start = self.starts.last().copied().unwrap_or(self.scopes.len());
        let new_start = self.scopes.len();
        self.starts.push(new_start);
        for i in prev_start..new_start {
            let s = self.scopes[i];
            self.scopes.push(s);
        }
        self.scopes.push(scope_idx);
    }

    fn pop(&mut self) {
        if let Some(start) = self.starts.pop() {
            self.scopes.truncate(start);
        }
    }
}

fn py_target_names<'a>(
    node: Node<'a>,
    source: &'a str,
    ids: &PyIds,
    scopes: &mut [PyScope<'a>],
    active: &[usize],
) {
    let k = node.kind_id();
    if k == ids.identifier {
        if let Some(t) = source.get(node.byte_range()) {
            for &s in active {
                scopes[s].bound.insert(t);
            }
        }
    } else if k == ids.pattern_list
        || k == ids.tuple_pattern
        || k == ids.list_pattern
        || k == ids.list_splat_pattern
        || k == ids.tuple
        || k == ids.list
        || k == ids.parenthesized_expression
        || k == ids.as_pattern_target
    {
        let mut c = node.walk();
        for ch in node.named_children(&mut c) {
            py_target_names(ch, source, ids, scopes, active);
        }
    }
}

fn py_parameter_names<'a>(
    params: Node<'a>,
    source: &'a str,
    ids: &PyIds,
    scopes: &mut [PyScope<'a>],
    scope_idx: usize,
) {
    let active = [scope_idx];
    let mut c = params.walk();
    for p in params.named_children(&mut c) {
        let pk = p.kind_id();
        let name = if pk == ids.identifier {
            Some(p)
        } else if pk == ids.default_parameter || pk == ids.typed_default_parameter {
            p.child_by_field_id(ids.f_name)
        } else if pk == ids.typed_parameter
            || pk == ids.list_splat_pattern
            || pk == ids.dictionary_splat_pattern
        {
            let mut c2 = p.walk();
            let first = p.named_children(&mut c2).find(|n| {
                let nk = n.kind_id();
                nk == ids.identifier
                    || nk == ids.list_splat_pattern
                    || nk == ids.dictionary_splat_pattern
            });
            first.map(|n| {
                if n.kind_id() == ids.identifier {
                    n
                } else {
                    n.named_child(0).unwrap_or(n)
                }
            })
        } else {
            None
        };
        if let Some(n) = name {
            py_target_names(n, source, ids, scopes, &active);
        }
    }
}

#[inline]
fn py_is_assignment_target(path: &[PyFrame], i: usize, ids: &PyIds) -> bool {
    let mut cur_field = path[i].field;
    for frame in path[..i].iter().rev() {
        let k = frame.kind;
        if k == ids.pattern_list
            || k == ids.tuple_pattern
            || k == ids.list_pattern
            || k == ids.tuple
            || k == ids.list
        {
            cur_field = frame.field;
        } else if k == ids.assignment
            || k == ids.augmented_assignment
            || k == ids.for_statement
            || k == ids.for_in_clause
        {
            return cur_field == ids.f_left;
        } else {
            return false;
        }
    }
    false
}

/// Climb through enclosing `decorated_definition` wrappers (matching `scope::declaration_of`).
#[inline]
fn py_decl_span(path: &[PyFrame], def_node: Node, name_node: Node, ids: &PyIds) -> Span {
    let mut decl = if def_node.child_count() <= MAX_DECL_CHILDREN {
        def_node
    } else {
        name_node
    };
    for frame in path.iter().rev() {
        if frame.kind == ids.decorated_definition {
            decl = frame.node;
        } else {
            break;
        }
    }
    span_of(decl)
}

fn parse_python_import_text(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("from ") {
        let module = rest.split_whitespace().next()?;
        Some(module.to_string())
    } else if let Some(rest) = text.strip_prefix("import ") {
        let module = rest.trim().split([',', ' ']).next()?;
        Some(module.to_string())
    } else {
        None
    }
}

fn push_python_import(node: Node, source: &str, ids: &PyIds, imports: &mut Vec<ImportStatement>) {
    let k = node.kind_id();
    let line = node.start_position().row;
    if k == ids.import_statement {
        let mut import_cursor = node.walk();
        let mut found = false;
        for part in node.children_by_field_id(ids.f_name_nz, &mut import_cursor) {
            let module_node = if part.kind_id() == ids.aliased_import {
                part.child_by_field_id(ids.f_name)
            } else {
                Some(part)
            };
            if let Some(module_node) = module_node {
                found = true;
                imports.push(ImportStatement {
                    path: source[module_node.byte_range()].to_string(),
                    line,
                    import_type: ImportType::Python,
                });
            }
        }
        if !found {
            let text = &source[node.byte_range()];
            if let Some(path) = parse_python_import_text(text) {
                imports.push(ImportStatement {
                    path,
                    line,
                    import_type: ImportType::Python,
                });
            }
        }
    } else if k == ids.import_from_statement {
        if let Some(module_node) = node.child_by_field_id(ids.f_module_name) {
            let module = &source[module_node.byte_range()];
            let mut names = Vec::new();
            let mut name_cursor = node.walk();
            for part in node.children_by_field_id(ids.f_name_nz, &mut name_cursor) {
                let name_node = if part.kind_id() == ids.aliased_import {
                    part.child_by_field_id(ids.f_name)
                } else {
                    Some(part)
                };
                if let Some(n) = name_node {
                    names.push(&source[n.byte_range()]);
                }
            }
            let sep = if module.ends_with('.') { "" } else { "." };
            if names.is_empty() {
                imports.push(ImportStatement {
                    path: module.to_string(),
                    line,
                    import_type: ImportType::Python,
                });
            } else {
                for n in names {
                    imports.push(ImportStatement {
                        path: format!("{module}{sep}{n}"),
                        line,
                        import_type: ImportType::Python,
                    });
                }
            }
        } else {
            let text = &source[node.byte_range()];
            if let Some(path) = parse_python_import_text(text) {
                imports.push(ImportStatement {
                    path,
                    line,
                    import_type: ImportType::Python,
                });
            }
        }
    }
}

/// Extract Python definitions (with spans & containers), local-filtered
/// references, and optional imports in a single `TreeCursor` walk.
pub(super) fn extract_python(
    root: Node,
    source: &str,
    mut imports: Option<&mut Vec<ImportStatement>>,
) -> (Vec<Symbol>, Vec<SymbolRef>) {
    let ids = py_ids();
    let mut symbols: Vec<Symbol> = Vec::new();
    // (reference, enclosing scope for local-variable filtering — None for attributes)
    let mut raw_refs: Vec<(SymbolRef, Option<usize>)> = Vec::new();
    let mut scopes: Vec<PyScope<'_>> = Vec::new();
    let mut open_scopes: Vec<(usize, usize)> = Vec::new(); // (scope_idx, path depth)
    let mut binding_stack = BindingStack::new();
    // Depths at which we pushed onto `binding_stack`
    let mut binding_depths: Vec<usize> = Vec::with_capacity(16);
    let mut path: Vec<PyFrame<'_>> = Vec::with_capacity(32);

    let mut cursor = root.walk();

    loop {
        let node = cursor.node();
        let depth = path.len();
        while open_scopes.last().is_some_and(|&(_, d)| d >= depth) {
            open_scopes.pop();
        }
        while binding_depths.last().is_some_and(|&d| d >= depth) {
            binding_depths.pop();
            binding_stack.pop();
        }

        let mut descend = node.is_named();
        if descend {
            let k = node.kind_id();
            let field = cursor.field_id().map_or(0, NonZeroU16::get);
            let named_idx = if let Some(parent) = path.last_mut() {
                let idx = parent.named_children_seen;
                parent.named_children_seen += 1;
                idx
            } else {
                0
            };

            if k == ids.identifier {
                descend = false;
                if let Some(parent) = path.last() {
                    let pk = parent.kind;
                    let gp = if path.len() >= 2 {
                        Some(&path[path.len() - 2])
                    } else {
                        None
                    };
                    let mut ref_kind: Option<(RefKind, bool)> = None; // (kind, is_attr)
                    if pk == ids.call {
                        if field == ids.f_function {
                            ref_kind = Some((RefKind::Call, false));
                        }
                    } else if pk == ids.decorator {
                        ref_kind = Some((RefKind::Call, false));
                    } else if pk == ids.attribute {
                        if field == ids.f_attribute {
                            if !py_is_assignment_target(&path, path.len() - 1, ids) {
                                let kind = if gp.is_some_and(|g| {
                                    (g.kind == ids.call && parent.field == ids.f_function)
                                        || g.kind == ids.decorator
                                }) {
                                    RefKind::Call
                                } else {
                                    RefKind::Attribute
                                };
                                ref_kind = Some((kind, true));
                            }
                        } else if field == ids.f_object {
                            if gp.is_some_and(|g| g.kind == ids.decorator) {
                                ref_kind = Some((RefKind::Call, false));
                            } else if source
                                .get(node.byte_range())
                                .and_then(|s| s.as_bytes().first())
                                .is_some_and(u8::is_ascii_uppercase)
                            {
                                ref_kind = Some((RefKind::Type, false));
                            }
                        }
                    } else if pk == ids.argument_list {
                        let is_super = gp.is_some_and(|g| {
                            g.kind == ids.class_definition && parent.field == ids.f_superclasses
                        });
                        ref_kind = Some((
                            if is_super {
                                RefKind::Type
                            } else {
                                RefKind::Value
                            },
                            false,
                        ));
                    } else if pk == ids.ty
                        || pk == ids.generic_type
                        || pk == ids.binary_operator
                        || pk == ids.except_clause
                        || pk == ids.raise_statement
                    {
                        ref_kind = Some((RefKind::Type, false));
                    } else if pk == ids.subscript {
                        if field == ids.f_value || field == ids.f_subscript {
                            ref_kind = Some((RefKind::Type, false));
                        }
                    } else if pk == ids.as_pattern {
                        if named_idx == 0 && gp.is_some_and(|g| g.kind == ids.except_clause) {
                            ref_kind = Some((RefKind::Type, false));
                        }
                    } else if pk == ids.keyword_argument || pk == ids.pair {
                        if field == ids.f_value {
                            ref_kind = Some((RefKind::Value, false));
                        }
                    } else if pk == ids.assignment {
                        if field == ids.f_right {
                            ref_kind = Some((RefKind::Value, false));
                        }
                    } else if pk == ids.comparison_operator
                        || pk == ids.return_statement
                        || pk == ids.tuple
                        || pk == ids.list
                        || pk == ids.set
                        || pk == ids.boolean_operator
                        || pk == ids.conditional_expression
                    {
                        ref_kind = Some((RefKind::Value, false));
                    }

                    if let Some((kind, is_attr)) = ref_kind {
                        if let Some(name) = source.get(node.byte_range()) {
                            if !name.is_empty() {
                                let start = node.start_position();
                                let enclosing = if is_attr {
                                    None
                                } else {
                                    open_scopes.last().map(|&(idx, _)| idx)
                                };
                                raw_refs.push((
                                    SymbolRef {
                                        name: name.to_string(),
                                        line: start.row as u32,
                                        column: start.column as u32,
                                        kind,
                                    },
                                    enclosing,
                                ));
                            }
                        }
                    }
                }
            } else if k == ids.import_statement || k == ids.import_from_statement {
                if let Some(imps) = imports.as_deref_mut() {
                    push_python_import(node, source, ids, imps);
                }
                descend = false;
            } else if k == ids.function_definition {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let name = &source[name_node.byte_range()];
                    if !name.is_empty() {
                        let start = name_node.start_position();
                        symbols.push(Symbol {
                            name: name.to_string(),
                            symbol_type: SymbolType::Function,
                            line: start.row,
                            column: start.column,
                            is_definition: true,
                            container: None,
                            span: Some(py_decl_span(&path, node, name_node, ids)),
                        });
                    }
                }
                let scope_idx = scopes.len();
                scopes.push(PyScope {
                    parent: open_scopes.last().map(|&(i, _)| i),
                    bound: FxHashSet::default(),
                    declared_outer: FxHashSet::default(),
                });
                if let Some(params) = node.child_by_field_id(ids.f_parameters) {
                    py_parameter_names(params, source, ids, &mut scopes, scope_idx);
                }
                open_scopes.push((scope_idx, depth));
                binding_stack.push_isolated(scope_idx);
                binding_depths.push(depth);
            } else if k == ids.class_definition {
                if let Some(name_node) = node.child_by_field_id(ids.f_name) {
                    let name = &source[name_node.byte_range()];
                    if !name.is_empty() {
                        let start = name_node.start_position();
                        symbols.push(Symbol {
                            name: name.to_string(),
                            symbol_type: SymbolType::Class,
                            line: start.row,
                            column: start.column,
                            is_definition: true,
                            container: None,
                            span: Some(py_decl_span(&path, node, name_node, ids)),
                        });
                    }
                }
                binding_stack.push_blocked();
                binding_depths.push(depth);
            } else if k == ids.lambda {
                let scope_idx = scopes.len();
                scopes.push(PyScope {
                    parent: open_scopes.last().map(|&(i, _)| i),
                    bound: FxHashSet::default(),
                    declared_outer: FxHashSet::default(),
                });
                if let Some(params) = node.child_by_field_id(ids.f_parameters) {
                    py_parameter_names(params, source, ids, &mut scopes, scope_idx);
                }
                open_scopes.push((scope_idx, depth));
                binding_stack.push_isolated(scope_idx);
                binding_depths.push(depth);
            } else if k == ids.list_comprehension
                || k == ids.set_comprehension
                || k == ids.dictionary_comprehension
                || k == ids.generator_expression
            {
                let scope_idx = scopes.len();
                scopes.push(PyScope {
                    parent: open_scopes.last().map(|&(i, _)| i),
                    bound: FxHashSet::default(),
                    declared_outer: FxHashSet::default(),
                });
                open_scopes.push((scope_idx, depth));
                binding_stack.push_comprehension(scope_idx);
                binding_depths.push(depth);
            } else if k == ids.assignment {
                // Top-level constant definition:
                // `(module (expression_statement (assignment left: (identifier) @name)))`
                if depth == 2
                    && path[0].kind == ids.module
                    && path[1].kind == ids.expression_statement
                {
                    if let Some(left) = node.child_by_field_id(ids.f_left) {
                        if left.kind_id() == ids.identifier {
                            let name = &source[left.byte_range()];
                            if !name.is_empty() {
                                let start = left.start_position();
                                let span = if node.child_count() <= MAX_DECL_CHILDREN {
                                    span_of(path[1].node)
                                } else {
                                    span_of(left)
                                };
                                symbols.push(Symbol {
                                    name: name.to_string(),
                                    symbol_type: SymbolType::Constant,
                                    line: start.row,
                                    column: start.column,
                                    is_definition: true,
                                    container: None,
                                    span: Some(span),
                                });
                            }
                        }
                    }
                }
                let active = binding_stack.current();
                if !active.is_empty() {
                    if let Some(left) = node.child_by_field_id(ids.f_left) {
                        py_target_names(left, source, ids, &mut scopes, active);
                    }
                }
            } else if k == ids.augmented_assignment
                || k == ids.for_statement
                || k == ids.for_in_clause
            {
                let active = binding_stack.current();
                if !active.is_empty() {
                    if let Some(left) = node.child_by_field_id(ids.f_left) {
                        py_target_names(left, source, ids, &mut scopes, active);
                    }
                }
            } else if k == ids.named_expression {
                let active = binding_stack.current();
                if !active.is_empty() {
                    if let Some(name) = node.child_by_field_id(ids.f_name) {
                        py_target_names(name, source, ids, &mut scopes, active);
                    }
                }
            } else if k == ids.as_pattern {
                let active = binding_stack.current();
                if !active.is_empty() {
                    if let Some(alias) = node.child_by_field_id(ids.f_alias) {
                        py_target_names(alias, source, ids, &mut scopes, active);
                    }
                }
            } else if k == ids.global_statement || k == ids.nonlocal_statement {
                let active = binding_stack.current();
                if !active.is_empty() {
                    let mut c2 = node.walk();
                    for id_node in node.named_children(&mut c2) {
                        if let Some(t) = source.get(id_node.byte_range()) {
                            for &s in active {
                                scopes[s].declared_outer.insert(t);
                            }
                        }
                    }
                }
                descend = false;
            }

            if descend && cursor.goto_first_child() {
                path.push(PyFrame {
                    node,
                    kind: k,
                    field,
                    named_children_seen: 0,
                });
                continue;
            }
        }

        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                // Filter out references shadowed by local variables.
                let mut refs = Vec::with_capacity(raw_refs.len());
                for (r, enclosing) in raw_refs {
                    let mut is_local = false;
                    let mut at = enclosing;
                    while let Some(i) = at {
                        let scope = &scopes[i];
                        if scope.bound.contains(r.name.as_str())
                            && !scope.declared_outer.contains(r.name.as_str())
                        {
                            is_local = true;
                            break;
                        }
                        at = scope.parent;
                    }
                    if !is_local {
                        refs.push(r);
                    }
                }
                if !symbols.is_sorted_by_key(|s| s.line) {
                    symbols.sort_by_key(|s| s.line);
                }
                super::scope::link(&mut symbols);
                if !refs.is_sorted_by_key(|r| (r.line, r.column)) {
                    refs.sort_by_key(|r| (r.line, r.column));
                }
                return (symbols, refs);
            }
            path.pop();
        }
    }
}

/// Fast Python import-only extraction (used by `SymbolExtractor::extract_imports`).
pub(super) fn extract_python_imports_fast(
    root: Node,
    source: &str,
    imports: &mut Vec<ImportStatement>,
) {
    let ids = py_ids();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        let mut descend = node.is_named();
        if descend {
            let k = node.kind_id();
            if k == ids.import_statement || k == ids.import_from_statement {
                push_python_import(node, source, ids, imports);
                descend = false;
            } else if k == ids.identifier {
                descend = false;
            }
        }
        if descend && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}
