import { expect, test } from "bun:test"
import { readFileSync } from "node:fs"
import { dirname, join, relative } from "node:path"
import ts from "typescript"

test("the standalone PTY driver does not import browser fixtures or Playwright, even for types", () => {
  const root = join(import.meta.dir, "..")
  const visited = new Set<string>()
  const violations: string[] = []
  function visit(file: string) {
    if (visited.has(file)) return
    visited.add(file)
    const imports = ts.preProcessFile(readFileSync(file, "utf8"), true, true).importedFiles
    for (const { fileName } of imports) {
      const local = fileName.startsWith(".") ? Bun.resolveSync(fileName, dirname(file)) : undefined
      if (/^(@playwright\/test|playwright(?:-core)?)(\/|$)/.test(fileName) || (local && relative(root, local).startsWith("e2e/"))) {
        violations.push(relative(root, file) + " -> " + fileName)
      } else if (local && /\.tsx?$/.test(local)) {
        visit(local)
      }
    }
  }
  visit(join(root, "tui-exp/driver.ts"))
  expect(violations).toEqual([])
})
