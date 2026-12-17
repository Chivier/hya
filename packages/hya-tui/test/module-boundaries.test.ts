import { expect, test } from "bun:test"
import { readFileSync } from "node:fs"
import { dirname, join, relative } from "node:path"
import ts from "typescript"

// preProcessFile skips the source branch in main.ts when the other branch
// loads a compiled bundle. Follow every statically known relative path.
function localImports(file: string, text: string) {
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest)
  const paths = new Set<string>()

  function record(node?: ts.Node) {
    if (!node) return
    if (ts.isConditionalExpression(node)) {
      record(node.whenTrue)
      record(node.whenFalse)
    } else if (ts.isParenthesizedExpression(node)) {
      record(node.expression)
    } else if (ts.isStringLiteralLike(node) && node.text.startsWith(".")) {
      paths.add(node.text)
    }
  }

  function walk(node: ts.Node) {
    if (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) record(node.moduleSpecifier)
    if (ts.isImportTypeNode(node) && ts.isLiteralTypeNode(node.argument)) record(node.argument.literal)
    if (ts.isExternalModuleReference(node)) record(node.expression)
    if (ts.isCallExpression(node)) {
      const target = node.expression
      if (target.kind === ts.SyntaxKind.ImportKeyword || (ts.isIdentifier(target) && target.text === "require")) {
        record(node.arguments[0])
      }
    }
    ts.forEachChild(node, walk)
  }
  walk(source)
  return paths
}

test("local imports include conditional fallbacks, type queries and re-exports", () => {
  const paths = localImports("example.ts", `
    import type { State } from "./state"
    export * from "./shared"
    type Model = import("./model").Model
    import(useCompiled ? compiled : (dev ? "./source" : "./fallback"))
    import("node:path")
    const label = "./unrelated"
  `)
  expect([...paths]).toEqual(["./state", "./shared", "./model", "./source", "./fallback"])
})

test("the TUI module graph is acyclic, including types and re-exports", () => {
  const root = join(import.meta.dir, "../src")
  const visited = new Set<string>()
  const active: string[] = []

  function visit(file: string) {
    if (visited.has(file)) return
    const cycle = active.indexOf(file)
    if (cycle >= 0) {
      const path = [...active.slice(cycle), file].map(f => relative(root, f))
      throw new Error("TUI import cycle: " + path.join(" → "))
    }
    active.push(file)
    for (const fileName of localImports(file, readFileSync(file, "utf8"))) {
      const dep = Bun.resolveSync(fileName, dirname(file))
      if (/\.tsx?$/.test(dep)) visit(dep)
    }
    active.pop()
    visited.add(file)
  }

  for (const file of new Bun.Glob("**/*.{ts,tsx}").scanSync({ cwd: root })) {
    visit(join(root, file))
  }
})
