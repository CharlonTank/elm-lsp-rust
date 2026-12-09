#!/usr/bin/env node
// The git pre-commit hook that scripts/install-hooks.mjs installs. It runs
// every suite through tests/run_all_tests.mjs, which writes tests/COVERAGE.md
// anew, stages that file when it changed, and stops the commit when a test
// fails.

import { spawnSync } from "node:child_process";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// Node runs the script that the hook links to, so this is the clone's scripts directory
const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const COVERAGE = join(ROOT, "tests", "COVERAGE.md");

console.log("Running elm-lsp-rust test suite...\n");
const tests = spawnSync(process.execPath, [join(ROOT, "tests", "run_all_tests.mjs")], { stdio: "inherit" });
if (tests.status !== 0) {
  console.error("\n❌ Tests failed! Commit aborted.\n\nFix the failing tests before committing.");
  process.exit(1);
}

const git = (...args) => spawnSync("git", args, { cwd: ROOT, encoding: "utf-8" });
if (git("diff", "--name-only", "--", COVERAGE).stdout.trim() !== "") {
  git("add", "--", COVERAGE);
  console.log("\n📝 Updated and staged tests/COVERAGE.md");
}

console.log("\n✅ All tests passed! Proceeding with commit.");
