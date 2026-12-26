/**
 * scripts/install-hooks.mjs and scripts/pre-commit.mjs in a scratch repository
 * with stand-in cargo and test scripts.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { cpSync, mkdirSync, readFileSync, readlinkSync, writeFileSync } from "fs";
import { dirname, join } from "path";
import { installTool, REPO, tempDir } from "./support.mjs";

const BASE_GIT_ENV = { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" };
delete BASE_GIT_ENV.NODE_TEST_CONTEXT;

function repository(t, { cargoExit = 0, runTestsExit = 0, unitExit = 0 } = {}) {
  const root = tempDir(t);
  cpSync(join(REPO, "scripts"), join(root, "scripts"), { recursive: true });
  mkdirSync(join(root, "tests"));

  const bin = join(root, "fake-bin");
  const calls = join(root, "calls.log");
  installTool(bin, "cargo", `echo "cargo $*" >> "${calls}"\nexit ${cargoExit}`);

  writeFileSync(
    join(root, "tests/run_tests.mjs"),
    `import { appendFileSync } from "node:fs";\n` +
      `appendFileSync(${JSON.stringify(calls)}, "run_tests GIT_DIR=" + (process.env.GIT_DIR ?? "") + "\\n");\n` +
      `process.exit(${runTestsExit});\n`
  );
  writeFileSync(
    join(root, "tests/test_meetdown_comprehensive.mjs"),
    `import { appendFileSync } from "node:fs";\n` +
      `appendFileSync(${JSON.stringify(calls)}, "meetdown\\n");\n`
  );
  writeFileSync(
    join(root, "tests/sample.test.mjs"),
    `import { appendFileSync } from "node:fs";\n` +
      `import { test } from "node:test";\n` +
      `test("stub", () => {\n` +
      `  appendFileSync(${JSON.stringify(calls)}, "unit\\n");\n` +
      `  if (${unitExit} !== 0) throw new Error("boom");\n` +
      `});\n`
  );

  const env = { ...BASE_GIT_ENV, PATH: `${bin}:${dirname(process.execPath)}:/usr/bin:/bin` };
  const git = (...args) => {
    const identity = ["-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"];
    try {
      return { code: 0, out: execFileSync("git", [...identity, ...args], { cwd: root, env, stdio: "pipe" }).toString() };
    } catch (error) {
      return { code: error.status, out: `${error.stdout}${error.stderr}` };
    }
  };

  git("init", "--quiet");
  git("add", "--all");
  git("commit", "--quiet", "--message", "base");
  execFileSync(process.execPath, [join(root, "scripts/install-hooks.mjs")], { cwd: root, env, stdio: "pipe" });
  writeFileSync(join(root, "change.txt"), "a change\n");
  git("add", "change.txt");
  return { root, calls, git };
}

test("the pre-commit hook is a link to scripts/pre-commit.mjs", (t) => {
  const { root } = repository(t);
  assert.equal(readlinkSync(join(root, ".git/hooks/pre-commit")), join(root, "scripts/pre-commit.mjs"));
});

test("a commit runs all suites with git local env vars cleared and succeeds when they pass", (t) => {
  const { calls, git } = repository(t);
  const commit = git("commit", "--quiet", "--message", "change");
  assert.equal(commit.code, 0, commit.out);
  assert.deepEqual(readFileSync(calls, "utf-8").trim().split("\n"), [
    "cargo build --release --locked",
    "cargo test --release --locked",
    "run_tests GIT_DIR=",
    "meetdown",
    "unit",
  ]);
  assert.equal(git("log", "-1", "--format=%s").out.trim(), "change");
});

test("a failing test stops the commit", (t) => {
  const { git } = repository(t, { runTestsExit: 1 });
  const commit = git("commit", "--quiet", "--message", "change");
  assert.notEqual(commit.code, 0);
  assert.match(commit.out, /Tests failed! Commit aborted\./);
  assert.equal(git("log", "-1", "--format=%s").out.trim(), "base");
});
