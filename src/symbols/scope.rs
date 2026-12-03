//! Where each definition's declaration starts and ends, and which
//! definitions it sits inside.
//!
//! Every language works the same way: a definition's name node is climbed
//! to the declaration that names it (`name`, `declarator`, ... fields), and
//! one definition contains another when its declaration's span does. So a
//! method's container is its class, a nested function's the function
//! around it, and a Rust method's the `impl` block's type. Editors want
//! both: the container for a workspace symbol list, the span for an
//! outline (`range` against the name's `selectionRange`).

use super::extractor::{Span, Symbol, SymbolType};
use tree_sitter::{Node, Point};

/// Fields through which a name (or a declarator holding it) belongs to
/// its declaration. `property` is a JavaScript class field's name.
const NAME_FIELDS: [&str; 5] = ["name", "declarator", "left", "pattern", "property"];

/// Climbing stops at a node with more children than this: a declaration
/// has a few, while a file, class body or block can have thousands, and
/// asking those for a field walks every child.
const MAX_DECL_CHILDREN: u32 = 48;

/// Fill in each symbol's [`Span`] from the tree it was found in, then its
/// container (see [`link`]). `symbols` are positions in `root`'s source.
pub(super) fn assign(root: Node, source: &str, symbols: &mut [Symbol]) {
    for s in symbols.iter_mut() {
        if s.symbol_type == SymbolType::FileName {
            continue;
        }
        let start = Point::new(s.line, s.column);
        let end = Point::new(s.line, s.column + s.name.len());
        let Some(name) = root.named_descendant_for_point_range(start, end) else {
            continue;
        };
        let decl = declaration_of(name);
        // TypeScript's tags call a namespace a class.
        if s.symbol_type == SymbolType::Class && matches!(decl.kind(), "internal_module" | "module")
        {
            s.symbol_type = SymbolType::Module;
        }
        let (a, b) = (decl.start_position(), decl.end_position());
        s.span = Some(Span {
            start_line: a.row,
            start_column: a.column,
            end_line: b.row,
            end_column: b.column,
        });
        if s.container.is_none() {
            s.container = outside_container(name, decl, source);
        }
    }
    link(symbols);
}

/// Set each symbol's container from the spans (and call a function
/// directly inside a class a method): the definitions whose
/// declarations enclose its own, outermost first, joined with `.`. A
/// symbol inside none keeps the container it has (a Go method's receiver,
/// a C++ `Type::method`'s qualifier).
pub(super) fn link(symbols: &mut [Symbol]) {
    let (order, parent) = nesting(symbols);
    for i in order {
        if let Some(p) = parent[i] {
            // Python's and PHP's tags call a function in a class a function.
            if symbols[i].symbol_type == SymbolType::Function
                && matches!(
                    symbols[p].symbol_type,
                    SymbolType::Class
                        | SymbolType::Struct
                        | SymbolType::Interface
                        | SymbolType::Trait
                )
            {
                symbols[i].symbol_type = SymbolType::Method;
            }
            let segment = segment(&symbols[p].name);
            symbols[i].container = Some(match &symbols[p].container {
                Some(outer) => format!("{outer}.{segment}"),
                None => segment.to_string(),
            });
        }
    }
}

/// The index of the definition each symbol sits directly inside, from the
/// spans the extractor set ([`Symbol::span`]).
pub fn parents(symbols: &[Symbol]) -> Vec<Option<usize>> {
    nesting(symbols).1
}

/// The symbols with a span, outer before inner (by start, the longer
/// first), and each one's innermost enclosing symbol.
fn nesting(symbols: &[Symbol]) -> (Vec<usize>, Vec<Option<usize>>) {
    let mut parent = vec![None; symbols.len()];
    let mut order: Vec<usize> = (0..symbols.len())
        .filter(|&i| symbols[i].span.is_some())
        .collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (symbols[a].span.unwrap(), symbols[b].span.unwrap());
        (x.start_line, x.start_column)
            .cmp(&(y.start_line, y.start_column))
            .then((y.end_line, y.end_column).cmp(&(x.end_line, x.end_column)))
            .then(a.cmp(&b))
    });
    let mut stack: Vec<usize> = Vec::new();
    for &i in &order {
        let span = symbols[i].span.unwrap();
        while let Some(&top) = stack.last() {
            if symbols[top].span.unwrap().encloses(&span) {
                break;
            }
            stack.pop();
        }
        parent[i] = stack.last().copied();
        stack.push(i);
    }
    (order, parent)
}

