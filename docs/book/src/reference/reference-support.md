# Reference support

What the **References** mode (REFERENCES in the web UI, `fcs refs`,
`references=true`, MCP `mode: "references"`) finds, per language.

References are search-based, not compiler-based. While indexing, each file
is parsed with tree-sitter, and the grammar's tags query marks some names
as references: call sites, type mentions, `new` expressions, base classes.
Rust, Python, JavaScript, TypeScript and Go files are parsed by fcs's own
single-pass parsers instead,
which record the same positions faster; a file they cannot read is parsed
with tree-sitter.
A reference search returns the lines where the identifier appears in one of
those positions. Two consequences hold for every language:

- **Names, not symbols.** `fcs refs parse` returns every call of anything
  called `parse`, whichever class or module it belongs to. Nothing tells two
  functions with the same name apart.
- **Only the listed positions.** A use in any other position (an import
  line; outside Python, a function passed as a value) is not a reference,
  even though a text search finds it. When references look incomplete,
  search the plain text as well.

A definition is never its own reference, and references are exact and
case-sensitive on the identifier. Each reference is a `call`, `type`, `value` or `attribute`,
and `kind:` filters on it (see
[Reference kinds](query-syntax.md#reference-kinds-kind)).

If fcs misses a form listed as found, that is a bug; if it misses one
listed as not found, that is a known gap.

**Files with no symbols or references at all.** A file with a line over
100 KB (minified bundles such as `select2.full.min.js`, generated code) or
brackets nested more than 500 deep is indexed for text and regex search,
but not parsed: it has no definitions, references or imports, so symbol
search, references and the dependency graph do not see it. Parsers can
crash or take minutes on such files. The symbol search check in CI
(`src/symbols/search_parity.rs`) leaves these files out for the same
reason.

## At a glance

| Language | Calls | Method calls | Type mentions | `new` / constructors | Base classes | Not found (main gaps) |
|---|---|---|---|---|---|---|
| Rust | yes | yes | yes | n/a | `impl Trait for T` | anything inside a macro's arguments, generic parameters (`T`), `Self`, `use` lines, functions as values |
| Python | yes | yes | yes | yes (a call) | yes | imports, string annotations, a few value positions; also returns uses of other things with the same name (see below) |
| JavaScript | yes | yes | n/a | yes | **no** | `extends`, `instanceof`, functions as values, property reads, imports |
| TypeScript | yes | yes | partly | yes | **no** | `Foo[]`, `Foo<T>`, `A \| B`, `ns.Type`, type arguments, `type` aliases, `extends` and `implements`, `instanceof`, imports |
| Go | yes | yes | yes | composite literals (`Item{}`) | n/a | functions as values (`Run: helper`, `cb := helper`), field reads, imports |
| Java | yes | yes | **partly** | yes | yes | field, parameter, local and generic types, annotations, `Foo.class`, `Foo::bar`, the class in `Util.f()`, casts, imports |
| C# | **member calls only** | yes | partly | yes | yes | plain calls `Helper()`, generic calls `Make<T>()`, parameter and generic types, attributes, `typeof`, casts, the class in `Util.F()`, `using`, code in `#else` sections |
| C | **no** | **no** | **no** | n/a | n/a | everything: no references are recorded |
| C++ | **no** | **no** | **no** | **no** | **no** | everything: no references are recorded |
| Ruby | yes | yes | constants | `Item.new` | yes | see below: also returns local variables |
| PHP | **no** (plain `f()`) | yes | **no** | **no** | `implements` only | plain function calls, `new Item()`, `extends`, parameter and return types, `use` |
| Bash and other languages | no | no | no | no | no | not parsed for references |

"Partly" is spelled out in the language's section below.

## Rust (`.rs`)

| Form | Found |
|---|---|
| `helper(x)`, `self.helper()`, `crate::a::helper()`, `Type::new()` (the `new`) | yes |
| `helper::<T>()`, `a::helper::<T>()` | yes |
| Types in fields, parameters, returns and generics (`Result<Item, Error>`), `impl Trait for S` | yes |
| The `Type` in `Type::new()`, `Item::default()` or `Item::A` (a path segment that starts with a capital) | yes |
| Generic parameters (`T` in `fn f<T>(x: T)`) and `Self` | **no** |
| Anything inside a macro call (`println!("{}", helper(x))`, `assert!(…)`) | **no**: macro arguments are not parsed |
| `use crate::a::{Engine, helper};` | **no** |
| Functions as values (`let cb = helper;`, `.map(helper)`) | **no** |
| Field reads (`self.prop`) | **no** |
| `#[derive(Debug)]` | **no** |

The macro gap matters most in tests: calls inside `assert_eq!(…)` are not
references. Items declared in a macro's `{ }` body
(`pin_project! { pub struct Join<R, W> { … } }`) are read as definitions;
items in other macro bodies (`lazy_static! { static ref X … }` inside a
function, or in a `const _: () = { … };` block) are not.

## Python (`.py`, `.pyi`, `.pyw`)

Python is checked against [Jedi](https://github.com/davidhalter/jedi),
which resolves each name to its definition (see the end of the page).

| Form | Found |
|---|---|
| `helper(x)`, `self.helper()`, `pkg.util.do_thing()`, `Foo()` | yes |
| Decorators: `@login_required`, `@app.route("/x")`, `@bp.before_app_request`, `@name.setter` | yes |
| Base classes: `class Foo(Base, Mixin)` | yes |
| Type annotations: `item: Item`, `-> Result`, `list[Item]`, `Item \| None`, `Callable[[A], B]`, `t.Optional[Item]` | yes |
| Functions and classes as values: `isinstance(x, Item)`, `cb = helper`, `return Result`, `register(self.on_done)`, `(a, b)`, `{"k": helper}`, `x == helper` | yes |
| Any attribute that is read: `self.prop`, `obj.CONSTANT`, `request.form` | yes |
| A class used through an attribute: `Item.from_dict()` (the `Item`, when it starts with a capital) | yes |
| `except Oops as e:`, `raise Failed` | yes |
| Assigning an attribute: `self.prop = 1` | no, on purpose: it sets `prop`, it does not use it |
| A parameter or local variable with the same name as a function (`def view(request, app): app.run()`) | no, on purpose: Python makes a name bound anywhere in a function local to it, unless it is declared `global` or `nonlocal` |
| `import`, `from … import` | **no** |
| Annotations written as strings: `x: "Item"` | **no** |
| Other value positions: lambda bodies, `yield x`, `*args` unpacking, f-string `{x}` | **no** |

Each Python reference has a kind: decorators and calls are `call`;
annotations, base classes and exceptions `type`; functions and classes
used as values `value`; attribute reads `attribute`. `-kind:attribute`
leaves out property reads (see
[Reference kinds](query-syntax.md#reference-kinds-kind)).

Because references are names, `fcs refs get` also returns every `.get(…)`
on a dictionary, and `fcs refs status_code` returns reads of every
attribute called `status_code`, whichever class it belongs to. On the
repositories below, between one Python reference in ten and one in five
is such a use of something else with the same name.

## JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`)

| Form | Found |
|---|---|
| `helper(x)`, `this.helper()`, `z.string()` | yes |
| `new Foo()` | yes |
| `require("x")` | no, on purpose |
| `class Foo extends Base` | **no** |
| `x instanceof Item` | **no** |
| Functions as values (`const cb = helper`, `arr.map(helper)`) | **no** |
| Property reads (`this.prop`) and object keys | **no** |
| `import { helper } from "./x"` | **no** |
| Tagged templates: `` dedent`…` ``, `` String.raw`…` `` | yes (a call) |
| Optional calls: `f?.()`, `obj.m?.()` | yes |
| Method names that are reserved words: `map.delete(k)`, `p.catch(f)`, `key.export()` | yes |

Methods with computed names (`[Symbol.iterator]() {}`) are not symbols.
Flow-typed `.js` files (as in React) are read as JavaScript: type
annotations can hide or invent a few definitions.

## TypeScript (`.ts`, `.mts`, `.cts`, `.tsx`)

Everything JavaScript finds, plus some type mentions:

| Form | Found |
|---|---|
| A plain type in an annotation: `item: Item`, `): Result` | yes |
| Arrays, generics and unions: `Item[]`, `Map<string, Item>`, `Item \| null` | **no** |
| Qualified types: `z.ZodType`, `ns.Item` | **no** |
| Type arguments: `generic<Item>(x)`, `Promise<Item>` | **no** |
| `type T = Item & Other`, `interface A extends B` | **no** |
| `class Foo extends Base implements Iface` | **no** |
| Decorators | **no** |

## Go (`.go`)

| Form | Found |
|---|---|
| `helper(x)`, `s.helper()`, `pkg.DoThing()` | yes |
| Types anywhere (`e *Engine`, `[]Item`, `map[string]Item`, `Item{}`) | yes, built-in types such as `string` and `error` too |
| Functions as values: `cb := helper`, `Command{Run: helper}`, `sort.Slice(x, less)` | **no** |
| Field reads (`s.prop`) | **no** |
| The package in `pkg.DoThing()`, `import` lines | **no** |

Go files are read by fcs's own parser, which reports what tree-sitter's
reports: on all 15,365 Go files of Kubernetes v1.31 the definitions are
identical (names, lines, kinds, containers) and 99.995% of the references
(1,919,860 of 1,919,961). The rest are places where tree-sitter itself
misreads the code, and the native parser does not copy that:

- in a parameter list of ten or more names sharing one type
  (`func Syscall9(num, a1, …, a9 uintptr)`), tree-sitter reports the names
  as type mentions;
- in a double index such as `m.byKey[a.b][c.d] = v`, tree-sitter reports
  the fields as type mentions;
- a generic function used as a value, `f := build[*rsa.PrivateKey]`, or a
  parenthesized generic conversion `(*Stream[int, string])(nil)`: the
  native parser reports no type mentions there, tree-sitter does.

As in tree-sitter, `pkg.Fn[T](a, b)` with a plain name `T` reads as an
index, so neither `Fn` nor `T` is a reference; with one argument it reads
as a conversion, and both are type mentions.

## Java (`.java`)

| Form | Found |
|---|---|
| `helper(x)`, `this.helper()`, `Util.doThing()` (the `doThing`) | yes |
| `new Item()` | yes |
| `extends Base`, `implements Iface` | yes |
| Field, parameter, return, local and generic types: `private Engine e;`, `run(Engine e, List<Item> xs)`, `Item x` | **no** |
| The class in `Util.doThing()` | **no** |
| `Item.class`, `S::helper`, casts `(Result) x` | **no** |
| Annotations (`@Annot`) | **no** |
| `import` lines | **no** |

## C# (`.cs`)

| Form | Found |
|---|---|
| `this.Helper()`, `Util.DoThing()` (the `DoThing`), `util?.DoThing()` | yes |
| `new Item()`, `Item x = …`, field types | yes |
| `class S : Base, IFace` | yes |
| Plain calls: `Helper(e)` | **no** |
| Generic calls and generic types: `Make<Item>()`, `List<Item>` | **no** |
| Parameter and return types | **no** |
| The class in `Util.DoThing()` | **no** |
| Attributes (`[Serializable]`), `typeof(Item)`, casts | **no** |
| `using` lines | **no** |
| Anything between `#elif` or `#else` and its `#endif` | **no** |

The C# parser skips `#elif` and `#else` sections, so definitions there are
also missing from symbol search and outlines. The `#if` section is read.
Text and regex search find both.

## C and C++

No references are recorded. The C and C++ grammars' tags queries define
symbols only, so `fcs refs` finds nothing in `.c`, `.h`, `.cpp`, `.cc`,
`.hpp` and the other C and C++ extensions. Use a plain or whole-word text
search instead.

## Ruby (`.rb`, `.rake`, `.gemspec`)

Calls, method calls, constants (`Item.new`, `Util.do_thing`), base classes
and `include Mixin` are found. Ruby's tags query is meant to skip local
variables, but fcs does not apply that filter, so **local variables and
parameters are returned as references too** (`x` in `x = Item.new`).

## PHP (`.php`, `.phtml`)

| Form | Found |
|---|---|
| `$this->helper()`, `Util::doThing()` (the `doThing`) | yes |
| `implements IFace` | yes |
| Plain calls: `helper($e)` | **no** |
| `new Item()` | **no** |
| `extends Base`, parameter and return types, `use` lines | **no** |

## How complete this is

### Python, against Jedi

`examples/ref_oracle.rs` compares the references fcs records in a
repository with the ones [Jedi](https://github.com/davidhalter/jedi) 0.20
finds (`src/check/oracle/py_refs.py`): every name Jedi resolves to a
function, class or property defined in the repository, other than the
definition itself and import lines. A reference Jedi lists and fcs does not
is **missing**. A reference fcs records, under the name of one of those
functions or classes, where Jedi resolves the name to something else, is
**extra**: almost always a use of something else with the same name.
Where Jedi cannot resolve a name at all (an untyped receiver), neither side
is counted.

| Repository | Found | Precision | With `-kind:attribute` | Before October 2026 |
|---|---|---|---|---|
| pallets/flask | 98.1% | 87.3% | 88.4% found, 93.8% precision | 57.4% found, 90.9% precision |
| psf/requests | 100% | 90.2% | 93.6%, 90.9% | 74.4%, 88.9% |
| pallets/click | 97.1% | 91.3% | 92.7%, 95.6% | 65.5%, 93.6% |
| encode/httpx | 99.5% | 80.5% | 77.9%, 90.1% | 59.0%, 86.6% |

CI runs it on Flask and Click (`.github/workflows/ref-oracle.yml`) and
fails if a change misses or adds more references than that.

```sh
pip install jedi==0.20.1
python3 src/check/oracle/py_refs.py bench-corpus/flask > flask.json
cargo run --release --example ref_oracle -- --oracle flask.json
cargo run --release --example ref_oracle -- --oracle flask.json --drop-kind attribute
```

The report groups misses and extras by the syntax around the name, which
says which row of the Python table each one is.

### TypeScript, against the TypeScript compiler

`src/check/oracle/ts_refs.mjs` asks the TypeScript compiler's type checker
(TypeScript 5.9, pinned in `scripts/graph-oracle/`) what every identifier
in a repository resolves to, with the repository's `tsconfig.json`. A use
counts when it resolves to a function, class, method or function-valued
`const` defined in the repository, other than the definition itself and
import or export clauses. `examples/ref_oracle.rs` compares fcs with it as
for Python.

| Repository | Found | Precision |
|---|---|---|
| nestjs/nest v11.1.0 (`packages/`) | 77.7% | 88.2% |

Most misses are the gaps in the table above: base classes
(`extends HttpException`), functions and classes passed as values
(`validateEach(.., isFilterValid)`, `pipes: [ParseIntPipe]`), the class in
`Logger.staticInstanceRef`, and type arguments (`Type<HttpException>`).
Most extras are method calls on other objects with the same name
(`res.end()`).

CI runs it on Nest (`.github/workflows/ref-oracle.yml`) against
`benches/refs/nest.toml`, which lists every accepted miss and extra by
position: a change that closes one gap and opens another fails too, and a
fixed gap has to be removed from the list.

```sh
(cd scripts/graph-oracle && npm ci && node ../../src/check/oracle/ts_refs.mjs ../../bench-corpus/nest) > nest.json
cargo run --release --example ref_oracle -- --oracle nest.json \
    --root bench-corpus/nest --known benches/refs/nest.toml
```

### Rust, against rust-analyzer

`src/check/oracle/rs_refs.py` reads rust-analyzer's LSIF output (the
rust-analyzer of the pinned toolchain, 1.98.1), which resolves every name
in a crate, macro expansions included. A use counts when it resolves to a
function or method, struct, enum, union, trait or type alias defined in
the crate, other than the definition itself and `use` lines.

| Repository | Found | Precision |
|---|---|---|
| rust-lang/regex 1.11.1 (`regex-syntax/`) | 49.0% | 77.1% |

Almost every miss (4,736 of 4,773) is a name inside a macro's arguments
(`assert!`, `vec!`, the test tables in `ast/parse.rs`), which fcs does not
parse, as the Rust table above says. Most extras are names, not symbols:
`Err` and `Ok` (the crate has an associated type `Err`), `from`, and
method calls on other types with the same name (`b.iter(...)`).

### Go, against the Go type checker

`src/check/oracle/go_refs/` loads every package of a module, tests
included, with `golang.org/x/tools/go/packages` and asks `go/types` what
each identifier resolves to. A use counts when it resolves to a function,
method or named type defined in the module.

| Repository | Found | Precision |
|---|---|---|
| spf13/cobra v1.8.1 | 88.6% | 71.6% |

Most misses are functions passed as values (`Run: emptyRun`, 361 of 386).
Most extras are names, not symbols: cobra has a method called `string`,
so every use of the built-in `string` type is listed under it.

CI runs both (`.github/workflows/ref-oracle.yml`) against
`benches/refs/regex-syntax.toml` and `benches/refs/cobra.toml`, by position
as for Nest.

```sh
(cd bench-corpus/regex/regex-syntax && rust-analyzer lsif .) > regex-syntax.lsif
python3 src/check/oracle/rs_refs.py regex-syntax.lsif bench-corpus/regex/regex-syntax > regex-syntax.json
cargo run --release --example ref_oracle -- --oracle regex-syntax.json \
    --root bench-corpus/regex/regex-syntax --known benches/refs/regex-syntax.toml
(cd src/check/oracle/go_refs && go run . ../../../../bench-corpus/cobra) > cobra.json
cargo run --release --example ref_oracle -- --oracle cobra.json \
    --root bench-corpus/cobra --known benches/refs/cobra.toml
```

### Other languages

There is no oracle for Java, C#, C, C++, Ruby or PHP yet. Each form above is checked
with a small file per language. To give a sense of scale, a one-off count
in October 2026 took every function, method and type defined in a public
repository and counted how many of its uses in code fall on a reference.
The count is rough: some of those uses are not references at all (a
local variable that shares a type's name, an import line).

| Language | Repository | Uses found as references |
|---|---|---|
| Java | google/gson | 52% |
| C# | JamesNK/Newtonsoft.Json | 50% |
| TypeScript | colinhacks/zod | 40% |
| TypeScript | sindresorhus/ky | 38% |
| C | DaveGamble/cJSON | 0% |
| C++ | fmtlib/fmt | 0% |

Closing these gaps is on the [roadmap](../project/roadmap.md).
