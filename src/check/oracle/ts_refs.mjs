// The TypeScript compiler's answer to "where is each function, class and
// method used?", for the reference oracle (examples/ref_oracle.rs).
//
//   (cd scripts/graph-oracle && node ../../src/check/oracle/ts_refs.mjs ROOT) > ts-refs.json
//
// TypeScript is loaded from the working directory's node_modules, else
// ROOT's (scripts/graph-oracle/ pins one for CI). One program holds every
// .ts/.tsx/.mts/.cts file under ROOT (declaration files and node_modules
// left out), with the compiler options of ROOT's tsconfig.json when it has
// one. For every identifier that is not itself a declaration's name and not
// in an import or export clause, the type checker resolves the symbol
// (following import aliases). A use counts when the symbol is declared in a
// file under ROOT as a function, class, method (or method signature), or a
// variable holding an arrow function or function expression: the kinds fcs
// records as definitions. Output, the same shape as py_refs.py:
// {"files": [...], "refs": [{file, line, column, name, kind}],
// "unresolved": [[file, line, column]]}, absolute paths, 0-based line, byte
// column. "unresolved" are property names the checker could not resolve
// (a receiver typed `any`): fcs is neither right nor wrong to list those.

import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";

const root = fs.realpathSync(process.argv[2] ?? ".");
const ts = (() => {
  for (const base of [process.cwd(), root]) {
    try {
      return createRequire(path.join(base, "noop.js"))("typescript");
    } catch {}
  }
  console.error("typescript is not installed here (npm install typescript)");
  process.exit(3);
})();
const SKIP = new Set(["node_modules", ".git", "dist", "build", "target", "out", "coverage"]);
const EXT = /\.(ts|tsx|mts|cts)$/;

function* walk(dir) {
  const entries = fs.readdirSync(dir, { withFileTypes: true });
  entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  for (const e of entries) {
    if (e.isDirectory()) {
      if (!SKIP.has(e.name) && !e.name.startsWith(".")) yield* walk(path.join(dir, e.name));
    } else if (e.isFile() && EXT.test(e.name) && !/\.d\.[mc]?ts$/.test(e.name)) {
      yield path.join(dir, e.name);
    }
  }
}

function compilerOptions() {
  const config = path.join(root, "tsconfig.json");
  if (fs.existsSync(config)) {
    const read = ts.readConfigFile(config, ts.sys.readFile);
    if (!read.error) {
      const parsed = ts.parseJsonConfigFileContent(read.config, ts.sys, root);
      return { ...parsed.options, noEmit: true };
    }
  }
  return {
    target: ts.ScriptTarget.ES2022,
    module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    experimentalDecorators: true,
    jsx: ts.JsxEmit.Preserve,
    noEmit: true,
  };
}

const files = [...walk(root)];
const program = ts.createProgram(files, compilerOptions());
const checker = program.getTypeChecker();
const inRoot = (f) => f.startsWith(root + path.sep) && !f.includes(`${path.sep}node_modules${path.sep}`);

function definitionKind(decl) {
  switch (decl.kind) {
    case ts.SyntaxKind.FunctionDeclaration:
      return "function";
    case ts.SyntaxKind.ClassDeclaration:
      return "class";
    case ts.SyntaxKind.MethodDeclaration:
    case ts.SyntaxKind.MethodSignature:
      return "method";
    case ts.SyntaxKind.VariableDeclaration: {
      const init = decl.initializer;
      return init && (ts.isArrowFunction(init) || ts.isFunctionExpression(init)) ? "function" : null;
    }
    default:
      return null;
  }
}

// Nodes whose `name` is a declaration, not a use. (ts.getNameOfDeclaration
// also names `a.b` in `a.b = ..`, which is a use here.)
function declares(n) {
  return (
    ts.isFunctionDeclaration(n) ||
    ts.isFunctionExpression(n) ||
    ts.isClassDeclaration(n) ||
    ts.isClassExpression(n) ||
    ts.isInterfaceDeclaration(n) ||
    ts.isTypeAliasDeclaration(n) ||
    ts.isEnumDeclaration(n) ||
    ts.isEnumMember(n) ||
    ts.isModuleDeclaration(n) ||
    ts.isMethodDeclaration(n) ||
    ts.isMethodSignature(n) ||
    ts.isPropertyDeclaration(n) ||
    ts.isPropertySignature(n) ||
    ts.isGetAccessorDeclaration(n) ||
    ts.isSetAccessorDeclaration(n) ||
    ts.isVariableDeclaration(n) ||
    ts.isParameter(n) ||
    ts.isBindingElement(n) ||
    ts.isTypeParameterDeclaration(n) ||
    ts.isPropertyAssignment(n) ||
    ts.isShorthandPropertyAssignment(n)
  );
}

function inImportOrExport(node) {
  for (let n = node.parent; n; n = n.parent) {
    if (
      ts.isImportDeclaration(n) ||
      ts.isImportEqualsDeclaration(n) ||
      ts.isExportDeclaration(n) ||
      ts.isExportAssignment(n)
    ) {
      return true;
    }
    if (ts.isStatement(n)) return false;
  }
  return false;
}

const refs = [];
const unresolved = [];
const analysed = [];
for (const file of files) {
  const sf = program.getSourceFile(file);
  if (!sf) continue;
  analysed.push(file);
  const text = sf.text;
  const lineStarts = sf.getLineStarts();
  const position = (node) => {
    const start = node.getStart(sf);
    const { line, character } = sf.getLineAndCharacterOfPosition(start);
    const column = Buffer.byteLength(text.slice(lineStarts[line], lineStarts[line] + character), "utf8");
    return [line, column];
  };
  const visit = (node) => {
    if (ts.isIdentifier(node) && node.parent) {
      const parent = node.parent;
      const isName = declares(parent) && parent.name === node;
      if (!isName && !inImportOrExport(node)) {
        let symbol = checker.getSymbolAtLocation(node);
        if (symbol && symbol.flags & ts.SymbolFlags.Alias) {
          try {
            symbol = checker.getAliasedSymbol(symbol);
          } catch {}
        }
        const [line, column] = position(node);
        if (!symbol) {
          if (ts.isPropertyAccessExpression(parent) && parent.name === node) {
            unresolved.push([file, line, column]);
          }
        } else {
          const kinds = new Set();
          for (const d of symbol.declarations ?? []) {
            const k = definitionKind(d);
            if (k && inRoot(d.getSourceFile().fileName)) kinds.add(k);
          }
          if (kinds.size > 0) {
            refs.push({ file, line, column, name: node.text, kind: [...kinds].sort()[0] });
          }
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
}
process.stdout.write(JSON.stringify({ files: analysed, refs, unresolved }));
