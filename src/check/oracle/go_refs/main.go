// The Go type checker's answer to "where is each function, method and type
// used?", for the reference oracle (examples/ref_oracle.rs).
//
//	(cd src/check/oracle/go_refs && go run . ROOT) > go-refs.json
//
// ROOT is a Go module (its go.mod is read; dependencies come from the
// module cache or the proxy). Every package under ROOT is loaded with
// golang.org/x/tools/go/packages (test files too) and type-checked. For
// every identifier the checker records as a use (not a declaration's
// name), a use counts when it resolves to a function, a method or a named
// type declared in a file under ROOT: the kinds fcs records as
// definitions. Uses in import declarations are package names and never
// count. Output, the same shape as py_refs.py: {"files": [...], "refs":
// [{file, line, column, name, kind}], "unresolved": []}, absolute paths,
// 0-based line, byte column. Each file is listed once even when it is in
// two packages (a package and its tests).
package main

import (
	"encoding/json"
	"fmt"
	"go/ast"
	"go/types"
	"os"
	"path/filepath"
	"sort"
	"strings"

	"golang.org/x/tools/go/packages"
)

type ref struct {
	File   string `json:"file"`
	Line   int    `json:"line"`
	Column int    `json:"column"`
	Name   string `json:"name"`
	Kind   string `json:"kind"`
}

type output struct {
	Files      []string `json:"files"`
	Refs       []ref    `json:"refs"`
	Unresolved [][3]any `json:"unresolved"`
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: go run . ROOT")
		os.Exit(2)
	}
	root, err := filepath.EvalSymlinks(os.Args[1])
	if err == nil {
		root, err = filepath.Abs(root)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	cfg := &packages.Config{
		Mode: packages.NeedName | packages.NeedFiles | packages.NeedSyntax |
			packages.NeedTypes | packages.NeedTypesInfo,
		Dir:   root,
		Tests: true,
	}
	pkgs, err := packages.Load(cfg, "./...")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	under := func(p string) bool {
		return p == root || strings.HasPrefix(p, root+string(filepath.Separator))
	}
	files := map[string]bool{}
	seen := map[[3]any]bool{}
	var refs []ref
	errors := 0
	for _, pkg := range pkgs {
		errors += len(pkg.Errors)
		if pkg.TypesInfo == nil {
			continue
		}
		for _, f := range pkg.Syntax {
			name := pkg.Fset.Position(f.Pos()).Filename
			if !under(name) || !strings.HasSuffix(name, ".go") {
				continue
			}
			files[name] = true
			ast.Inspect(f, func(n ast.Node) bool {
				if _, ok := n.(*ast.ImportSpec); ok {
					return false
				}
				id, ok := n.(*ast.Ident)
				if !ok {
					return true
				}
				obj := pkg.TypesInfo.Uses[id]
				if obj == nil || !obj.Pos().IsValid() {
					return true
				}
				kind := ""
				switch o := obj.(type) {
				case *types.Func:
					if sig, ok := o.Type().(*types.Signature); ok && sig.Recv() != nil {
						kind = "method"
					} else {
						kind = "function"
					}
				case *types.TypeName:
					if o.IsAlias() {
						return true
					}
					if _, ok := o.Type().(*types.Named); !ok {
						return true
					}
					kind = "type"
				default:
					return true
				}
				// Declared under ROOT (not the standard library or a
				// dependency).
				if !under(pkg.Fset.Position(obj.Pos()).Filename) {
					return true
				}
				pos := pkg.Fset.Position(id.Pos())
				key := [3]any{pos.Filename, pos.Line, pos.Column}
				if seen[key] {
					return true
				}
				seen[key] = true
				refs = append(refs, ref{pos.Filename, pos.Line - 1, pos.Column - 1, id.Name, kind})
				return true
			})
		}
	}
	if errors > 0 {
		fmt.Fprintf(os.Stderr, "%d package errors (loading continued)\n", errors)
	}
	out := output{Refs: refs, Unresolved: [][3]any{}}
	for f := range files {
		out.Files = append(out.Files, f)
	}
	sort.Strings(out.Files)
	sort.Slice(out.Refs, func(i, j int) bool {
		a, b := out.Refs[i], out.Refs[j]
		if a.File != b.File {
			return a.File < b.File
		}
		if a.Line != b.Line {
			return a.Line < b.Line
		}
		return a.Column < b.Column
	})
	enc := json.NewEncoder(os.Stdout)
	if err := enc.Encode(out); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
