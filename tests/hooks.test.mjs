/**
 * scripts/install-hooks.mjs and the pre-commit hook that it installs, in a
 * scratch repository whose tests/run_all_tests.mjs is a stand-in.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { cpSync, mkdirSync, readlinkSync, writeFileSync } from "fs";
import { join } from "path";
import { REPO, tempDir } from "./support.mjs";

// Git as it is set up for nobody: the global and system settings of this machine, such as a
// core.hooksPath, are not read
const GIT_ENV = { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" };

// A repository with the hooks installed, where the test runner writes
// `coverage` into tests/COVERAGE.md and exits with `exitCode`.
function repository(t, { coverage = "before\n", exitCode = 0 } = {}) {
  const root = tempDir(t);
  cpSync(join(REPO, "scripts"), join(root, "scripts"), { recursive: true });
  mkdirSync(join(root, "tests"));
  writeFileSync(join(root, "tests/COVERAGE.md"), "before\n");
  writeFileSync(
    join(root, "tests/run_all_tests.mjs"),
    `import { writeFileSync } from "node:fs";\n` +
      `writeFileSync(new URL("COVERAGE.md", import.meta.url), ${JSON.stringify(coverage)});\n` +
      `process.exit(${exitCode});\n`,
  );
  const git = (...args) => {
    const identity = ["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"];
    try {
      return { code: 0, out: execFileSync("git", [...identity, ...args], { cwd: root, env: GIT_ENV, stdio: "pipe" }).toString() };
    } catch (error) {
      return { code: error.status, out: `${error.stdout}${error.stderr}` };
    }
  };
  git("init", "--quiet");
  git("add", "--all");
  git("commit", "--quiet", "--message", "base");
  execFileSync(process.execPath, [join(root, "scripts/install-hooks.mjs")], { cwd: root, env: GIT_ENV, stdio: "pipe" });
  writeFileSync(join(root, "change.txt"), "a change\n");
  git("add", "change.txt");
  return { root, git };
}

test("the pre-commit hook is a link to scripts/pre-commit.mjs", (t) => {
  const { root } = repository(t);
  assert.equal(readlinkSync(join(root, ".git/hooks/pre-commit")), join(root, "scripts/pre-commit.mjs"));
});

test("a commit goes through when the tests pass, with the coverage they wrote", (t) => {
  const { git } = repository(t, { coverage: "after\n" });

  const commit = git("commit", "--quiet", "--message", "change");
  assert.equal(commit.code, 0, commit.out);
  assert.deepEqual(git("show", "--name-only", "--format=", "HEAD").out.trim().split("\n").sort(), [
    "change.txt",
    "tests/COVERAGE.md",
  ]);
});

test("a failing test stops the commit", (t) => {
  const { git } = repository(t, { exitCode: 1 });

  const commit = git("commit", "--quiet", "--message", "change");
  assert.notEqual(commit.code, 0);
  assert.match(commit.out, /Tests failed! Commit aborted\./);
  assert.equal(git("log", "--format=%s").out.trim(), "base");
});
