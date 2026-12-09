#!/usr/bin/env node
// Make scripts/pre-commit.mjs the git pre-commit hook of this clone. The hook
// is a link to the script, so it changes with the script.

import { execFileSync } from "node:child_process";
import { chmodSync, mkdirSync, rmSync, symlinkSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const SCRIPT = join(ROOT, "scripts", "pre-commit.mjs");

// Where git looks for hooks: .git/hooks, those of the main clone from a worktree, or core.hooksPath
const gitPath = execFileSync("git", ["rev-parse", "--git-path", "hooks"], { cwd: ROOT, encoding: "utf-8" }).trim();
const hooks = resolve(ROOT, gitPath);
const hook = join(hooks, "pre-commit");

mkdirSync(hooks, { recursive: true });
rmSync(hook, { force: true });
symlinkSync(SCRIPT, hook);
// Git runs a hook only when it may be executed, whatever the checkout kept of the mode
chmodSync(SCRIPT, 0o755);

console.log(`✅ Pre-commit hook installed: ${hook} -> ${SCRIPT}

The hook will:
  - Run all tests before each commit
  - Update tests/COVERAGE.md with test results
  - Block commits if tests fail`);
