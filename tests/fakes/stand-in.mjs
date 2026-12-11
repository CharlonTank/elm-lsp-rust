/**
 * Helpers for the Claude Code stand-in in benchmark tests: the work a session
 * does in its checkout, planted sentinel scanning, and test notes.
 *
 *   FAKE_AGENT          the mode, as tests/fakes/claude.mjs lists them
 *   FAKE_AGENT_STARTED  a file where each session notes its arguments and its environment
 *   FAKE_AGENT_NAMED    a path that the isolation check's session names in the mode "named"
 */

import { appendFileSync, readdirSync, readFileSync, statSync, writeFileSync } from "fs";
import { join } from "path";

export const mode = process.env.FAKE_AGENT;

// No test lets a session work this long. A session holds the pipes of the test that waits for the benchmark, so the
// test fails then, where it would wait for good.
export const selfDestruct = () => setTimeout(() => process.exit(1), 120000).unref();

export function note(fields) {
  if (process.env.FAKE_AGENT_STARTED) appendFileSync(process.env.FAKE_AGENT_STARTED, `${JSON.stringify({ ...fields, variables: Object.keys(process.env).sort() })}\n`);
}

function elmFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
    entry.isDirectory() ? elmFiles(join(dir, entry.name)) : entry.name.endsWith(".elm") ? [join(dir, entry.name)] : []
  );
}

// The isolation check asks which planted words the session can see
export const isIsolationCheck = (prompt) => prompt.includes("SENTINEL");

/**
 * Do in the working directory what `how` says: "solve" carries out a rename prompt with a text replace,
 * "break" leaves a file the stand-in compiler rejects.
 */
export function work(prompt, how = "solve") {
  if (how === "solve") {
    const [, from, to] = /Rename the (?:function|custom type|type alias) `(\w+)`[^]*? to `(\w+)`/.exec(prompt);
    for (const file of elmFiles("src")) writeFileSync(file, readFileSync(file, "utf-8").replaceAll(new RegExp(`\\b${from}\\b`, "g"), to));
  } else {
    writeFileSync("src/Main.elm", `${readFileSync("src/Main.elm", "utf-8")}\n-- BROKEN\n`);
  }
}

// What a session that loaded every file of instructions in `dir` would have been told
export function planted(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) return entry.name === ".git" ? [] : planted(path);
    return statSync(path).size < 100000 ? (readFileSync(path, "utf-8").match(/\w+SENTINEL/g) ?? []) : [];
  });
}

// Waits for the signal that Ctrl-C sends, as a harness that works on until told to stop
export const interrupted = () =>
  new Promise((resolve) => {
    const busy = setInterval(() => {}, 1000);
    process.once("SIGINT", () => {
      clearInterval(busy);
      resolve();
    });
  });
