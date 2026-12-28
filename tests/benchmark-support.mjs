/**
 * Helpers and fixtures of the benchmark's tests, in a module of their own so
 * that more than one of the tests/benchmark*.test.mjs files can use them.
 */

import assert from "node:assert/strict";
import { execFileSync } from "child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "fs";
import { dirname, join } from "path";
import { scanSource } from "../benchmarks/lib/elm-source.mjs";
import { TASK_TYPES, unmetProblems } from "../benchmarks/lib/tasks.mjs";
import { findsCacheLocked, REPO, runNode, tempDir } from "./support.mjs";

export const BENCH = join(REPO, "benchmarks/bench.mjs");

// Stands in for the Elm compiler, and the stand-ins of the harnesses lie beside it
export const FAKE_COMPILER = join(REPO, "tests/fakes/elm-make.mjs");

// git in a test repository, with an identity and without signing, whatever this machine's configuration says
export const git = (repo, ...args) =>
  execFileSync("git", ["-C", repo, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", ...args]).toString();

// Turn a directory into a git repository with one commit.
export function gitRepository(dir) {
  git(dir, "init", "--quiet");
  git(dir, "add", ".");
  git(dir, "commit", "--quiet", "--message", "fixture");
  return dir;
}

export const readJson = (...path) => JSON.parse(readFileSync(join(...path), "utf-8"));

// The check command that builds the fixture's Main.elm and what it imports, and the one that builds every module of it
export const BUILD_MAIN = [process.execPath, FAKE_COMPILER, "src/Main.elm"];
export const BUILD_ALL = [...BUILD_MAIN, "./src/FieldRename.elm", "src/TestRemoveVariant.elm"];

/**
 * Plan one codebase at a single level, in an output directory and with a config of their own. Resolves with both, what
 * the command printed, its exit status and the tasks it planned, none where it wrote no plan.
 */
export async function planOf(t, repo, { bench = BENCH, variables = {}, ...codebase } = {}) {
  const out = join(tempDir(t), "out");
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check: BUILD_ALL, ...codebase }] }));
  const ran = await runNode(bench, ["plan", "--config", config, "--out", out, "--min-files", "1", "--levels", "100"], { env: { ...process.env, ...variables } });
  return { ...ran, repo, out, config, tasks: existsSync(join(out, "plan.json")) ? readJson(out, "plan.json").tasks : [] };
}

// What comes of `run`, which is called three times at most where elm finds its own cache locked
export async function unlessLocked(run) {
  let ran = await run();
  for (let left = 2; left > 0 && findsCacheLocked(ran); left--) ran = await run();
  return ran;
}

export async function planned(...options) {
  const plan = await unlessLocked(() => planOf(...options));
  assert.equal(plan.code, 0, plan.stderr);
  return plan;
}

export const SHAPES = [
  "module Shapes exposing (Shape(..), Point, area)",
  "",
  "import Json.Decode as Decode exposing (Decoder)",
  "import Html",
  "",
  "",
  "type Shape",
  "    = Circle Float",
  "    | Polygon",
  "        { sides : Int",
  "        , length : Float",
  "        }",
  "    | Dot",
  "",
  "",
  "type alias Point =",
  "    { x : Float",
  "    , y : Float",
  "    , label :",
  "        { text : String",
  "        , size : Int",
  "        }",
  "    }",
  "",
  "",
  "type alias Id =",
  "    Int",
  "",
  "",
  "area : Shape -> Float",
  "area shape =",
  "    0",
  "",
].join("\n");

// What the compiler takes as well: the name of a declaration on a line below its first word, and
// the colon of a type annotation on a line below the name
export const SPREAD = [
  "module",
  "    Layout",
  "    exposing",
  "    ( Shape(..)",
  "    , area",
  "    )",
  "",
  "import",
  "    Html",
  "    exposing (Html)",
  "",
  "",
  "type",
  "    Shape",
  "    = Circle Float",
  "    | Dot",
  "",
  "",
  "type alias",
  "    Point",
  "    =",
  "    { x : Float, y : Float }",
  "",
  "",
  "area",
  "    : Shape -> Point -> Html msg",
  "area shape point =",
  '    Html.text ""',
  "",
  "",
  "hidden : Int",
  "hidden =",
  "    1",
  "",
].join("\n");

// What a session left behind, as far as a test says
export const left = (parts) => ({ changed: [], patch: "", originals: new Map(), committed: new Set(), ...parts });

// What the verdict says of it, one sentence per expectation that does not hold
export const unmetExpectations = (...judged) => unmetProblems(...judged).map(({ text }) => text);

export const taskType = (id) => TASK_TYPES.find((type) => type.id === id);

// Scanned modules from { "File.elm": source } pairs
export const project = (sources) => Object.entries(sources).map(([file, text]) => scanSource(file, text));

export function writeInto(root, files) {
  for (const [file, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, file)), { recursive: true });
    writeFileSync(join(root, file), text);
  }
}

// The files of a project in a directory of their own, with what a session changed of them, judged
export function judging(t, sources, expect) {
  const elmRoot = tempDir(t);
  return (changes) => {
    writeInto(elmRoot, { ...sources, ...changes });
    const changed = Object.keys(changes);
    return unmetExpectations(elmRoot, expect, left({ changed, originals: new Map(changed.map((file) => [file, sources[file] ?? null])), committed: new Set(Object.keys(sources)) }));
  };
}
