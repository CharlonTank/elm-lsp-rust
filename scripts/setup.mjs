#!/usr/bin/env node
// Build the language server when the binary is missing or older than a Rust
// source, Cargo.toml or Cargo.lock. Install the MCP wrapper's dependencies
// when mcp-wrapper/node_modules is missing. That directory is under version
// control, so in a clone the script installs nothing. The Claude Code plugin
// runs this on session start. For any other harness, run it once after
// cloning: node scripts/setup.mjs
//
// Only Node's own modules are used: the wrapper's dependencies may not be
// installed yet.

import { spawnSync } from "node:child_process";
import { existsSync, readdirSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// The plugin sets CLAUDE_PLUGIN_ROOT. Otherwise the repository is one level above this script.
const ROOT = process.env.CLAUDE_PLUGIN_ROOT || join(dirname(fileURLToPath(import.meta.url)), "..");
const BINARY = join(ROOT, "target", "release", "elm_lsp");

// When the file at `path` was last written, or undefined when there is none
const writtenAt = (path) => statSync(path, { throwIfNoEntry: false })?.mtimeMs;

function needsRebuild() {
  const built = writtenAt(BINARY);
  if (built === undefined) return true;
  const sources = readdirSync(join(ROOT, "src"), { recursive: true })
    .filter((file) => file.endsWith(".rs"))
    .map((file) => join(ROOT, "src", file));
  return [...sources, join(ROOT, "Cargo.toml"), join(ROOT, "Cargo.lock")].some((file) => writtenAt(file) > built);
}

// Run `command` in `cwd` with its output shown. When it fails, the setup ends
// with its exit code, and what comes after it is not done.
function run(command, args, cwd) {
  const { status, error } = spawnSync(command, args, { cwd, stdio: "inherit" });
  if (error) {
    const why = error.code === "ENOENT" ? "it is not on PATH" : error.message;
    console.error(`${command} ${args.join(" ")} could not be started: ${why}.`);
    process.exit(1);
  }
  if (status !== 0) process.exit(status ?? 1);
}

if (needsRebuild()) {
  console.log("Building elm-lsp-rust...");
  // --locked builds exactly the dependency versions recorded in Cargo.lock
  run("cargo", ["build", "--release", "--locked"], ROOT);
  console.log("elm-lsp-rust build complete");
}

if (!existsSync(join(ROOT, "mcp-wrapper", "node_modules"))) {
  console.log("Installing npm dependencies...");
  // npm ci installs exactly what package-lock.json records, without running install scripts
  run("npm", ["ci", "--ignore-scripts"], join(ROOT, "mcp-wrapper"));
  console.log("npm install complete");
}