/// A container's name as part of another's: an `impl Foo<T>` block's
/// symbol is `Foo<T>`, its methods' container `Foo`.
fn segment(name: &str) -> &str {
    name.split('<').next().unwrap_or(name).trim()
}

/// The declaration a definition's name belongs to: up through the fields
/// that name a declaration, then out to a wrapper that belongs to it
/// (Python decorators, JavaScript `export`).
fn declaration_of(name: Node) -> Node {
    let mut node = name;
    while let Some(parent) = node.parent() {
        if parent.child_count() > MAX_DECL_CHILDREN {
            break;
        }
        let names_it = NAME_FIELDS
            .iter()
            .any(|f| parent.child_by_field_name(f).is_some_and(|c| c.id() == node.id()))
            // A Rust `impl` block is named by its type.
            || (parent.kind() == "impl_item"
                && parent
                    .child_by_field_name("type")
                    .is_some_and(|c| c.id() == node.id()))
            // C++ `Type::method`: the qualified name is the declarator.
            || parent.kind() == "qualified_identifier";
        if !names_it {
            break;
        }
        node = parent;
    }
    // `const f = () => {}`: the declarator's statement, when it declares
    // only this.
    if node.kind() == "variable_declarator" {
        if let Some(p) = node.parent() {
            if matches!(p.kind(), "lexical_declaration" | "variable_declaration")
                && p.named_child_count() == 1
            {
                node = p;
            }
        }
    }
    // Python `x = 1` is an assignment inside an expression statement.
    if node.kind() == "assignment" {
        if let Some(p) = node.parent().filter(|p| p.kind() == "expression_statement") {
            node = p;
        }
    }
    while let Some(p) = node.parent() {
        if matches!(p.kind(), "decorated_definition" | "export_statement") {
            node = p;
        } else {
            break;
        }
    }
    node
}

