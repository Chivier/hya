import { test } from "bun:test"
import { readFileSync } from "node:fs"
import { dirname, join, relative } from "node:path"
import ts from "typescript"

// Include type-only edges and literal dynamic imports. Deferring an import must
// not make the same dependency cycle disappear from the test.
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
    const { importedFiles } = ts.preProcessFile(readFileSync(file, "utf8"), true, true)
    for (const { fileName } of importedFiles) {
      if (!fileName.startsWith(".")) continue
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
