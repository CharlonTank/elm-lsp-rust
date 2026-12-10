#!/usr/bin/env node
// Git pre-commit hook installed by scripts/install-hooks.mjs. Runs every test
// suite in the committing checkout and stops the commit when any suite fails.

import { execFileSync, spawnSync } from "node:child_process";
import { readdirSync } from "node:fs";
import { join } from "node:path";

const ROOT = execFileSync("git", ["rev-parse", "--show-toplevel"], { encoding: "utf-8" }).trim();

// Git sets these variables for the committing repository. Tests create scratch repositories of their own.
const localEnvVars = execFileSync("git", ["rev-parse", "--local-env-vars"], { encoding: "utf-8" })
  .split(/\r?\n/)
  .map((line) => line.trim())
  .filter(Boolean);
const env = { ...process.env };
for (const key of localEnvVars) delete env[key];

const nodeTests = readdirSync(join(ROOT, "tests"))
  .filter((file) => file.endsWith(".test.mjs"))
  .sort()
  .map((file) => join("tests", file));

const steps = [
  ["cargo", ["build", "--release", "--locked"]],
  ["cargo", ["test", "--release", "--locked"]],
  [process.execPath, ["tests/run_tests.mjs"]],
  [process.execPath, ["tests/test_meetdown_comprehensive.mjs"]],
  [process.execPath, ["--test", ...nodeTests]],
];

console.log("Running elm-lsp-rust test suite...\n");
for (const [command, args] of steps) {
  const { status, error } = spawnSync(command, args, { cwd: ROOT, env, stdio: "inherit" });
  if (error) {
    const why = error.code === "ENOENT" ? "it is not on PATH" : error.message;
    console.error(`\n${command} ${args.join(" ")} could not be started: ${why}.\nTests failed! Commit aborted.`);
    process.exit(1);
  }
  if (status !== 0) {
    console.error("\nTests failed! Commit aborted.");
    process.exit(status ?? 1);
  }
}

console.log("\nAll tests passed! Proceeding with commit.");