/// A container named outside the definition's body: a Go method's
/// receiver type, a C++ `Type::method`'s qualifier.
fn outside_container(name: Node, decl: Node, source: &str) -> Option<String> {
    if let Some(q) = name.parent().filter(|p| p.kind() == "qualified_identifier") {
        let scope = q.child_by_field_name("scope")?;
        return source.get(scope.byte_range()).map(str::to_string);
    }
    if decl.kind() == "method_declaration" {
        let receiver = decl.child_by_field_name("receiver")?;
        // `(s *Server)`, `(Server)`, `(s *Server[T])`: the last type name.
        let mut found = None;
        let mut stack = vec![receiver];
        while let Some(n) = stack.pop() {
            if n.kind() == "type_identifier" {
                if found.is_none_or(|f: Node| n.start_byte() > f.start_byte()) {
                    found = Some(n);
                }
                continue;
            }
            if n.kind() == "type_arguments" {
                continue;
            }
            let mut cursor = n.walk();
            stack.extend(n.named_children(&mut cursor));
        }
        return source.get(found?.byte_range()).map(str::to_string);
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::symbols::SymbolExtractor;
    use std::path::Path;

    /// `name kind container [start-end lines]` for every symbol of `src`.
    fn dump(file: &str, src: &str) -> Vec<String> {
        let (symbols, _, _) = SymbolExtractor::new(Path::new(file))
            .extract_all_with_refs(src)
            .unwrap();
        symbols
            .iter()
            .map(|s| {
                let span = s.span.map_or("-".to_string(), |p| {
                    format!("{}-{}", p.start_line, p.end_line)
                });
                format!(
                    "{} {:?} {} {}",
                    s.name,
                    s.symbol_type,
                    s.container.as_deref().unwrap_or("-"),
                    span
                )
            })
            .collect()
    }

    /// Containers, kinds and declaration lines in every parsed language.
    /// C++ `Type::method` defined outside its class is named in full, so it
    /// has no container of its own.
    #[test]
    fn containers_and_spans_in_every_language() {
        let samples = [
            ("a.rs", "mod net {\n    pub struct Server<T> { port: u16, x: T }\n    impl<T> Server<T> {\n        pub fn spawn(&self) {}\n        const MAX: u32 = 1;\n    }\n    trait Run { fn run(&self); }\n    enum E { A, B }\n}\nmacro_rules! m { () => {} }\ncfg_rt! {\n    impl Server<u8> {\n        fn inner() {}\n    }\n}\n"),
            ("a.py", "import os\n\n@dataclass\nclass Model:\n    x: int = 1\n    def save(self):\n        def inner():\n            pass\n        y = 2\n\nTOP = 3\ndef f(): pass\n"),
            ("a.ts", "export class Svc {\n  private n = 1;\n  run(): void {}\n  get v() { return 1 }\n}\nexport const handler = () => {\n  function helper() {}\n};\ninterface I { m(): void; p: string }\nnamespace NS { export function g() {} }\n"),
            ("a.js", "class A {\n  f = 1;\n  m() {}\n}\nfunction top() { const g = () => 1; }\n"),
            ("a.go", "package p\n\ntype Server struct { Port int }\n\nfunc (s *Server) Run() {}\nfunc (Server) Stop() {}\nfunc New() *Server { return nil }\ntype I interface { M() }\n"),
            ("a.java", "package p;\npublic class Outer {\n  int x;\n  void run() {}\n  static class Inner { void go() {} }\n  interface J { void m(); }\n}\n"),
            ("a.cpp", "namespace ns {\nclass Widget {\n public:\n  void draw();\n  int size;\n};\n}\nvoid ns::Widget::draw() {}\nint free_fn() { return 0; }\n"),
            ("a.c", "struct point { int x; int y; };\nint add(int a, int b) { return a + b; }\ntypedef struct { int z; } zt;\n"),
            ("a.cs", "namespace App {\n  public class Svc {\n    public int Count { get; set; }\n    public void Run() {}\n  }\n}\n"),
            ("a.rb", "module M\n  class C\n    def run; end\n    def self.make; end\n  end\nend\n"),
            ("a.php", "<?php\nnamespace App;\nclass C {\n  public $p;\n  function run() {}\n}\nfunction top() {}\n"),
            ("a.sh", "f() { echo; }\nfunction g { echo; }\n"),
        ];
        let expected: [&[&str]; 12] = [
            &[
                "net Module - 0-8",
                "Server Struct net 1-1",
                "Server<T> Class net 2-5",
                "spawn Method net.Server 3-3",
                "MAX Constant net.Server 4-4",
                "Run Trait net 6-6",
                "run Method net.Run 6-6",
                "E Enum net 7-7",
                "m Macro - 9-9",
                "Server<u8> Class - 11-13",
                "inner Method Server 12-12",
            ],
            &[
                "Model Class - 2-8",
                "save Method Model 5-8",
                "inner Function Model.save 6-7",
                "TOP Constant - 10-10",
                "f Function - 11-11",
            ],
            &[
                "Svc Class - 0-4",
                "run Method Svc 2-2",
                "v Method Svc 3-3",
                "handler Function - 5-7",
                "helper Function handler 6-6",
                "I Interface - 8-8",
                "m Method I 8-8",
                "NS Module - 9-9",
                "g Function NS 9-9",
            ],
            &[
                "A Class - 0-3",
                "m Method A 2-2",
                "top Function - 4-4",
                "g Function top 4-4",
            ],
            &[
                "Server Struct - 2-2",
                "Run Method Server 4-4",
                "Stop Method Server 5-5",
                "New Function - 6-6",
                "I Interface - 7-7",
            ],
            &[
                "Outer Class - 1-6",
                "run Method Outer 3-3",
                "Inner Class Outer 4-4",
                "go Method Outer.Inner 4-4",
                "J Interface Outer 5-5",
                "m Method Outer.J 5-5",
            ],
            &[
                "ns Module - 0-6",
                "Widget Class ns 1-5",
                "draw Method ns.Widget 3-3",
                "ns::Widget::draw Function - 7-7",
                "free_fn Function - 8-8",
            ],
            &["point Struct - 0-0", "add Function - 1-1", "zt Type - 2-2"],
            &[
                "App Module - 0-5",
                "Svc Class App 1-4",
                "Count Property App.Svc 2-2",
                "Run Method App.Svc 3-3",
            ],
            &[
                "M Module - 0-5",
                "C Class M 1-4",
                "run Method M.C 2-2",
                "make Method M.C 3-3",
            ],
            &[
                "App Module - 1-1",
                "C Class - 2-5",
                "p Field C 3-3",
                "run Method C 4-4",
                "top Function - 6-6",
            ],
            &["f Function - 0-0", "g Function - 1-1"],
        ];
        for ((file, src), want) in samples.iter().zip(expected) {
            assert_eq!(dump(file, src), want, "{file}");
        }
    }
}
