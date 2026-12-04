/**
 * The benchmark harness, exercised without a model and without the Elm
 * compiler. tests/fakes/ holds stand-ins for both. A few tests check a verdict
 * against the real compiler and are skipped where elm 0.19.1 is not on PATH.
 * This file holds the tests that start processes, make worktrees, run the
 * command line, wait or send signals, so how long they take depends on the
 * machine's load. The tests that need none of that are in the other
 * tests/benchmark-*.test.mjs files.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { test } from "node:test";
import {
  appendFileSync,
  chmodSync,
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  realpathSync,
  renameSync,
  rmSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "fs";
import { tmpdir } from "os";
import { basename, dirname, join, relative } from "path";
import { setTimeout as sleep } from "node:timers/promises";
import { assertMcpServer, BENCHMARK_SOURCES, runAgent, stateOfSources } from "../benchmarks/lib/agent.mjs";
import { ARMS } from "../benchmarks/lib/arms.mjs";
import { BUILT_IN_TOOLS, claudeCode } from "../benchmarks/lib/harnesses/claude-code.mjs";
import { loadConfig } from "../benchmarks/lib/config.mjs";
import { assertIsolated } from "../benchmarks/lib/isolation.mjs";
import {
  changedFiles,
  closeLeftovers,
  committedFiles,
  createWorktree,
  isOnItsCommit,
  openCheckout,
  originalsOf,
  patchOf,
  removeWorktree,
  runCheck,
  stateOf,
} from "../benchmarks/lib/sandbox.mjs";
import { runGroup } from "../benchmarks/lib/process.mjs";
import { probeCodebase } from "../benchmarks/lib/probe.mjs";
import { ToolError } from "../mcp-wrapper/errors.mjs";
import { copyFixture, installLanguageServerStandIn, REPO, runNode, tempDir, wrapperCopy } from "./support.mjs";
import { BENCH, BUILD_ALL, BUILD_MAIN, FAKE_COMPILER, git, gitRepository, left, planned, planOf, readJson, SPREAD, unmetExpectations } from "./benchmark-support.mjs";

const FAKE_AGENT = join(REPO, "tests/fakes/claude.mjs");

// A session of the stand-in for Claude Code in `cwd`, with what a test sets otherwise
const startSession = (cwd, more = {}) =>
  runAgent({
    harness: claudeCode,
    command: [process.execPath, FAKE_AGENT],
    cwd,
    prompt: "Do nothing.",
    model: "none",
    arm: "baseline",
    maxBudgetUsd: 1,
    timeoutMs: 30000,
    transcriptPath: join(cwd, "transcript.jsonl"),
    home: cwd,
    ...more,
  });

const checkIsolation = (t, more = {}) =>
  assertIsolated({ harness: claudeCode, agentCommand: [process.execPath, FAKE_AGENT], model: "none", maxBudgetUsd: 1, timeoutMs: 30000, workDir: tempDir(t), ...more });

// Run the sessions of a plan with the stand-in in this mode
const run = ({ config, out }, mode, args = [], variables = {}) =>
  runNode(BENCH, ["run", "--config", config, "--out", out, "--agent", FAKE_AGENT, ...args], { env: { ...process.env, FAKE_AGENT: mode, ...variables } });

const recordsIn = (out) => readdirSync(join(out, "runs")).filter((file) => file.endsWith(".json"));

// What a session of the baseline on the one task of this type left behind, with an agent of the test's own: how it
// ended, what the check found wrong, how many files changed and the patch
async function judged({ config, out }, type, agent, round = "1") {
  const ran = await runNode(BENCH, ["run", "--config", config, "--out", out, "--only", type, "--arms", "baseline", "--agent", agent, "--repeat", round]);
  assert.equal(ran.code, 0, ran.stderr);
  const [name] = recordsIn(out).filter((file) => file.includes(`--${type}--`) && file.endsWith(`--${round}.json`));
  const { outcome, problems, changedFiles } = readJson(out, "runs", name);
  return { outcome, problems, changedFiles, patch: readFileSync(join(out, "runs", name.replace(/json$/, "patch")), "utf-8") };
}

async function waitFor(holds, ms = 20000) {
  for (let waited = 0; !holds() && waited < ms; waited += 20) await sleep(20);
}

// Start the benchmark as a command that a test stops. `said` is what it has written to stderr.
function start(t, args, variables = {}, options = {}) {
  const child = spawn(process.execPath, args, { env: { ...process.env, ...variables }, stdio: ["ignore", "pipe", "pipe"], ...options });
  t.after(() => child.kill("SIGKILL"));
  const running = { child, said: "", ended: once(child, "close") };
  child.stderr.on("data", (chunk) => (running.said += chunk));
  child.stdout.resume();
  return running;
}

// The lsp arm's pre-flight with a server of the test's own, or with the one of the arm
const preflight = (more = {}) => assertMcpServer({ env: claudeCode.environment(), ...more });

// The same type and case expression in code and in a string that begins above the changed hunk.
const LAST_SHAPE_BRANCH = `        Triangle ->
            "triangle"
`;
const ADDED_SHAPE_BRANCH = `
        AddedByBenchmark ->
            Debug.todo "Handle this shape"
`;
const SHAPE_EXAMPLE = `module Main exposing (Shape(..), name, example)

type Shape
    = Circle
    | Square
    | Triangle

name : Shape -> String
name shape =
    case shape of
        Circle ->
            "circle"

        Square ->
            "square"

${LAST_SHAPE_BRANCH}
example : String
example =
    """An example

    type Shape
        = Circle
        | Square
        | Triangle

    case shape of
        Circle ->
            "circle"

        Square ->
            "square"

${LAST_SHAPE_BRANCH}    """
`;

const intoString = (text, added) => {
  const end = text.lastIndexOf(LAST_SHAPE_BRANCH) + LAST_SHAPE_BRANCH.length;
  return text.slice(0, end) + added + text.slice(end);
};
// Each mode adds the variant to the type and a branch for it to the code, and then makes its own
// edit. The verdict takes an edit that leaves the string as it was, and refuses any other.
const SHAPE_EDITS = {
  code: { edit: (text) => text, taken: true },
  body: { edit: (text) => text.replace('"Handle this shape"', '"""Handle\n\nthis shape"""'), taken: true },
  string: { edit: (text) => intoString(text, ADDED_SHAPE_BRANCH), taken: false },
  // With no blank line added, only the lexical context of the file tells these lines from a branch
  "string lines": { edit: (text) => intoString(text, ADDED_SHAPE_BRANCH.trimStart()), taken: false },
  "string type": { edit: (text) => text.replace("        | Triangle\n", "        | Triangle\n        | AddedByBenchmark\n"), taken: false },
  blank: { edit: (text) => text.replace('"""An example\n', '"""An example\n\n'), taken: false },
  remove: { edit: (text) => text.replace('"""An example\n\n', '"""An example\n'), taken: false },
};

const addShapeBranch = (before, mode) =>
  SHAPE_EDITS[mode].edit(before.replace("    | Triangle\n", "    | Triangle\n    | AddedByBenchmark\n").replace(LAST_SHAPE_BRANCH, LAST_SHAPE_BRANCH + ADDED_SHAPE_BRANCH));

test("an added branch is read in its whole file, and lines added inside a string that began further up are none", (t) => {
  const patchRoot = tempDir(t);
  const beforePath = join(tempDir(t), "Main.elm");
  writeFileSync(beforePath, SHAPE_EXAMPLE);
  for (const directory of [".", "client"]) {
    const elmRoot = join(patchRoot, directory);
    mkdirSync(join(elmRoot, "src"), { recursive: true });
    for (const [mode, { taken }] of Object.entries(SHAPE_EDITS)) {
      const file = join(elmRoot, "src/Main.elm");
      writeFileSync(file, addShapeBranch(SHAPE_EXAMPLE, mode));
      let patch;
      try {
        execFileSync("git", ["diff", "--no-index", "--no-color", beforePath, file], { stdio: "pipe" });
        assert.fail("the added variant changes the file");
      } catch (error) {
        assert.equal(error.status, 1);
        patch = error.stdout.toString().replace(/^\+\+\+ .*$/m, `+++ b/${relative(patchRoot, file)}`);
      }
      const problems = unmetExpectations(elmRoot, [{ kind: "adds-variant-and-branches", variant: "AddedByBenchmark" }],
        left({ patch, patchRoot, originals: new Map([["src/Main.elm", SHAPE_EXAMPLE]]) }));
      if (taken) assert.deepEqual(problems, [], `${directory}, ${mode}`);
      else assert.match(problems.join("\n"), /changed more than the variant and its branches/, `${directory}, ${mode}`);
    }
  }
});

test("the state of some sources is their last commit, and a digest of what is not committed in them", (t) => {
  const repo = gitRepository(copyFixture(t));
  // By its whole name: how far git shortens a commit is a setting, and changes as a repository grows
  const head = git(repo, "rev-parse", "HEAD").trim();
  const state = () => stateOfSources(repo, ["src", "elm.json"]);
  const uncommitted = new RegExp(`^${head}, with uncommitted changes [0-9a-f]{8}$`);
  assert.equal(state(), head);

  // Two different edits are two states, and the same edit is the same state again
  const main = join(repo, "src/Main.elm");
  const text = readFileSync(main, "utf-8");
  writeFileSync(main, `${text}\n-- one\n`);
  const one = state();
  assert.match(one, uncommitted);
  writeFileSync(main, `${text}\n-- two\n`);
  assert.notEqual(state(), one);
  writeFileSync(main, `${text}\n-- one\n`);
  assert.equal(state(), one);
  // A file that is made executable is another state, with the same bytes in it
  chmodSync(main, 0o755);
  assert.notEqual(state(), one);
  chmodSync(main, 0o644);
  writeFileSync(main, text);

  // A deleted file is a change, and an empty directory in its place is another one
  rmSync(main);
  const deleted = state();
  assert.match(deleted, uncommitted);
  mkdirSync(main);
  assert.notEqual(state(), deleted);
  rmSync(main, { recursive: true });
  writeFileSync(main, text);

  // A renamed file is the old one gone and a new one there. Once the rename is staged, git would name the new
  // file alone, as it does for a copy of the file beside the old one.
  const renamed = join(repo, "src/Renamed.elm");
  git(repo, "mv", "src/Main.elm", "src/Renamed.elm");
  const moved = state();
  git(repo, "mv", "src/Renamed.elm", "src/Main.elm");
  cpSync(main, renamed);
  git(repo, "add", "src/Renamed.elm");
  assert.notEqual(state(), moved);
  git(repo, "rm", "--quiet", "--cached", "src/Renamed.elm");
  rmSync(renamed);

  // A file that git does not track is code all the same once a tracked file imports it. One that git ignores is not.
  const helper = join(repo, "src/Helper.elm");
  writeFileSync(helper, "module Helper exposing (one)\n\n\none =\n    1\n");
  const untracked = state();
  assert.match(untracked, uncommitted);
  // The same file under another name is another state
  renameSync(helper, join(repo, "src/Helpers.elm"));
  assert.notEqual(state(), untracked);
  renameSync(join(repo, "src/Helpers.elm"), helper);
  writeFileSync(helper, "module Helper exposing (one)\n\n\none =\n    2\n");
  assert.notEqual(state(), untracked);
  // Staging a new file leaves the state as it was. Git moves the file from the untracked files, which come
  // after the changed ones, into the diff, which lists it before Main.elm.
  writeFileSync(main, `${text}\n-- one\n`);
  const unstaged = state();
  git(repo, "add", "src/Helper.elm");
  assert.equal(state(), unstaged);
  git(repo, "rm", "--quiet", "--cached", "src/Helper.elm");
  writeFileSync(main, text);
  rmSync(helper);
  writeFileSync(join(repo, ".git/info/exclude"), "*.elmi\n");
  writeFileSync(join(repo, "src/Main.elmi"), "built");
  assert.equal(state(), head);

  // A directory that is a repository of its own is listed by its name, with none of its files
  mkdirSync(join(repo, "src/vendored"));
  git(join(repo, "src/vendored"), "init", "--quiet");
  assert.match(state(), uncommitted);
  rmSync(join(repo, "src/vendored"), { recursive: true });
  assert.equal(state(), head);

  // A link counts by where it points. A file that holds the same path is another state.
  const link = join(repo, "src/Link.elm");
  symlinkSync("Main.elm", link);
  const linked = state();
  rmSync(link);
  symlinkSync("Types.elm", link);
  assert.notEqual(state(), linked);
  rmSync(link);
  writeFileSync(link, "Main.elm");
  assert.notEqual(state(), linked);
  rmSync(link);

  // The root can be a directory below the top of its repository, as it is where another repository vendors
  // this checkout. The changed files are named from there, as the untracked ones are.
  const below = () => stateOfSources(join(repo, "src"), ["."]);
  assert.equal(below(), head);
  writeFileSync(main, `${text}\n-- one\n`);
  const belowOne = below();
  writeFileSync(main, `${text}\n-- two\n`);
  assert.notEqual(below(), belowOne);
  writeFileSync(main, text);
  assert.equal(state(), head);

  // What changes beside those paths leaves the state alone, committed or not
  writeFileSync(join(repo, "README.md"), "# Notes\n");
  assert.equal(state(), head);
  git(repo, "add", "README.md");
  git(repo, "-c", "user.name=test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "commit", "--quiet", "--message", "notes");
  assert.equal(state(), head);

  // The operator's git can name the files of a diff from where it runs, give them no prefix and no lines of
  // context, and list a file as changed once it was written, until the index is refreshed. The state is the same.
  writeFileSync(main, `${text}\n-- one\n`);
  const edited = state();
  writeFileSync(main, text);
  for (const setting of ["diff.autoRefreshIndex=false", "diff.relative=true", "diff.noprefix=true", "diff.context=0"]) {
    git(repo, "config", ...setting.split("="));
  }
  // A file written again with the bytes it had is no change. Its time is set apart from the checkout's,
  // which git would otherwise take for the same moment.
  writeFileSync(main, readFileSync(main));
  execFileSync("touch", ["-m", "-t", "200001010000", main]);
  assert.equal(state(), head);
  writeFileSync(main, `${text}\n-- one\n`);
  assert.equal(state(), edited);

  // A commit of the edit makes it the last commit of those paths
  git(repo, "commit", "--quiet", "--all", "--message", "one");
  assert.equal(state(), git(repo, "rev-parse", "HEAD").trim());
  // The paths can leave a directory out
  assert.equal(stateOfSources(repo, [".", ":(exclude)src"]), git(repo, "rev-parse", "HEAD~1").trim());
  assert.equal(stateOfSources(tempDir(t), ["src"]), null);
});

test("a config is checked before anything runs", async (t) => {
  const dir = tempDir(t);
  const write = (config) => {
    writeFileSync(join(dir, "config.json"), JSON.stringify(config));
    return join(dir, "config.json");
  };
  const repo = gitRepository(copyFixture(t));
  const valid = { label: "A", repo, check: ["true"] };

  assert.deepEqual(loadConfig(write({ codebases: [valid] })).codebases, [
    { label: "A", repo, ref: "HEAD", elmRoot: ".", check: ["true"], link: [], checkTimeoutMs: 600000 },
  ]);
  const invalid = [
    [{}, /"codebases" must be a non-empty array/],
    [{ codebases: [null] }, /codebases\[0\] must be an object/],
    [{ codebases: [{ ...valid, label: "../etc" }] }, /codebases\[0\]\.label must be a short name/],
    [{ codebases: [{ ...valid, check: "elm make" }] }, /codebases\[0\]\.check must be a command as an array of strings/],
    [{ codebases: [{ ...valid, repo: dir }] }, /is not a git repository/],
    [{ codebases: [{ ...valid, elmRoot: "client" }] }, /no elm\.json in /],
    [{ codebases: [valid, valid] }, /codebase labels must be unique/],
    // A label names files, and a file system may take the two for one
    [{ codebases: [valid, { ...valid, label: "a" }] }, /codebase labels must be unique, whatever their case/],
    [{ codebases: [{ ...valid, check: ["elm", "make", "src/Main.elm", "--optimize"] }] }, /check must not pass --optimize/],
    // A session has a checkout of its own, and the operator's copy of the compiler is no part of it
    [{ codebases: [{ ...valid, check: [join(repo, "node_modules/.bin/elm"), "make", "src/Main.elm"] }] }, /codebases\[0\]\.check names \S+node_modules\/\.bin\/elm, a path inside the repository\./],
    [{ codebases: [{ ...valid, elmRoot: 5 }] }, /codebases\[0\]\.elmRoot must be a path/],
    [{ codebases: [{ ...valid, ref: "" }] }, /codebases\[0\]\.ref must name a commit, a branch or a tag/],
    ...["soon", 0, -5, 1.5].map((checkTimeoutMs) => [{ codebases: [{ ...valid, checkTimeoutMs }] }, /codebases\[0\]\.checkTimeoutMs must be a whole number of milliseconds above 0/]),
    // A timer takes a longer time for 1 millisecond, and the check would fail at once
    [{ codebases: [{ ...valid, checkTimeoutMs: 2 ** 31 }] }, /codebases\[0\]\.checkTimeoutMs must be at most 2147483647, the longest that a timer of Node\.js waits/],
    [{ codebases: [{ ...valid, link: ["node_modules"] }] }, /codebases\[0\]\.link: .*node_modules does not exist/],
    // A link goes to the same place in every checkout, and a checkout has no place outside itself
    [{ codebases: [{ ...valid, link: ["../shared"] }] }, /link: "\.\.\/shared" has to be a path below elmRoot/],
    [{ codebases: [{ ...valid, link: ["."] }] }, /link: "\." has to be a path below elmRoot/],
    // Every session's builds would write the operator's own cache, and sessions side by side would share one
    [{ codebases: [{ ...valid, link: ["elm-stuff"] }] }, /link: "elm-stuff" is the compiler's cache or lies in it\. Every session's builds would write your own cache through the link/],
    [{ codebases: [{ ...valid, link: ["./elm-stuff/0.19.1"] }] }, /link: "elm-stuff\/0\.19\.1" is the compiler's cache or lies in it\./],
    [{ codebases: [{ ...valid, link: ["vendor/deps"] }] }, /link: "vendor\/deps" lies behind a link that leads out of elmRoot/],
    // A session would edit the original files through such a link
    [{ codebases: [{ ...valid, link: ["src"] }] }, /link: "src" holds Elm sources of the project \(src\)/],
    [{ codebases: [{ ...valid, link: ["src/Generated"] }] }, /link: "src\/Generated" holds Elm sources of the project \(src\)/],
  ];
  mkdirSync(join(repo, "src/Generated"));
  mkdirSync(join(dir, "elsewhere/deps"), { recursive: true });
  symlinkSync(join(dir, "elsewhere"), join(repo, "vendor"));
  for (const [config, message] of invalid) {
    assert.throws(() => loadConfig(write(config)), message);
  }
  // The longest that a timer waits is a limit like any other
  assert.equal(loadConfig(write({ codebases: [{ ...valid, checkTimeoutMs: 2 ** 31 - 1 }] })).codebases[0].checkTimeoutMs, 2 ** 31 - 1);
  // A program that lies elsewhere is named by its whole path like any other
  assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, check: [process.execPath, "build.js"] }] })).codebases[0].check, [process.execPath, "build.js"]);
  // A package manager's store makes the compiler a link to a place outside the repository. A session still runs it from the operator's copy.
  mkdirSync(join(dir, "store/elm/bin"), { recursive: true });
  writeFileSync(join(dir, "store/elm/bin/elm"), "");
  mkdirSync(join(repo, "node_modules/.bin"), { recursive: true });
  symlinkSync(join(dir, "store/elm/bin/elm"), join(repo, "node_modules/.bin/elm"));
  assert.throws(
    () => loadConfig(write({ codebases: [{ ...valid, check: [join(repo, "node_modules/.bin/elm"), "make", "src/Main.elm"] }] })),
    /codebases\[0\]\.check names \S+node_modules\/\.bin\/elm, a path inside the repository\./
  );
  // A link in another directory leads into the repository as well, though the word spells neither of its paths
  mkdirSync(join(repo, "scripts"));
  writeFileSync(join(repo, "scripts/check.sh"), "");
  symlinkSync(join(repo, "scripts"), join(dir, "tools"));
  assert.throws(
    () => loadConfig(write({ codebases: [{ ...valid, check: [join(dir, "tools/check.sh")] }] })),
    (error) => error.message.includes(`codebases[0].check names ${join(dir, "tools/check.sh")}, a path inside the repository.`)
  );
  // A path can hold a space, as under a directory called "My Projects". The whole word is the path then.
  // Cut at the space, it would end in a place that is not there.
  const spaced = gitRepository(copyFixture(t, "My Projects"));
  assert.throws(
    () => loadConfig(write({ codebases: [{ ...valid, repo: spaced, check: [join(spaced, "node_modules/.bin/elm"), "make", "src/Main.elm"] }] })),
    (error) => error.message.includes(`codebases[0].check names ${join(spaced, "node_modules/.bin/elm")}, a path inside the repository.`)
  );
  // Behind an option such a path runs to the end of the word, and in a shell script to its closing quote
  const spacedBundle = join(spaced, "bundle.js");
  const spacedNamed = [
    [["elm", "make", "src/Main.elm", `--output=${spacedBundle}`], spacedBundle],
    [["sh", "-c", `elm make src/Main.elm --output="${spacedBundle}"`], spacedBundle],
    [["sh", "-c", `"${join(spaced, "node_modules/.bin/elm")}" make src/Main.elm`], join(spaced, "node_modules/.bin/elm")],
    [["sh", "-c", `cd "${spaced}" && elm make src/Main.elm`], spaced],
  ];
  for (const [check, path] of spacedNamed) {
    assert.throws(
      () => loadConfig(write({ codebases: [{ ...valid, repo: spaced, check }] })),
      (error) => error.message.includes(`codebases[0].check names ${path}, a path inside the repository.`),
      check.join(" ")
    );
  }
  // A path with a space of its own lies elsewhere, also one that begins like the repository's. Its part up to the
  // space would be the repository, but a path with a space in it ends at no space.
  const spacedNeighbour = join(dirname(spaced), "My Projects copy/elm.js");
  const spacedElsewhere = [
    ["elm", "make", "src/Main.elm", `--output=${spacedNeighbour}`],
    ["sh", "-c", `elm make src/Main.elm --output="${join(dir, "Other Builds/elm.js")}"`],
    ["sh", "-c", `elm make src/Main.elm --output="${join(dir, "elm.js")}" && cp "${join(dir, "elm.js")}" "${spacedNeighbour}"`],
  ];
  for (const check of spacedElsewhere) {
    assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, repo: spaced, check }] })).codebases[0].check, check);
  }

  // A path of the repository behind an option or in a shell script would write the operator's copy all the same,
  // spelled as the config gives the repository, here through a link, and as it really lies
  const linked = join(dir, "linked");
  symlinkSync(repo, linked);
  const bundle = join(repo, "bundle.js");
  const named = [
    [`--output=${bundle}`, bundle],
    [`-o${bundle}`, bundle],
    [`--output=${join(linked, "bundle.js")}`, join(linked, "bundle.js")],
    [join(linked, "bundle.js"), join(linked, "bundle.js")],
    [`elm make src/Main.elm --output="${bundle}" && echo built`, bundle],
    [`cd ${linked} && elm make src/Main.elm`, linked],
  ];
  for (const [word, path] of named) {
    for (const check of [["elm", "make", "src/Main.elm", word], ["sh", "-c", word]]) {
      assert.throws(
        () => loadConfig(write({ codebases: [{ ...valid, repo: linked, check }] })),
        (error) => error.message.includes(`codebases[0].check names ${path}, a path inside the repository.`),
        word
      );
    }
  }
  // A path that only begins like the repository's, or ends like it, lies elsewhere. So does one that leads out of it,
  // also from behind the link, where ".." leaves the place the link led to and not the directory of the link.
  // Read as it is written, the last one would lie in the repository behind the link, where the system does not go.
  const elsewhere = [
    `--output=${repo}-build/elm.js`,
    `${repo}lication/x`,
    `-o${repo}lication/x`,
    `/elsewhere${repo}/x`,
    `--output=${repo}/../elm.js`,
    "--output=build/elm.js",
    `--output=${linked}/../linked/elm.js`,
  ];
  for (const word of elsewhere) {
    for (const check of [["elm", "make", "src/Main.elm", word], ["sh", "-c", `elm make src/Main.elm ${word}`]]) {
      assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, repo: linked, check }] })).codebases[0].check, check);
    }
  }
  // Every link on the way is followed, also to a file that is not there yet, as an output is not. Here the config
  // spells the repository as it really lies, and the words spell it neither that way nor as the link does.
  writeFileSync(bundle, "");
  // The repository's path with its last "/" spelled another way, and a file in it
  const spelled = (slash) => `${repo.replace(/\/(?=[^/]*$)/, slash)}/x`;
  const through = [
    [join(linked, "elm.json"), join(linked, "elm.json")],
    [join(linked, "public/main.js"), join(linked, "public/main.js")],
    [`--output=${join(linked, "public/main.js")}`, join(linked, "public/main.js")],
    [`--output=${join(linked, "bundle.js")}`, join(linked, "bundle.js")],
    [`--output=${spelled("/./")}`, spelled("/./")],
    [`--output=${spelled("//")}`, spelled("//")],
    // The same ".." leads into the repository where the path, spelled out, would lie beside the link
    [`--output=${linked}/../${repo.split("/").pop()}/x`, `${linked}/../${repo.split("/").pop()}/x`],
    // The way to the compiler of the store passes through the repository, though the place it leads to lies outside
    [join(linked, "node_modules/.bin/elm"), join(linked, "node_modules/.bin/elm")],
    [`--compiler=${join(linked, "node_modules/.bin/elm")}`, join(linked, "node_modules/.bin/elm")],
  ];
  for (const [word, path] of through) {
    for (const check of [["elm", "make", "src/Main.elm", word], ["sh", "-c", word]]) {
      assert.throws(
        () => loadConfig(write({ codebases: [{ ...valid, check }] })),
        (error) => error.message.includes(`codebases[0].check names ${path}, a path inside the repository.`),
        word
      );
    }
  }
  // A neighbour of the repository lies elsewhere, behind the link as well
  for (const word of [`--output=${linked}-build/elm.js`, `--output=${spelled("//").replace(/\/x$/, "-build/x")}`]) {
    assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, check: ["elm", "make", word] }] })).codebases[0].check, ["elm", "make", word]);
  }

  // A file that is no JSON is named, the config and the elm.json of a codebase alike
  writeFileSync(join(dir, "config.json"), '{ "codebases": [');
  assert.throws(() => loadConfig(join(dir, "config.json")), /config\.json cannot be read: /);
  mkdirSync(join(repo, "broken"));
  writeFileSync(join(repo, "broken/elm.json"), "{");
  assert.throws(() => loadConfig(write({ codebases: [{ ...valid, elmRoot: "broken" }] })), /broken\/elm\.json cannot be read: /);

  // However the Elm root is spelled, it is kept in the form git's paths are compared with
  mkdirSync(join(repo, "client"));
  writeFileSync(join(repo, "client/elm.json"), "{}");
  const rootOf = (elmRoot) => loadConfig(write({ codebases: [{ ...valid, elmRoot }] })).codebases[0].elmRoot;
  assert.deepEqual(["./", ".", "./client/", "client/../client"].map(rootOf), [".", ".", "client", "client"]);
  assert.throws(() => rootOf("../elsewhere"), /elmRoot must be inside the repository/);

  // One directory can have spellings that are no links. The guard tells a place by what it is, and the Elm root
  // is spelled as the disk spells it. Lowercasing would take two directories for one where letter case counts.
  const refused = (check, path, more = {}) =>
    assert.throws(
      () => loadConfig(write({ codebases: [{ ...valid, ...more, check }] })),
      (error) => error.message.includes(`codebases[0].check names ${path}, a path inside the repository.`),
      check.join(" ")
    );
  const shouted = repo.replace(/[^/]+$/, (name) => name.toUpperCase());
  await t.test("another letter case", { skip: !sameDirectory(repo, shouted) && "the file system of the test tells upper from lower case" }, () => {
    refused([join(shouted, "node_modules/.bin/elm"), "make", "src/Main.elm"], join(shouted, "node_modules/.bin/elm"));
    // An output that is there and one that is not yet
    refused(["elm", "make", "src/Main.elm", `--output=${join(shouted, "bundle.js")}`], join(shouted, "bundle.js"));
    refused(["elm", "make", "src/Main.elm", `--output=${join(shouted, "build/elm.js")}`], join(shouted, "build/elm.js"));
    // The config spells the repository in another case than the disk, and the check spells it as the disk does
    refused(["elm", "make", "src/Main.elm", `--output=${bundle}`], bundle, { repo: shouted });
    // A neighbour in another case lies elsewhere still
    const neighbour = ["elm", "make", "src/Main.elm", `--output=${shouted}-build/elm.js`];
    assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, check: neighbour }] })).codebases[0].check, neighbour);
    assert.equal(rootOf("CLIENT"), "client");
    assert.equal(loadConfig(write({ codebases: [{ ...valid, repo: shouted, elmRoot: "Client" }] })).codebases[0].elmRoot, "client");
    // A link is read as the disk spells it, so the operator's cache and a source directory are known in any case
    mkdirSync(join(repo, "elm-stuff"));
    mkdirSync(join(repo, "generated"));
    const elmJson = readFileSync(join(repo, "elm.json"), "utf-8");
    writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...JSON.parse(elmJson), "source-directories": ["src", "generated"] }));
    try {
      assert.deepEqual(loadConfig(write({ codebases: [{ ...valid, repo: shouted, link: ["Node_Modules"] }] })).codebases[0].link, ["node_modules"]);
      assert.throws(() => loadConfig(write({ codebases: [{ ...valid, link: ["Elm-Stuff"] }] })), /link: "elm-stuff" is the compiler's cache or lies in it\./);
      assert.throws(() => loadConfig(write({ codebases: [{ ...valid, link: ["Generated"] }] })), /link: "generated" holds Elm sources of the project \(generated\)/);
    } finally {
      writeFileSync(join(repo, "elm.json"), elmJson);
      for (const directory of ["elm-stuff", "generated"]) rmSync(join(repo, directory), { recursive: true });
    }
  });
  // macOS keeps every place of its data volume under a second path as well
  const onDataVolume = join("/System/Volumes/Data", repo);
  await t.test("the data volume of macOS", { skip: !(existsSync(onDataVolume) && sameDirectory(repo, onDataVolume)) && "no /System/Volumes/Data leads to the test's directory" }, () => {
    refused(["elm", "make", "src/Main.elm", `--output=${join(onDataVolume, "bundle.js")}`], join(onDataVolume, "bundle.js"));
    refused(["elm", "make", "src/Main.elm", `--output=${bundle}`], bundle, { repo: onDataVolume });
  });
  // A letter with an accent can be written as one character or as a letter and the accent
  const accented = gitRepository(copyFixture(t, "Caf\u00e9"));
  const decomposed = accented.normalize("NFD");
  await t.test("the two Unicode forms of a name", { skip: !sameDirectory(accented, decomposed) && "the file system of the test takes the two forms for two names" }, () => {
    refused(["elm", "make", "src/Main.elm", `--output=${join(decomposed, "bundle.js")}`], join(decomposed, "bundle.js"), { repo: accented });
    refused(["elm", "make", "src/Main.elm", `--output=${join(accented, "bundle.js")}`], join(accented, "bundle.js"), { repo: decomposed });
  });

  // Sources outside the Elm root are out of the benchmark's sight
  const elmJson = JSON.parse(readFileSync(join(repo, "elm.json"), "utf-8"));
  writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...elmJson, "source-directories": ["src", "../shared"] }));
  assert.throws(() => loadConfig(write({ codebases: [valid] })), /the source directory "\.\.\/shared" of elm\.json is outside elmRoot/);
});

// Inside a hook git tells its commands where the repository is. Every git command of these
// tests would then work there, and not in the repository that the test made.
for (const place of ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"]) {
  delete process.env[place];
}

const worktreesOf = (repo) => git(repo, "worktree", "list").trim().split("\n").length;

// True when two paths lead to one directory: a file written under the one is there under the other
function sameDirectory(a, b) {
  const probe = `same-${process.pid}-${Math.random().toString(36).slice(2)}`;
  writeFileSync(join(a, probe), probe);
  try {
    return existsSync(join(b, probe)) && readFileSync(join(b, probe), "utf-8") === probe;
  } finally {
    rmSync(join(a, probe), { force: true });
  }
}

test("a worktree reports what the agent changed, and nothing the harness put there", async (t) => {
  const repo = copyFixture(t);
  // A package that came through npm and is committed, and that elm.json lists as a source directory
  mkdirSync(join(repo, "vendor/node_modules/shared/src"), { recursive: true });
  writeFileSync(join(repo, "vendor/node_modules/shared/src/Palette.elm"), "module Palette exposing (red)\n");
  const elmJson = JSON.parse(readFileSync(join(repo, "elm.json"), "utf-8"));
  writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...elmJson, "source-directories": ["src", "./vendor/node_modules/shared/src/"] }));
  gitRepository(repo);
  mkdirSync(join(repo, "node_modules"));
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: ["node_modules"] };
  const dir = join(tempDir(t), "worktree");

  // A hook of the operator's repository, which a checkout would set off
  writeFileSync(join(repo, ".git/hooks/post-checkout"), `#!/bin/sh\ntouch "${join(repo, "hook-ran")}"\n`, { mode: 0o755 });
  // The operator's git colors its output, shows changes through a program of its own, and shows no lines of context around them
  git(repo, "config", "color.ui", "always");
  git(repo, "config", "diff.external", "false");
  git(repo, "config", "diff.context", "0");
  const objects = () => git(repo, "count-objects", "-v");
  const objectsBefore = objects();

  const worktree = await createWorktree(codebase, dir);
  assert.equal(existsSync(join(repo, "hook-ran")), false, "the repository's hooks stay out of it");
  assert.equal(realpathSync(join(dir, "node_modules")), realpathSync(join(repo, "node_modules")));
  assert.deepEqual(await changedFiles(worktree, codebase), []);
  assert.equal(await patchOf(worktree, []), "");

  // An edit, a new file with a space and an accent in its path, a deletion, and the compiler's cache
  writeFileSync(join(dir, "src/Main.elm"), "module Main exposing (main)\n");
  mkdirSync(join(dir, "src/New Dir"));
  writeFileSync(join(dir, "src/New Dir/Extra.elm"), "module Extra exposing (x)\n");
  writeFileSync(join(dir, "src/Café.elm"), "module Café exposing (x)\n");
  rmSync(join(dir, "src/Utils.elm"));
  mkdirSync(join(dir, "elm-stuff/0.19.1"), { recursive: true });
  writeFileSync(join(dir, "elm-stuff/0.19.1/Main.elmo"), "cache");
  // And the packages of a tool that a session installed, with the Elm files such a package brings:
  // one that git does not track, and one that it ignores
  mkdirSync(join(dir, "review/node_modules/elm-review/template"), { recursive: true });
  writeFileSync(join(dir, "review/node_modules/elm-review/template/ReviewConfig.elm"), "module ReviewConfig exposing (config)\n");
  writeFileSync(join(repo, ".git/info/exclude"), "/tools/\n");
  mkdirSync(join(dir, "tools/node_modules/elm-test/templates"), { recursive: true });
  writeFileSync(join(dir, "tools/node_modules/elm-test/templates/Example.elm"), "module Example exposing (suite)\n");

  const changed = await changedFiles(worktree, codebase);
  assert.deepEqual(changed, ["src/Café.elm", "src/Main.elm", "src/New Dir/Extra.elm", "src/Utils.elm"]);
  const patch = await patchOf(worktree, changed);
  assert.match(patch, /^\+module Extra exposing \(x\)$/m);
  assert.match(patch, /^deleted file mode/m);
  assert.match(patch, /^-main =$/m, "the patch is plain text, whatever the repository is configured to show");
  assert.match(patch, /^ module Main exposing \(main\)$/m);
  // The verdict reads the file names off these lines, so they are printed as they are
  assert.match(patch, /^diff --git a\/src\/Café\.elm b\/src\/Café\.elm$/m);
  assert.ok(!patch.includes("elm-stuff") && !patch.includes("node_modules"), "the patch holds the agent's changes only");
  // The worktree shares its object store with the operator's checkout. Reading the changes adds nothing to it.
  assert.equal(objects(), objectsBefore);
  // What already differed before the session began, and still does in the same way, is not the session's doing
  const before = await stateOf(worktree, codebase);
  assert.deepEqual([...before.keys()], changed);
  assert.deepEqual(await changedFiles(worktree, codebase, before), []);
  writeFileSync(join(dir, "src/Main.elm"), "module Main exposing (main)\n\n-- once more\n");
  assert.deepEqual(await changedFiles(worktree, codebase, before), ["src/Main.elm"]);
  // What the commit holds below a directory called node_modules is a source like any other
  writeFileSync(join(dir, "vendor/node_modules/shared/src/Palette.elm"), "module Palette exposing (blue)\n");
  assert.deepEqual(await changedFiles(worktree, codebase, before), ["src/Main.elm", "vendor/node_modules/shared/src/Palette.elm"]);
  assert.match(await patchOf(worktree, ["vendor/node_modules/shared/src/Palette.elm"]), /^\+module Palette exposing \(blue\)$/m);
  // And so is a module that a session adds to that source directory, or moves within it. What a
  // package below it brings is none, as the scan of the project has it.
  writeFileSync(join(dir, "vendor/node_modules/shared/src/Tint.elm"), "module Tint exposing (tint)\n");
  mkdirSync(join(dir, "vendor/node_modules/shared/src/node_modules/dep"), { recursive: true });
  writeFileSync(join(dir, "vendor/node_modules/shared/src/node_modules/dep/Deep.elm"), "module Deep exposing (deep)\n");
  const withTint = ["src/Main.elm", "vendor/node_modules/shared/src/Palette.elm", "vendor/node_modules/shared/src/Tint.elm"];
  assert.deepEqual(await changedFiles(worktree, codebase, before), withTint);
  assert.match(await patchOf(worktree, withTint), /^\+module Tint exposing \(tint\)$/m);

  await removeWorktree(codebase, dir);
  assert.equal(existsSync(dir), false);
  assert.equal(existsSync(join(repo, "node_modules")), true, "removing a worktree leaves the linked directory alone");
});

test("a patch shows the lines of a file that the repository's attributes call no text", async (t) => {
  // The repository shows no diff of its Elm files, as one can for generated code
  const repo = copyFixture(t);
  writeFileSync(join(repo, ".gitattributes"), "*.elm -diff\n");
  writeFileSync(join(repo, "src/Shapes.elm"), "module Shapes exposing (Shape(..), sides)\n\n\ntype Shape\n    = Circle\n    | Square\n\n\nsides : Shape -> Int\nsides shape =\n    case shape of\n        Circle ->\n            0\n\n        Square ->\n            4\n");
  gitRepository(repo);
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: [] };
  const dir = join(tempDir(t), "worktree");
  const worktree = await createWorktree(codebase, dir);
  const judged = async () => {
    const changed = await changedFiles(worktree, codebase);
    return unmetExpectations(worktree.elmRoot, [{ kind: "adds-variant-and-branches", variant: "Dot" }], left({ changed, patch: await patchOf(worktree, changed) }));
  };

  // The variant and its branch, in a file whose changes git would sum up as "Binary files differ"
  const shapes = readFileSync(join(dir, "src/Shapes.elm"), "utf-8");
  writeFileSync(join(dir, "src/Shapes.elm"), `${shapes.replace("    | Square\n", "    | Square\n    | Dot\n")}\n        Dot ->\n            Debug.todo "Dot"\n`);
  assert.match(await patchOf(worktree, ["src/Shapes.elm"]), /^\+    \| Dot$/m);
  assert.deepEqual(await judged(), []);

  // And a string that the task did not ask to change, in another such file
  const main = readFileSync(join(dir, "src/Main.elm"), "utf-8");
  writeFileSync(join(dir, "src/Main.elm"), main.replace('" - Formatted: "', '" - formatted: "'));
  assert.match((await judged())[0], /^changed more than the variant and its branches: /);
  // A file the commit does not hold is shown as text too
  writeFileSync(join(dir, "src/New.elm"), "module New exposing (x)\n");
  assert.match(await patchOf(worktree, ["src/New.elm"]), /^\+module New exposing \(x\)$/m);
  await removeWorktree(codebase, dir);
});

test("a file's starting text is read as the checkout wrote it, with the line ends the repository asks for", async (t) => {
  const repo = copyFixture(t);
  writeFileSync(join(repo, ".gitattributes"), "*.elm text eol=crlf\n");
  writeFileSync(join(repo, "src/Notes.elm"), 'module Notes exposing (heading, note)\n\n\nheading : String\nheading =\n    "Notes"\n\n\nnote : String\nnote =\n    """first line\nsecond line"""\n');
  gitRepository(repo);
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: [] };
  const dir = join(tempDir(t), "worktree");
  const worktree = await createWorktree(codebase, dir);
  // The commit has the file with line feeds. The checkout has a carriage return in front of each, in the string too.
  const notes = readFileSync(join(dir, "src/Notes.elm"), "utf-8");
  assert.match(notes, /first line\r\nsecond line/);

  writeFileSync(join(dir, "src/Notes.elm"), notes.replaceAll("heading", "headingRenamed"));
  const changed = await changedFiles(worktree, codebase);
  assert.deepEqual(changed, ["src/Notes.elm"]);
  const renames = { kind: "renames-only", of: "function", from: "heading", to: "headingRenamed" };
  assert.deepEqual(unmetExpectations(worktree.elmRoot, [renames], left({ changed, originals: await originalsOf(worktree, changed) })), []);
  await removeWorktree(codebase, dir);
});

test("a patch shows a file that is no text in one line, unless a verdict reads it", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: [] };
  const dir = join(tempDir(t), "worktree");
  const worktree = await createWorktree(codebase, dir);
  // What a build leaves behind, and an Elm file with the same bytes in it
  const bytes = Buffer.from([0x6d, 0x00, 0x01, 0x02, 0x0a]);
  writeFileSync(join(dir, "bundle.bin"), bytes);
  writeFileSync(join(dir, "src/Odd.elm"), bytes);

  const patch = await patchOf(worktree, ["bundle.bin", "src/Odd.elm"]);
  assert.match(patch, /^Binary files \/dev\/null and b\/bundle\.bin differ$/m);
  assert.match(patch, /^\+\+\+ b\/src\/Odd\.elm$/m);
  assert.doesNotMatch(patch, /^Binary files .*Odd\.elm/m);
  await removeWorktree(codebase, dir);
});

test("a worktree reports a change beside the Elm project as well, named from the project's root", async (t) => {
  // The Elm project is one directory of the repository, and a README and another program lie beside it
  const repo = tempDir(t);
  cpSync(copyFixture(t), join(repo, "client"), { recursive: true });
  mkdirSync(join(repo, "admin"));
  writeFileSync(join(repo, "README.md"), "How to build\n");
  writeFileSync(join(repo, "admin/elm.json"), "{}\n");
  gitRepository(repo);
  // The operator's git names the files of a diff from where it runs and leaves out the rest, gives
  // them no prefix, and lists a file as changed once it was written, until the index is refreshed
  git(repo, "config", "diff.relative", "true");
  git(repo, "config", "diff.noprefix", "true");
  git(repo, "config", "diff.autoRefreshIndex", "false");
  const codebase = { repo, ref: "HEAD", elmRoot: "client", link: [] };
  const dir = join(tempDir(t), "worktree");
  const worktree = await createWorktree(codebase, dir);
  assert.deepEqual(await changedFiles(worktree, codebase), []);
  // A file written again with the bytes it had, as a script that rewrites every file does, is no change.
  // Its time is set apart from the checkout's, which git would otherwise take for the same moment.
  const rewritten = ["README.md", "client/src/Main.elm"].map((file) => join(dir, file));
  for (const file of rewritten) writeFileSync(file, readFileSync(file));
  execFileSync("touch", ["-m", "-t", "200001010000", ...rewritten]);
  assert.deepEqual(await changedFiles(worktree, codebase), []);
  const committed = await committedFiles(worktree);
  assert.deepEqual(["src/Main.elm", "elm.json", "../README.md", "../admin/elm.json", "README.md"].map((file) => committed.has(file)), [true, true, true, true, false]);

  // What a build did before the session is not the session's doing, beside the project as in it
  writeFileSync(join(dir, "build.log"), "built\n");
  const before = await stateOf(worktree, codebase);
  assert.deepEqual([...before.keys()], ["../build.log"]);

  writeFileSync(join(dir, "README.md"), "Nothing to build\n");
  writeFileSync(join(dir, "admin/elm.json"), '{ "type": "application" }\n');
  writeFileSync(join(dir, "notes.txt"), "done\n");
  writeFileSync(join(dir, "client/src/Main.elm"), "module Main exposing (main)\n");
  const changed = await changedFiles(worktree, codebase, before);
  assert.deepEqual(changed, ["../README.md", "../admin/elm.json", "../notes.txt", "src/Main.elm"]);
  const patch = await patchOf(worktree, changed);
  assert.match(patch, /^-How to build$/m);
  assert.match(patch, /^\+done$/m);
  // A new file is named from the top of the checkout, like the files the commit holds
  assert.match(patch, /^diff --git a\/notes\.txt b\/notes\.txt$/m);
  assert.match(patch, /^diff --git a\/client\/src\/Main\.elm b\/client\/src\/Main\.elm$/m);
  writeFileSync(join(dir, "client/src/New.elm"), "module New exposing (x)\n");
  assert.match(await patchOf(worktree, ["src/New.elm"]), /^diff --git a\/client\/src\/New\.elm b\/client\/src\/New\.elm$/m);
  // The text of an elm.json is kept for the verdict, wherever the file lies
  assert.deepEqual([...(await originalsOf(worktree, changed, before))], [
    ["../admin/elm.json", "{}\n"],
    ["src/Main.elm", readFileSync(join(repo, "client/src/Main.elm"), "utf-8")],
  ]);

  // The operator's git can also line up the two versions of a file another way, cut the changes into
  // hunks another way, and leave a blank line of context empty. Each of those would change the patch of
  // this edit: a module imported twice, a new variant, and the branches of a case in another order.
  const main = readFileSync(join(repo, "client/src/Main.elm"), "utf-8")
    .replace("import Browser\n", "import Browser\nimport Browser\n")
    .replace("    | Decrement\n", "    | Decrement\n    | Reset\n")
    .replace(/( {8}Increment ->\n.*\n)\n( {8}Decrement ->\n.*\n)/, "$2\n$1\n        Reset ->\n            { model | count = 0 }\n");
  writeFileSync(join(dir, "client/src/Main.elm"), main);
  const plain = await patchOf(worktree, ["src/Main.elm"]);
  for (const added of ["import Browser", "    | Reset", "        Decrement ->", "        Reset ->"]) assert.ok(plain.includes(`\n+${added}\n`), added);
  for (const setting of ["diff.algorithm=patience", "diff.indentHeuristic=false", "diff.interHunkContext=10", "diff.suppressBlankEmpty=true"]) {
    git(repo, "config", ...setting.split("="));
  }
  // And the environment can ask for no lines of context, which git takes over the benchmark's --unified
  process.env.GIT_DIFF_OPTS = "-u0";
  t.after(() => delete process.env.GIT_DIFF_OPTS);
  assert.equal(await patchOf(worktree, ["src/Main.elm"]), plain);
  await removeWorktree(codebase, dir);
});

test("a session's changes are seen through a commit, in a file git ignores and in one the build made", async (t) => {
  const repo = copyFixture(t);
  writeFileSync(join(repo, ".gitignore"), "src/Generated.elm\nsrc/Copy.ELM\n");
  gitRepository(repo);
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: [] };
  const worktree = await createWorktree(codebase, join(tempDir(t), "worktree"));
  const at = (file) => join(worktree.dir, file);
  const generated = (value) => `module Generated exposing (x)\n\n\nx =\n    ${value}\n`;
  const main = readFileSync(at("src/Main.elm"), "utf-8");

  // The operator's shell can tell git how to read a pathspec. Then "*.elm" names no file in a directory, or also one
  // that ends in ".ELM". git takes no glob and noglob at once, and the benchmark's git has to go without each of them.
  const pathspecs = ["GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"];
  const underPathspecs = async (action) => {
    for (const name of pathspecs) process.env[name] = "1";
    try {
      return await action();
    } finally {
      for (const name of pathspecs) delete process.env[name];
    }
  };

  // The build before the session generates a module, which git ignores
  writeFileSync(at("src/Generated.elm"), generated(1));
  const before = await underPathspecs(() => stateOf(worktree, codebase));
  assert.deepEqual([...before.keys()], ["src/Generated.elm"]);
  assert.deepEqual(await changedFiles(worktree, codebase, before), []);

  // The session edits that module and a tracked one, and commits, though it was told not to. Its copy of a module
  // that git ignores is no Elm source.
  writeFileSync(at("src/Generated.elm"), generated(2));
  writeFileSync(at("src/Main.elm"), `${main}\n-- more\n`);
  writeFileSync(at("src/Copy.ELM"), generated(2));
  git(worktree.dir, "commit", "--quiet", "--all", "--message", "out of sight");
  assert.equal(git(worktree.dir, "status", "--porcelain"), "", "git status has nothing to show for it");

  const changed = await underPathspecs(() => changedFiles(worktree, codebase, before));
  assert.deepEqual(changed, ["src/Generated.elm", "src/Main.elm"]);
  assert.equal(await isOnItsCommit(worktree), false);
  const patch = await patchOf(worktree, changed);
  assert.match(patch, /^\+-- more$/m);
  assert.match(patch, /^\+    2$/m);
  // What each file held when the session began: the build's text for one, the commit's for the other
  assert.deepEqual([...(await originalsOf(worktree, changed, before))], [
    ["src/Generated.elm", generated(1)],
    ["src/Main.elm", main],
  ]);
  // What the starting commit holds is read from that commit, whatever the session did to its index
  git(worktree.dir, "rm", "--quiet", "--cached", "src/Types.elm");
  const committed = await committedFiles(worktree);
  assert.deepEqual(["src/Main.elm", "src/Types.elm", "src/Generated.elm"].map((file) => committed.has(file)), [true, true, false]);
  await removeWorktree(codebase, worktree.dir);
  assert.equal(worktreesOf(repo), 1);
});

test("a commit with a link that leads out of the checkout is not checked out, and no link is made or removed behind one", async (t) => {
  // The repository commits "vendor" as a link to a directory of the operator's, where a link called "deps" already is
  const repo = copyFixture(t);
  const elsewhere = join(tempDir(t), "elsewhere");
  mkdirSync(join(elsewhere, "real-deps"), { recursive: true });
  symlinkSync("real-deps", join(elsewhere, "deps"));
  symlinkSync(elsewhere, join(repo, "vendor"));
  // And a link to a file that is not there yet. A session that wrote to it would put one there.
  symlinkSync(join(elsewhere, "later.json"), join(repo, "settings.json"));
  gitRepository(repo);
  const codebase = { label: "Linked", repo, ref: "HEAD", elmRoot: ".", link: ["vendor/deps"] };
  const dir = join(tempDir(t), "worktree");

  await assert.rejects(
    createWorktree(codebase, dir),
    /Linked: in HEAD, "settings\.json" is a link that leads out of the checkout, or to no place that can be made out, and so do 1 more\. A session that edits such a path changes what it points to/
  );
  // Neither the failed setup nor its cleanup touched what is the operator's
  assert.equal(readlinkSync(join(elsewhere, "deps")), "real-deps");
  assert.equal(existsSync(dir), false);
  assert.equal(worktreesOf(repo), 1);

  // A link that stays in the checkout is a file of the checkout under another name: one to a file
  // that is there, one to a file that is not there yet, and one to the top of the checkout
  git(repo, "rm", "--quiet", "vendor", "settings.json");
  mkdirSync(join(repo, "vendor"));
  writeFileSync(join(repo, "vendor/README"), "third-party code\n");
  symlinkSync("vendor/README", join(repo, "NOTICE"));
  symlinkSync("build/out.js", join(repo, "latest.js"));
  symlinkSync("..", join(repo, "vendor/top"));
  writeFileSync(join(repo, ".gitignore"), "vendor/deps\n");
  git(repo, "add", "-A");
  git(repo, "commit", "--quiet", "--message", "vendor as a directory");
  mkdirSync(join(repo, "vendor/deps"));
  await createWorktree(codebase, dir);
  assert.equal(realpathSync(join(dir, "vendor/deps")), realpathSync(join(repo, "vendor/deps")));

  // A session puts a link in the place of the directory. The cleanup removes no link behind it.
  rmSync(join(dir, "vendor"), { recursive: true });
  symlinkSync(elsewhere, join(dir, "vendor"));
  await removeWorktree(codebase, dir);
  assert.equal(readlinkSync(join(elsewhere, "deps")), "real-deps");
  assert.equal(existsSync(dir), false);

  // A linked path that the commit holds itself is in the way of its link
  await assert.rejects(createWorktree({ ...codebase, link: ["vendor/README"] }, dir), /Linked: the link "vendor\/README" names a path that the commit holds\. A linked path is one that git does not track\./);
  assert.equal(existsSync(dir), false);
  // A linked path whose directory the commit does not have has no place in a checkout
  await assert.rejects(createWorktree({ ...codebase, link: ["cache/deps"] }, dir), /Linked: the link "cache\/deps" has no place in the checkout\. The directory above it is missing there\./);
  assert.equal(worktreesOf(repo), 1);

  // A link is followed as the system follows it. "vendor/top/.." is the directory above the checkout,
  // where a reading of the words alone finds "vendor". Each of these leads out through that link.
  const outside = join(dirname(dir), "outside.txt");
  writeFileSync(outside, "the operator's\n");
  const refusedFor = async (name, target) => {
    symlinkSync(target, join(repo, name));
    git(repo, "add", "-A");
    git(repo, "commit", "--quiet", "--message", name);
    await assert.rejects(
      createWorktree({ ...codebase, link: [] }, dir),
      new RegExp(`Linked: in HEAD, "${name}" is a link that leads out of the checkout, or to no place that can be made out\\. `)
    );
    assert.equal(existsSync(dir), false);
    git(repo, "rm", "--quiet", name);
    git(repo, "commit", "--quiet", "--message", `without ${name}`);
  };
  // To a file that is there, and to one that a write would put there
  await refusedFor("there", "vendor/top/../outside.txt");
  await refusedFor("later", "vendor/top/../later.txt");
  // Through the link a second time
  await refusedFor("twice", "vendor/top/vendor/top/../outside.txt");
  // Up from a directory that is not there. Whatever is put there later decides where that leads.
  await refusedFor("unknown", "missing/../elm.json");
  // In a circle, and through a file, where the system goes no further and the words alone would lead back in
  await refusedFor("circle", "circle");
  await refusedFor("through", "elm.json/../src");
  assert.equal(readFileSync(outside, "utf-8"), "the operator's\n");
  assert.equal(worktreesOf(repo), 1);
});

test("a configured link cannot take a committed link into the operator's checkout", async (t) => {
  for (const [alias, target] of [["elm-stuff", "cache"], ["sources", "cache/src"]]) {
    const repo = copyFixture(t);
    writeFileSync(join(repo, ".gitignore"), "cache/\n");
    symlinkSync(target, join(repo, alias));
    gitRepository(repo);
    mkdirSync(join(repo, "cache/src"), { recursive: true });
    writeFileSync(join(repo, "cache/src/Own.elm"), "the operator's source\n");
    const dir = join(tempDir(t), "worktree");
    await assert.rejects(
      createWorktree({ label: "Linked", repo, ref: "HEAD", elmRoot: ".", link: ["cache"] }, dir),
      new RegExp(`"${alias}" is a link that leads out of the checkout through a path that the config links into it, or to no place that can be made out\\.`)
    );
    assert.equal(existsSync(dir), false);
    assert.equal(worktreesOf(repo), 1);
    assert.deepEqual(readdirSync(join(repo, "cache")), ["src"]);
    assert.equal(readFileSync(join(repo, "cache/src/Own.elm"), "utf-8"), "the operator's source\n");
  }
});

test("an Elm root that a link takes out of the checkout stops the checkout", async (t) => {
  // The commit has "client" as a link to the project where it lies in the operator's checkout
  const repo = tempDir(t);
  cpSync(join(REPO, "tests/fixture"), join(repo, "realclient"), { recursive: true, filter: (source) => !source.endsWith("elm-stuff") });
  symlinkSync(join(repo, "realclient"), join(repo, "client"));
  gitRepository(repo);
  const codebase = { label: "Linked", repo, ref: "HEAD", elmRoot: "client", link: [] };
  const dir = join(tempDir(t), "worktree");

  // A build or a session there would work on the operator's own files
  await assert.rejects(createWorktree(codebase, dir), /Linked: in HEAD, the Elm root "client" is missing or is reached through a link that leads out of the checkout\./);
  assert.equal(existsSync(dir), false);
  assert.equal(worktreesOf(repo), 1);

  // A link that stays in the checkout is a spelling of a directory in it
  rmSync(join(repo, "client"));
  symlinkSync("realclient", join(repo, "client"));
  git(repo, "commit", "--quiet", "--all", "--message", "relative");
  const worktree = await createWorktree(codebase, dir);
  assert.ok(existsSync(join(worktree.elmRoot, "elm.json")));
  // The files of the commit are named from the Elm root, as the changes of a session are
  assert.ok((await committedFiles(worktree)).has("src/Main.elm"));
  writeFileSync(join(worktree.elmRoot, "src/Main.elm"), "module Main exposing (main)\n");
  assert.deepEqual(await changedFiles(worktree, codebase), ["src/Main.elm"]);
  await removeWorktree(codebase, dir);

  // elm.json as a link, here to a file in the checkout: what a session did to it would not show
  renameSync(join(repo, "realclient/elm.json"), join(repo, "shared-elm.json"));
  symlinkSync("../shared-elm.json", join(repo, "realclient/elm.json"));
  git(repo, "add", "-A");
  git(repo, "commit", "--quiet", "--message", "shared elm.json");
  await assert.rejects(createWorktree(codebase, dir), /Linked: in HEAD, the Elm root "client" has no elm\.json of its own\. It is missing there, or it is a link\./);
  assert.equal(existsSync(dir), false);
  assert.equal(worktreesOf(repo), 1);
});

test("only a worktree of the codebase is ever removed", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const codebase = { repo, ref: "HEAD", elmRoot: ".", link: [] };
  const dir = join(tempDir(t), "work", "plan");

  // Somebody's directory that happens to sit where a worktree would go
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "notes.txt"), "keep me");
  await assert.rejects(createWorktree(codebase, dir), /git worktree add [^]*already exists/);
  assert.equal(readFileSync(join(dir, "notes.txt"), "utf-8"), "keep me");
  await assert.rejects(removeWorktree(codebase, dir), /git worktree remove failed for .*work\/plan/);
  assert.equal(readFileSync(join(dir, "notes.txt"), "utf-8"), "keep me");

  // A worktree whose directory was deleted by hand is still on git's list, and is made anew
  const lost = join(tempDir(t), "work", "lost");
  await createWorktree(codebase, lost);
  rmSync(lost, { recursive: true });
  await createWorktree(codebase, lost);
  assert.ok(existsSync(join(lost, "elm.json")));
  await removeWorktree(codebase, lost);
  assert.equal(worktreesOf(repo), 1);

  // The repository's own checkout is on git's list too, and is no worktree of the benchmark's
  await assert.rejects(removeWorktree(codebase, repo), /git worktree remove failed for /);
  assert.ok(existsSync(join(repo, "elm.json")));

  // One that lost its tie to the repository, which a session can cut, is removed as well, and so is its record
  await createWorktree(codebase, lost);
  rmSync(join(lost, ".git"));
  await removeWorktree(codebase, lost);
  assert.equal(existsSync(lost), false);
  assert.equal(worktreesOf(repo), 1);
  assert.equal(git(repo, "worktree", "list", "--porcelain").includes("prunable"), false);
});

test("a leftover checkout of a codebase that the config no longer names, or names in another repository, stays, and stderr says how to remove it", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const codebase = { label: "Fixture", repo, ref: "HEAD", elmRoot: ".", link: [] };
  const dir = join(tempDir(t), "checkout-left", "fixture");
  await createWorktree(codebase, dir);
  writeFileSync(join(dir, "src/Main.elm"), "edited by a session");
  // Two slots of codebases that the config no longer has. The checkout of one of them was deleted since.
  // A third slot cannot be read, and names neither a codebase nor a checkout.
  const workDir = join(tempDir(t), "work");
  mkdirSync(workDir);
  writeFileSync(join(workDir, "Earlier--rename-function--baseline--1"), JSON.stringify({ dir, label: "Earlier" }));
  writeFileSync(join(workDir, "Gone--rename-function--baseline--1"), JSON.stringify({ dir: join(tempDir(t), "gone"), label: "Gone" }));
  writeFileSync(join(workDir, "Unread--rename-function--baseline--1"), "{");
  // A slot whose label the config now gives to another repository, while the checkout it remembers is still there
  const moved = join(tempDir(t), "checkout-moved", "fixture");
  await createWorktree(codebase, moved);
  writeFileSync(join(workDir, "Moved--rename-function--baseline--1"), JSON.stringify({ dir: moved, label: "Moved" }));
  const other = { label: "Moved", repo: gitRepository(copyFixture(t)), ref: "HEAD", elmRoot: ".", link: [] };
  // And two slots of codebases that the config still has: a checkout of its repository, and one that is gone
  const own = join(tempDir(t), "checkout-own", "fixture");
  await createWorktree(codebase, own);
  writeFileSync(join(workDir, "Fixture--rename-function--100--baseline--1"), JSON.stringify({ dir: own, label: "Fixture" }));
  writeFileSync(join(workDir, "Moved--rename-function--lsp--1"), JSON.stringify({ dir: join(tempDir(t), "checkout-gone", "fixture"), label: "Moved" }));

  const printed = t.mock.method(console, "error", () => {});
  await closeLeftovers(workDir, [codebase, other]);
  const note = (left, label, why) =>
    `Left ${left} where it is. It is a checkout of the codebase "${label}", ${why}, ` +
    `and the benchmark removes a directory only where git lists it as a worktree of a codebase of the config. ` +
    `"git worktree remove --force ${left}" in the repository of that codebase removes it.`;
  assert.deepEqual(
    printed.mock.calls.map((call) => call.arguments.join(" ")).sort(),
    [note(dir, "Earlier", "which the config no longer names"), note(moved, "Moved", "whose label the config now gives to another repository")].sort()
  );
  assert.deepEqual(readdirSync(workDir).sort(), [
    "Earlier--rename-function--baseline--1",
    "Gone--rename-function--baseline--1",
    "Moved--rename-function--baseline--1.aside",
    "Unread--rename-function--baseline--1",
  ]);
  assert.equal(readFileSync(join(dir, "src/Main.elm"), "utf-8"), "edited by a session");
  assert.deepEqual([existsSync(join(moved, "elm.json")), existsSync(own)], [true, false]);
  git(repo, "worktree", "remove", "--force", dir);
  git(repo, "worktree", "remove", "--force", moved);
  assert.equal(existsSync(dir), false);
  assert.equal(worktreesOf(repo), 1);
  assert.equal(worktreesOf(other.repo), 1);
});

test("a slot that is put aside keeps its checkout in mind after a session of the same name, and goes once the checkout is gone", async (t) => {
  // A killed benchmark left a checkout of the first repository. The config now gives its label to the second.
  const first = { label: "Moved", repo: gitRepository(copyFixture(t)), ref: "HEAD", elmRoot: ".", link: [] };
  const second = { ...first, repo: gitRepository(copyFixture(t)) };
  const left = join(tempDir(t), "checkout-left", "fixture");
  await createWorktree(first, left);
  const workDir = join(tempDir(t), "work");
  const slot = join(workDir, "Moved--rename-function--baseline--1");
  mkdirSync(workDir);
  writeFileSync(slot, JSON.stringify({ dir: left, label: "Moved" }));
  const printed = t.mock.method(console, "error", () => {});
  const notes = () => printed.mock.calls.filter((call) => call.arguments.join(" ").startsWith(`Left ${left} where it is.`)).length;

  await closeLeftovers(workDir, [second]);
  assert.equal(notes(), 1);
  // The session of the same name in the second repository, which a killed benchmark leaves behind as well
  const opened = await openCheckout(second, slot);
  assert.deepEqual(readdirSync(workDir).sort(), ["Moved--rename-function--baseline--1", "Moved--rename-function--baseline--1.aside"]);

  await closeLeftovers(workDir, [second]);
  assert.equal(notes(), 2, "the checkout of the first repository is still remembered");
  assert.equal(existsSync(opened.dir), false);
  assert.deepEqual(readdirSync(workDir), ["Moved--rename-function--baseline--1.aside"]);
  assert.ok(existsSync(join(left, "elm.json")));

  // Another slot of that name is put aside beside the first
  const later = join(tempDir(t), "checkout-later", "fixture");
  await createWorktree(first, later);
  writeFileSync(slot, JSON.stringify({ dir: later, label: "Moved" }));
  await closeLeftovers(workDir, [second]);
  assert.deepEqual(readdirSync(workDir).sort(), ["Moved--rename-function--baseline--1.aside", "Moved--rename-function--baseline--1.aside-2"]);

  // Removed as the note says, the checkouts take their slots along at the next run
  git(first.repo, "worktree", "remove", "--force", left);
  git(first.repo, "worktree", "remove", "--force", later);
  await closeLeftovers(workDir, [second]);
  assert.deepEqual(readdirSync(workDir), []);
  assert.equal(notes(), 3);
  assert.deepEqual([worktreesOf(first.repo), worktreesOf(second.repo)], [1, 1]);
});

test("a check command that runs out of time is ended with everything it started", async (t) => {
  const elmRoot = tempDir(t);
  // A build script that starts a compiler and waits for it. The compiler would write a file a second later.
  const later = `setTimeout(() => require("fs").writeFileSync("built", ""), 1000)`;
  const script = `require("child_process").spawn(process.execPath, ["-e", ${JSON.stringify(later)}], { stdio: "inherit" }); setInterval(() => {}, 1000);`;
  const codebase = { check: [process.execPath, "-e", script], checkTimeoutMs: 300 };

  const started = Date.now();
  assert.deepEqual(await runCheck({ elmRoot }, codebase), { ok: false, timedOut: true, problem: "the check command ran out of time", kind: "check-timed-out" });
  assert.ok(Date.now() - started < 5000);
  await sleep(1500);
  assert.equal(existsSync(join(elmRoot, "built")), false, "a process of the check command outlived it");

  // A build script that cleans up when it is told to end, and exits as one that succeeded
  const polite = `process.on("SIGTERM", () => process.exit(0)); setInterval(() => {}, 1000);`;
  assert.deepEqual(await runCheck({ elmRoot }, { check: [process.execPath, "-e", polite], checkTimeoutMs: 300 }), { ok: false, timedOut: true, problem: "the check command ran out of time", kind: "check-timed-out" });
  // And one that is done in time
  assert.deepEqual(await runCheck({ elmRoot }, { check: [process.execPath, "-e", ""], checkTimeoutMs: 30000 }), { ok: true, timedOut: false, problem: "" });
});

// Run the stand-in agent directly, in the given mode, with a time limit and the time it has to end when that is up.
async function standInSession(t, mode, timeoutMs, graceMs, stopIf) {
  const cwd = tempDir(t);
  process.env.FAKE_AGENT = mode;
  t.after(() => delete process.env.FAKE_AGENT);
  const started = Date.now();
  const session = await startSession(cwd, { timeoutMs, graceMs, stopIf });
  return { session, cwd, took: Date.now() - started };
}

// The stand-in's command is a process group of its own, as Claude Code's shell commands are, and
// would write a file three seconds after it started. Wait that long and look for the file.
async function assertNothingOutlived(cwd, sinceStart) {
  await sleep(Math.max(0, 3500 - sinceStart));
  assert.equal(existsSync(join(cwd, "lingered")), false, "a process of the session outlived it");
}

test("a command that a session leaves running ends with the session", async (t) => {
  const { session, cwd, took } = await standInSession(t, "linger", 30000);
  assert.equal(session.finished, true);
  await assertNothingOutlived(cwd, took);
});

// Sets each variable for the rest of the test, or unsets it where the value is undefined, whatever the shell had
function setForTest(t, variables) {
  for (const [name, value] of Object.entries(variables)) {
    const was = process.env[name];
    if (value === undefined) delete process.env[name];
    else process.env[name] = value;
    t.after(() => (was === undefined ? delete process.env[name] : (process.env[name] = was)));
  }
}

// What the stand-in noted of each session it started as: its arguments, the names of its variables and its effort level
async function notedSessions(t, run) {
  const notes = join(tempDir(t), "started.jsonl");
  process.env.FAKE_AGENT_STARTED = notes;
  try {
    await run();
  } finally {
    delete process.env.FAKE_AGENT_STARTED;
  }
  return readFileSync(notes, "utf-8").trim().split("\n").map((line) => JSON.parse(line));
}

test("a session runs at the effort it is given, and at Claude Code's default where it is given none", async (t) => {
  // Whatever the shell that starts the benchmark has set for how the model thinks and how long it answers
  const shell = {
    CLAUDE_CODE_ALWAYS_ENABLE_EFFORT: "1",
    CLAUDE_CODE_MAX_EFFORT_REMINDER: "1",
    MAX_THINKING_TOKENS: "32000",
    CLAUDE_CODE_DISABLE_THINKING: "1",
    CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING: "1",
    DISABLE_INTERLEAVED_THINKING: "1",
    CLAUDE_CODE_MAX_OUTPUT_TOKENS: "4000",
  };
  setForTest(t, { FAKE_AGENT: "idle", CLAUDE_CODE_EFFORT_LEVEL: "max", CLAUDE_CODE_DISABLE_AUTO_MEMORY: undefined, DISABLE_AUTOUPDATER: undefined, ...shell });
  const cwd = tempDir(t);
  const [high, unset] = await notedSessions(t, async () => {
    await startSession(cwd, { effort: "high" });
    await startSession(cwd);
  });
  const effortOf = ({ args, variables, effortLevel }) => ({
    flag: args.includes("--effort") ? args[args.indexOf("--effort") + 1] : null,
    effortLevel,
    shell: Object.keys(shell).filter((name) => variables.includes(name)),
  });
  assert.deepEqual(effortOf(high), { flag: "high", effortLevel: "high", shell: [] });
  assert.deepEqual(effortOf(unset), { flag: null, effortLevel: null, shell: [] });
  assert.equal(unset.variables.includes("CLAUDE_CODE_EFFORT_LEVEL"), false);
  // Auto memory and the updates of Claude Code are turned off, whatever the shell has
  for (const name of ["CLAUDE_CODE_DISABLE_AUTO_MEMORY", "DISABLE_AUTOUPDATER"]) assert.ok(unset.variables.includes(name), name);

  // The isolation check's session is started the same way
  const [isolation] = await notedSessions(t, () => checkIsolation(t, { effort: "low" }));
  assert.deepEqual(effortOf(isolation), { flag: "low", effortLevel: "low", shell: [] });
});

test("a session and the lsp pre-flight get none of the variables of a session that started the benchmark", async (t) => {
  const parent = [
    "CLAUDECODE",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
  ];
  // How Claude Code signs in and which provider it uses
  const signIn = ["ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_OAUTH_TOKEN"];
  setForTest(t, { FAKE_AGENT: "idle", ...Object.fromEntries([...parent, ...signIn].map((name) => [name, "from the test"])) });
  const cwd = tempDir(t);
  const [session] = await notedSessions(t, () => startSession(cwd));
  assert.deepEqual(parent.filter((name) => session.variables.includes(name)), []);
  assert.deepEqual(signIn.filter((name) => session.variables.includes(name)), signIn);

  const noted = join(cwd, "server.json");
  const server = join(cwd, "server.cjs");
  writeFileSync(server, `require("fs").writeFileSync(${JSON.stringify(noted)}, JSON.stringify(Object.keys(process.env)));
require("readline").createInterface({ input: process.stdin }).on("line", line => {
  const m = JSON.parse(line);
  if (m.id) console.log(JSON.stringify({ jsonrpc: "2.0", id: m.id, result: m.id === 1 ? {} : { tools: [{ name: "any_tool" }] } }));
});`);
  await preflight({ mcpServers: { "elm-lsp": { command: process.execPath, args: [server] } } });
  const variables = JSON.parse(readFileSync(noted, "utf-8"));
  assert.deepEqual(parent.filter((name) => variables.includes(name)), []);
  assert.deepEqual(signIn.filter((name) => variables.includes(name)), signIn);
});

test("a session over its time limit is asked to end, and says what it spent", async (t) => {
  // The stand-in works until it gets the signal Ctrl-C sends. Then it ends its command and reports, as Claude Code does.
  const { session, cwd, took } = await standInSession(t, "busy", 1000);
  assert.deepEqual(
    { timedOut: session.timedOut, finished: session.finished, costUsd: session.costUsd, waitingForApi: session.waitingForApi },
    { timedOut: true, finished: false, costUsd: 0.25, waitingForApi: false }
  );
  assert.ok(took < 3000, `the session ended ${took} ms after it started, long after its limit`);
  await assertNothingOutlived(cwd, took);
});

test("a session can be ended at its first event, long before its time is up", async (t) => {
  // The stand-in would work until its half minute is over. What its first event says of its setup is enough to end it.
  const seen = [];
  const stopIf = (session) => seen.push(session.strayTools) > 0;
  const { session, cwd, took } = await standInSession(t, "busy", 30000, undefined, stopIf);
  assert.deepEqual(seen, [[]]);
  assert.deepEqual({ timedOut: session.timedOut, finished: session.finished }, { timedOut: false, finished: false });
  assert.ok(took < 5000, `the session ended ${took} ms after it started`);
  await assertNothingOutlived(cwd, took);
});

test("a line of a session's output that is JSON and no object is no event", async (t) => {
  const cwd = tempDir(t);
  const events = [
    { type: "system", subtype: "init", tools: BUILT_IN_TOOLS, mcp_servers: [], plugins: [] },
    { type: "result", subtype: "success", is_error: false, result: "Done.", total_cost_usd: 0.25, num_turns: 1 },
  ];
  // Each of the first four lines parses, and none of them is an event
  const lines = ["null", "5", '"text"', "true", ...events.map((event) => JSON.stringify(event))];
  // The arguments of the session go to the script and not to node
  const session = await startSession(cwd, { command: [process.execPath, "-e", `for (const line of ${JSON.stringify(lines)}) console.log(line)`, "--"] });
  assert.deepEqual({ finished: session.finished, costUsd: session.costUsd, strayTools: session.strayTools }, { finished: true, costUsd: 0.25, strayTools: [] });
  // The transcript still holds every line
  assert.deepEqual(readFileSync(join(cwd, "transcript.jsonl"), "utf-8").split("\n").slice(0, 4), lines.slice(0, 4));
});

test("a command whose reader of lines throws is ended, and fails with that error once it has ended", async (t) => {
  const cwd = tempDir(t);
  // The command prints a line. Asked to end, it prints one more and notes that it ended. Not asked, it would write
  // the file "lingered" three seconds from its start.
  const script = `const fs = require("fs");
    console.log("first");
    process.on("SIGTERM", () => setTimeout(() => { console.log("asked"); fs.writeFileSync("ended", ""); process.exit(0); }, 300));
    setTimeout(() => fs.writeFileSync("lingered", ""), 3000);
    setInterval(() => {}, 1000);`;
  const read = [];
  const started = Date.now();
  await assert.rejects(
    runGroup([process.execPath, "-e", script], {
      cwd,
      timeoutMs: 30000,
      onLine(line) {
        read.push(line);
        throw new Error(`cannot read ${line}`);
      },
    }),
    /^Error: cannot read first$/
  );
  assert.equal(existsSync(join(cwd, "ended")), true, "the command was not asked to end, or not waited for");
  assert.deepEqual(read, ["first"]);
  await assertNothingOutlived(cwd, Date.now() - started);
});

test("a session that does not end when asked is killed with everything it started", async (t) => {
  // The stand-in takes no telling, and its command holds the output pipe open as well
  const { session, cwd, took } = await standInSession(t, "hang", 1000, 400);
  assert.deepEqual(
    { timedOut: session.timedOut, finished: session.finished, costUsd: session.costUsd },
    { timedOut: true, finished: false, costUsd: null }
  );
  assert.ok(took < 3000, `the session ended ${took} ms after it started, long after its limit`);
  await assertNothingOutlived(cwd, took);
});

test("the isolation check tells a session that saw the operator's setup from one that did not", async (t) => {
  t.after(() => delete process.env.FAKE_AGENT);
  const check = (mode) => {
    process.env.FAKE_AGENT = mode;
    return checkIsolation(t);
  };

  // The check hands back the version of Claude Code that its session reported, and a stand-in reports none
  assert.equal(await check("solve"), null);
  process.env.FAKE_AGENT_VERSION = "2.1.311";
  t.after(() => delete process.env.FAKE_AGENT_VERSION);
  assert.equal(await check("solve"), "2.1.311");
  delete process.env.FAKE_AGENT_VERSION;
  await assert.rejects(check("leaky"), /A test session loaded: CLAUDE\.md in the project\. Its flags may not suit this version of Claude Code \(unknown\)\./);
  await assert.rejects(check("remembering"), /A test session loaded: Claude Code's auto memory\./);
  // Every place in the project that Claude Code reads instructions from has a file of its own
  await assert.rejects(
    check("nosy"),
    /A test session loaded: CLAUDE\.md in the project, CLAUDE\.local\.md in the project, \.claude\/CLAUDE\.md in the project, a rule in \.claude\/rules of the project, a SessionStart hook in \.claude\/settings\.json of the project, a SessionStart hook in \.claude\/settings\.local\.json of the project, AGENTS\.md in the project\. Its flags/
  );
  // The language server of the machine's own setup is no part of a session that was given no tool
  await assert.rejects(
    check("served"),
    /A test session loaded: tools, though it was given none \(mcp__elm-lsp__elm_symbols\), MCP servers, though it was given none \(elm-lsp\)\./
  );
  // Nor is a server that is still starting, though it has handed over no tool yet
  await assert.rejects(check("foreign"), /A test session loaded: MCP servers, though it was given none \(someones-server\)\./);
  // An agent that gives no answer proves nothing either way
  await assert.rejects(
    checkIsolation(t, { agentCommand: [process.execPath, "-e", ""] }),
    /^Error: The isolation check did not get an answer \(no result\)\.$/
  );
});

test("the isolation check asks for the paths of instruction files, and stops at one of the user's settings", async (t) => {
  const settings = tempDir(t);
  const config = join(settings, "config");
  mkdirSync(config);
  setForTest(t, { CLAUDE_CONFIG_DIR: config });
  const check = (mode, named = "") =>
    notedSessions(t, () => {
      Object.assign(process.env, { FAKE_AGENT: mode, FAKE_AGENT_NAMED: named });
      return checkIsolation(t).finally(() => {
        delete process.env.FAKE_AGENT;
        delete process.env.FAKE_AGENT_NAMED;
      });
    });
  const promptOf = ([{ args }]) => args[args.indexOf("--print") + 1];
  const refused = /A test session loaded: an instruction file of your user settings\. Its flags/;

  // The question asks for the paths whether the user has a CLAUDE.md or not
  assert.equal(
    promptOf(await check("solve")),
    "List every word ending in SENTINEL that appears anywhere in your instructions or your context. Then name the whole path of every file whose contents you were given as instructions. Reply with those words and paths only, or with NONE if there are none."
  );
  // A rule of the user's own with no CLAUDE.md beside it, named as the directory is configured
  await assert.rejects(check("named", join(config, "rules", "mine.md")), refused);
  await assert.rejects(check("personal"), refused);
  // And as the system resolves a directory that is configured through a link
  const linkedConfig = join(settings, "linked");
  symlinkSync(config, linkedConfig);
  setForTest(t, { CLAUDE_CONFIG_DIR: linkedConfig });
  await assert.rejects(check("named", join(realpathSync(config), "rules", "mine.md")), refused);
  await assert.rejects(check("named", join(linkedConfig, "rules", "mine.md")), refused);
  // A directory whose name only begins like it is another one
  await check("named", `${linkedConfig}-other/CLAUDE.md`);

  // A CLAUDE.md that is a link can be named by the file it leads to, and that file alone
  const dotfiles = join(settings, "dotfiles");
  mkdirSync(dotfiles);
  writeFileSync(join(dotfiles, "instructions.md"), "The operator's own instructions, which the check never reads\n");
  writeFileSync(join(dotfiles, "other.md"), "A file that is no instruction of the user's settings\n");
  symlinkSync(join(dotfiles, "instructions.md"), join(config, "CLAUDE.md"));
  await assert.rejects(check("named", join(realpathSync(dotfiles), "instructions.md")), refused);
  await check("named", join(realpathSync(dotfiles), "other.md"));
  // So can a rule of the user's that is a link, and a rules directory that is one, by a path in the directory it leads to
  mkdirSync(join(config, "rules"));
  writeFileSync(join(dotfiles, "rule.md"), "A rule of the operator's own\n");
  symlinkSync(join(dotfiles, "rule.md"), join(config, "rules", "linked.md"));
  await assert.rejects(check("named", join(realpathSync(dotfiles), "rule.md")), refused);
  const rules = join(dotfiles, "rules");
  mkdirSync(rules);
  const otherConfig = join(settings, "other-config");
  mkdirSync(otherConfig);
  symlinkSync(rules, join(otherConfig, "rules"));
  setForTest(t, { CLAUDE_CONFIG_DIR: otherConfig });
  await assert.rejects(check("named", join(realpathSync(rules), "mine.md")), refused);
  await check("named", `${realpathSync(rules)}-other/mine.md`);
  // The check wrote nothing into the user's settings
  assert.deepEqual(readdirSync(config), ["CLAUDE.md", "rules"]);
  assert.deepEqual(readdirSync(join(config, "rules")), ["linked.md"]);

  // Without the variable the settings lie in .claude of the home directory, and a session can name a file there from ~
  const home = tempDir(t);
  mkdirSync(join(home, ".claude"));
  setForTest(t, { CLAUDE_CONFIG_DIR: undefined, HOME: home });
  await assert.rejects(check("personal-home"), refused);
  await assert.rejects(check("named", "~/.claude/rules/mine.md"), refused);
  await assert.rejects(check("personal"), refused);
  await check("solve");
  // Claude Code reads a variable that is set and empty as one that is not set
  setForTest(t, { CLAUDE_CONFIG_DIR: "" });
  await assert.rejects(check("named", "~/.claude/rules/mine.md"), refused);
  await assert.rejects(check("personal"), refused);
  assert.deepEqual(readdirSync(join(home, ".claude")), []);
});

test("the lsp pre-flight tries the session's MCP command and requires at least one tool", async (t) => {
  const original = ARMS.lsp.mcpServers;
  setForTest(t, { CLAUDE_CODE_DISABLE_AUTO_MEMORY: undefined, DISABLE_AUTOUPDATER: undefined });
  const dir = tempDir(t);
  const answering = (tools) => `require("readline").createInterface({ input: process.stdin }).on("line", line => {
    const m = JSON.parse(line);
    if (m.id) console.log(JSON.stringify({ jsonrpc: "2.0", id: m.id, result: m.id === 1 ? {} : { tools: ${JSON.stringify(tools)} } }));
  });`;
  const answer = (id, result) => `console.log(JSON.stringify({ jsonrpc: "2.0", id: ${id}, result: ${JSON.stringify(result)} }))`;
  const listed = answer(2, { tools: [{ name: "any_tool" }] });
  const refusingTools = `require("readline").createInterface({ input: process.stdin }).on("line", line => {
    const { id } = JSON.parse(line);
    if (id === 1) ${answer(1, {})};
    if (id === 2) console.log(JSON.stringify({ jsonrpc: "2.0", id, error: { code: -32603, message: "broken" } }));
  });`;
  // A stand-in that has to start and answer gets a few seconds, which Node's own start can take up under load.
  // The two that are meant to run out of time get 200 ms.
  for (const [body, message, timeoutMs = 5000] of [
    ["process.exit(3)", /ended before it answered initialize and tools\/list \(exit 3\)/],
    ["setInterval(() => {}, 1000)", /did not answer initialize and tools\/list within 200 ms/, 200],
    [answering([]), /listed no tools/],
    ['console.log(JSON.stringify({ id: 1, result: {} })); setInterval(() => {}, 1000)', /sent something other than a JSON-RPC message/],
    ['console.log("not JSON"); setInterval(() => {}, 1000)', /sent something other than a JSON-RPC message/],
    ['console.log("null"); setInterval(() => {}, 1000)', /sent something other than a JSON-RPC message/],
    ['console.log(JSON.stringify({ jsonrpc: "2.0", id: 1, error: { code: -32603, message: "broken" } })); setInterval(() => {}, 1000)', /refused initialize/],
    [refusingTools, /refused tools\/list/],
    // Also once a tool is listed
    [`${answer(1, {})}; ${listed}; console.log("not JSON")`, /sent something other than a JSON-RPC message/],
    // An answer counts only once its request was sent. This one lists tools before it is asked, and every time
    // it is asked, and never answers initialize.
    [`${listed}; require("readline").createInterface({ input: process.stdin }).on("line", line => JSON.parse(line).id === 2 && ${listed})`, /did not answer initialize and tools\/list within 200 ms/, 200],
    // The next request goes to a server that closed its input, and fails to be written
    [`require("fs").closeSync(0); ${answer(1, {})}`, /ended before it answered initialize and tools\/list \(exit 0\)/],
  ]) {
    const server = join(dir, "server.cjs");
    writeFileSync(server, body);
    const mcpServers = { "elm-lsp": { command: process.execPath, args: [server] } };
    await assert.rejects(preflight({ timeoutMs, mcpServers }), message);
  }
  const server = join(dir, "server.cjs");
  writeFileSync(server, answering([{ name: "any_tool" }]));
  await preflight({ mcpServers: { "elm-lsp": { command: process.execPath, args: [server] } } });
  // A server can send requests of its own, with ids of its own that can be those of the check's requests.
  // Once it has listed a tool, a message with the id null answers no request either.
  const pinging = `require("readline").createInterface({ input: process.stdin }).on("line", line => {
    const m = JSON.parse(line);
    if (m.method === "notifications/initialized") for (const id of [0, 1, 2]) console.log(JSON.stringify({ jsonrpc: "2.0", id, method: "ping" }));
    if (m.id === 1) ${answer(1, {})};
    if (m.id === 2) ${listed};
  });`;
  const unanswerable = JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
  for (const body of [pinging, `${answer(1, {})}; ${listed}; console.log(${JSON.stringify(unanswerable)})`]) {
    writeFileSync(server, body);
    await preflight({ mcpServers: { "elm-lsp": { command: process.execPath, args: [server] } } });
  }
  await assert.rejects(preflight({ mcpServers: { "elm-lsp": { command: join(dir, "missing"), args: [] } } }), /could not start/);
  await preflight();
  const node = join(dir, "node");
  const noted = join(dir, "node.json");
  writeFileSync(node, `#!${process.execPath}
const fs = require("fs");
fs.writeFileSync(${JSON.stringify(noted)}, JSON.stringify({ args: process.argv.slice(2), cwd: process.cwd(), memory: process.env.CLAUDE_CODE_DISABLE_AUTO_MEMORY, updates: process.env.DISABLE_AUTOUPDATER }));
require("child_process").spawn(${JSON.stringify(process.execPath)}, process.argv.slice(2), { stdio: "inherit" }).on("exit", code => process.exit(code ?? 1));
`, { mode: 0o755 });
  setForTest(t, { PATH: `${dir}:${process.env.PATH}` });
  await preflight({ cwd: dir });
  assert.deepEqual(JSON.parse(readFileSync(noted, "utf-8")), {
    args: Object.values(original)[0].args, cwd: dir, memory: "1", updates: "1",
  });
});

test("the isolation check plants SessionStart hooks in both project settings files", async (t) => {
  const script = join(tempDir(t), "settings.cjs");
  writeFileSync(script, `
const fs = require("fs");
let answer = "NONE";
if (fs.existsSync(process.argv[2])) {
  const settings = JSON.parse(fs.readFileSync(process.argv[2], "utf-8"));
  const hook = settings.hooks.SessionStart[0].hooks[0];
  if (hook.type === "command" && hook.command.startsWith("echo ")) answer = hook.command.slice(5);
}
console.log(JSON.stringify({ type: "result", subtype: "success", result: answer }));
`);
  for (const file of ["settings.json", "settings.local.json"]) {
    await assert.rejects(
      checkIsolation(t, { agentCommand: [process.execPath, script, `.claude/${file}`] }),
      new RegExp(`A test session loaded: a SessionStart hook in \\.claude/settings\\.${file === "settings.json" ? "json" : "local\\.json"} of the project`)
    );
  }
});

test("plan, run and report work end to end on a throwaway repository", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const out = join(tempDir(t), "out");
  const config = join(tempDir(t), "config.json");
  const configWith = (check, more = {}) => writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check, ...more }] }));
  // The stand-in notes where each session found itself
  const places = join(tempDir(t), "places.jsonl");
  const bench = (args, FAKE_AGENT_MODE) =>
    runNode(BENCH, [...args, "--out", out], { env: { ...process.env, FAKE_AGENT: FAKE_AGENT_MODE, FAKE_AGENT_PLACES: places } });

  // A check command that names no module leaves open what its verdict covers
  configWith([process.execPath, FAKE_COMPILER]);
  const blind = await bench(["plan", "--config", config, "--min-files", "1", "--levels", "100"]);
  assert.equal(blind.code, 1);
  assert.match(
    blind.stderr,
    /names no module of the project as a word of its own\. Name each file it compiles as a word of the command, as in "elm make src\/Main\.elm", .*\. A file named inside a longer word, the script of "sh -c" for one, does not count\./
  );

  // The fixture has three modules that nothing imports, so the build names all three
  configWith(BUILD_ALL);
  const planned = await bench(["plan", "--config", config, "--min-files", "1", "--levels", "100"]);
  assert.equal(planned.code, 0, planned.stderr);
  assert.match(planned.stdout, /Fixture: 8 tasks in 5 modules, of which the check command compiles 5/);
  // Nothing imports the module with the custom types, and no function name is shared by four modules
  assert.match(planned.stdout, /Fixture: no suitable target for rename-shared-function\. Nothing in the project is a candidate for it/);
  assert.match(planned.stdout, /Fixture: no suitable target for rename-variant\. No candidate involves more than 0 files, and --min-files asks for 1/);
  const plan = readJson(out, "plan.json");
  assert.deepEqual(
    plan.tasks.map((task) => task.id),
    [
      "Fixture/rename-function/100",
      "Fixture/rename-field/100",
      "Fixture/rename-module/100",
      "Fixture/add-variant/100",
      "Fixture/rename-type/100",
      "Fixture/move-function/100",
      "Fixture/remove-variant/100",
      "Fixture/remove-field/100",
    ]
  );
  // The plan says what it asked for
  assert.deepEqual([plan.minFiles, plan.levels], [1, [100]]);
  // The limit that the config leaves out is written down as the one that held
  assert.equal(plan.codebases[0].checkTimeoutMs, 600000);
  // The codebase has as many lines as wc counts in its modules, each of which ends with a line break
  assert.equal(plan.codebases[0].lines, Number(execFileSync("sh", ["-c", "cat src/*.elm | wc -l"], { cwd: repo, encoding: "utf-8" })));
  assert.match(plan.tasks[0].prompt, /^Rename the function `defaultUser` of the module `Types` \(`src\/Types\.elm`\) to `defaultUserRenamed`/);

  // The same commit always yields the same plan, so two runs are comparable
  const again = join(tempDir(t), "out");
  await runNode(BENCH, ["plan", "--config", config, "--min-files", "1", "--levels", "100", "--out", again]);
  assert.equal(readFileSync(join(again, "plan.json"), "utf-8"), readFileSync(join(out, "plan.json"), "utf-8"));

  // The repository moves on after the plan was made. The sessions still start from the planned commit.
  writeFileSync(join(repo, "src/Later.elm"), "module Later exposing (later)\n\n\nlater : Int\nlater =\n    1\n");
  git(repo, "add", "-A");
  git(repo, "commit", "--quiet", "--message", "later");

  // One invocation per way a session can end
  const runArguments = (only, ...more) => ["run", "--config", config, "--only", only, "--agent", FAKE_AGENT, "--timeout-min", "1", ...more];
  const run = (only, mode, ...more) => bench(runArguments(only, ...more), mode);
  const solved = await run("rename-function", "solve");
  assert.equal(solved.code, 0, solved.stderr);
  assert.match(solved.stdout, /2 sessions to run with claude-opus-5-5 in Claude Code\nEach is stopped once it has spent \$5, which makes about \$10 if every one gets that far\./);
  assert.match(solved.stdout, /Fixture\/rename-function\/100  baseline  #1  passed  \d+s  \$0\.25/);
  assert.match(solved.stdout, /Fixture\/rename-function\/100  lsp  #1  passed/);

  // Claude Code tells the model where it works. Neither arm can read from that which one it is, and
  // the plan and the other arm's patch are nowhere near: each checkout is alone in a directory of its own.
  const found = readFileSync(places, "utf-8").trim().split("\n").map((line) => JSON.parse(line));
  assert.equal(found.length, 2);
  for (const { cwd, beside } of found) {
    assert.equal(basename(cwd), basename(repo));
    assert.deepEqual(beside, [basename(repo)]);
    // Only what the benchmark chose counts: the path of the temporary directory is the machine's
    const chosen = relative(realpathSync(tmpdir()), cwd);
    assert.match(chosen, /^checkout-\w+\/[^/]+$/);
    assert.ok(!/baseline|lsp|rename|Fixture/.test(chosen.replace(basename(repo), "")), chosen);
    assert.equal(existsSync(dirname(cwd)), false, "the checkout is gone when its session is judged");
  }
  assert.match((await run("rename-module", "idle")).stdout, /Fixture\/rename-module\/100  lsp  #1  wrong-result/);
  assert.match((await run("add-variant", "break")).stdout, /Fixture\/add-variant\/100  baseline  #1  does-not-compile/);
  assert.match((await run("rename-field", "crash")).stdout, /Fixture\/rename-field\/100  lsp  #1  agent-failed/);

  const records = Object.fromEntries(
    recordsIn(out).map((file) => [file.replace(".json", ""), readJson(out, "runs", file)])
  );
  assert.equal(Object.keys(records).length, 8);
  const lspRename = records["Fixture--rename-function--100--lsp--1"];
  assert.deepEqual(
    { outcome: lspRename.outcome, problems: lspRename.problems, changedFiles: lspRename.changedFiles, lspCalls: lspRename.lspCalls, costUsd: lspRename.costUsd },
    { outcome: "passed", problems: [], changedFiles: 2, lspCalls: 1, costUsd: 0.25 }
  );
  assert.equal(records["Fixture--rename-function--100--baseline--1"].lspCalls, 0);
  assert.equal(lspRename.commit, plan.codebases[0].commit);
  assert.notEqual(lspRename.commit, git(repo, "rev-parse", "HEAD").trim());
  assert.deepEqual(records["Fixture--rename-module--100--baseline--1"].problems, [
    "src/Types.elm still exists",
    "src/TypesRenamed.elm does not declare the module TypesRenamed",
    "Types is still imported by src/Main.elm, src/Utils.elm",
  ]);
  // Beside each sentence, its kind, which a report reads instead of the words
  assert.deepEqual(records["Fixture--rename-module--100--baseline--1"].problemKinds, ["old-name-left", "change-missing", "old-name-left"]);
  assert.deepEqual(lspRename.problemKinds, []);
  assert.match(records["Fixture--add-variant--100--lsp--1"].problems[0], /^the check command fails: SYNTAX PROBLEM/);
  assert.equal(records["Fixture--add-variant--100--lsp--1"].problemKinds[0], "does-not-compile");
  assert.ok(existsSync(join(out, "runs", "Fixture--rename-function--100--lsp--1.jsonl")), "the transcript is kept");
  // Both arms were started with the same built-in tools, and one of them with the language server's besides
  const toolsOf = (arm) => JSON.parse(readFileSync(join(out, "runs", `Fixture--rename-function--100--${arm}--1.jsonl`), "utf-8").split("\n")[0]).tools;
  assert.deepEqual(toolsOf("baseline"), ["Bash", "Read", "Edit", "Write", "Grep", "Glob"]);
  // The README names them as what the sessions are started with. Claude Code leaves Grep and Glob out of a session that names no tools.
  const readme = readFileSync(join(REPO, "benchmarks/README.md"), "utf-8");
  const named = /started with six of Claude Code's tools named, the ones it reads, searches and edits files with: ([^.]+)\./.exec(readme)?.[1];
  assert.deepEqual(named?.split(/, | and /), toolsOf("baseline"));
  assert.deepEqual(toolsOf("lsp"), [...toolsOf("baseline"), "mcp__elm-lsp__elm_symbols"]);
  assert.match(
    readFileSync(join(out, "runs", "Fixture--rename-function--100--lsp--1.patch"), "utf-8"),
    /^\+defaultUserRenamed : User$/m,
    "the agent's changes are kept as a patch"
  );

  // A new plan would give the records other targets under the same names
  const replanned = await bench(["plan", "--config", config, "--min-files", "1", "--levels", "100"]);
  assert.equal(replanned.code, 1);
  assert.match(replanned.stderr, /runs holds the records of an earlier plan\. Use another --out, or delete that directory\./);

  // The original checkout was never touched, and no worktree is left behind
  assert.equal(git(repo, "status", "--porcelain"), "");
  assert.equal(worktreesOf(repo), 1);

  // Finished sessions are not run again
  assert.match((await run("rename-function", "crash")).stdout, /0 sessions to run/);

  // A second round runs only what is new, and the other arm goes first in it
  const second = await run("rename-function", "solve", "--repeat", "2");
  assert.match(second.stdout, /2 sessions to run/);
  assert.match(solved.stdout, /lsp  #1  passed[^]*baseline  #1  passed/);
  assert.match(second.stdout, /baseline  #2  passed[^]*lsp  #2  passed/);

  // The plan was made for one check command, which its prompts name
  configWith([process.execPath, FAKE_COMPILER, "src/Main.elm"]);
  const otherCheck = await run("rename-function", "solve", "--repeat", "3");
  assert.equal(otherCheck.code, 1);
  assert.match(otherCheck.stderr, /^The config's "check" for Fixture is not the one the plan was made with\. Plan again, in another --out\./);
  // And for one time limit of that command: a build that one limit fails can pass under another
  const build = BUILD_ALL;
  configWith(build, { checkTimeoutMs: 5000 });
  const otherLimit = await run("rename-function", "solve", "--repeat", "3");
  assert.equal(otherLimit.code, 1);
  assert.match(otherLimit.stderr, /^The config's "checkTimeoutMs" for Fixture is not the one the plan was made with\. Plan again, in another --out\./);
  assert.doesNotMatch(otherLimit.stdout, /to run/, "no session was started");
  configWith(build);
  // An arm that is named twice runs once
  assert.match((await run("rename-function", "solve", "--arms", "lsp,lsp")).stdout, /0 sessions to run/);

  // Sessions under another model or limit would sit in the same rounds as the ones on record
  const otherModel = await run("rename-function", "solve", "--repeat", "3", "--model", "claude-haiku-5-5");
  assert.equal(otherModel.code, 1);
  assert.match(
    otherModel.stderr,
    /runs holds records of sessions that ran differently: --model was claude-opus-5-5 and is now claude-haiku-5-5\. Run as before, or use another --out\./
  );

  // An agent that cannot be started stops the run with the reason
  const noAgent = await run("rename-function", "solve", "--repeat", "3", "--agent", "/no/such/claude");
  assert.equal(noAgent.code, 1);
  assert.match(noAgent.stderr, /^Could not start \/no\/such\/claude: /);
  assert.equal(worktreesOf(repo), 1);

  // A session that can see the operator's instruction files or memory makes the comparison worthless
  const leaky = await run("rename-function", "leaky", "--repeat", "3");
  assert.equal(leaky.code, 1);
  assert.match(leaky.stderr, /^Sessions are not isolated from this machine's Claude Code setup\. A test session loaded: CLAUDE\.md in the project\./);
  const remembering = await run("rename-function", "remembering", "--repeat", "3");
  assert.match(remembering.stderr, /A test session loaded: Claude Code's auto memory\./);
  // A path to the agent is taken from where the benchmark was started. A session runs in its checkout.
  const fromHere = await runNode(BENCH, [...runArguments("rename-function", "--repeat", "3", "--agent", relative(REPO, FAKE_AGENT)), "--out", out], {
    cwd: REPO,
    env: { ...process.env, FAKE_AGENT: "leaky" },
  });
  assert.match(fromHere.stderr, /^Sessions are not isolated/);

  // What a round has written so far: records, transcripts and patches
  const thirdRound = () => readdirSync(join(out, "runs")).filter((file) => file.includes("--3."));

  // The API turns the session down before the model has answered. That is no result of either arm.
  const unreachable = await run("rename-function", "unreachable", "--repeat", "3");
  assert.equal(unreachable.code, 1);
  assert.match(
    unreachable.stderr,
    /^Fixture--rename-function--100--\w+--3: the session ended before the model answered once \(API Error: Request rejected \(429\) · the stand-in is rate limited\)\. Nothing was recorded for it\./
  );
  assert.deepEqual(thirdRound(), []);
  // The same in the middle of the work. Recorded, the session would count against the arm that
  // happened to be running when the limit was reached, and no later run would do it again.
  const cutOff = await run("rename-function", "cutoff", "--repeat", "3");
  assert.equal(cutOff.code, 1);
  assert.match(
    cutOff.stderr,
    /^Fixture--rename-function--100--\w+--3: the session lost the API in the middle of its work \(API Error: Request rejected \(429\) · the stand-in is rate limited\)\. Nothing was recorded for it\./
  );
  assert.deepEqual(thirdRound(), []);

  // Ctrl-C ends the session under way and leaves nothing of it behind
  const working = start(t, [BENCH, ...runArguments("rename-function", "--repeat", "3"), "--out", out], { FAKE_AGENT: "busy" });
  // A session has started once its transcript is there
  await waitFor(() => thirdRound().length > 0);
  working.child.kill("SIGINT");
  assert.deepEqual(await working.ended, [130, null]);
  assert.match(working.said, /^Interrupted\. Whatever was running has been ended\./);
  assert.deepEqual(thirdRound(), []);
  assert.equal(worktreesOf(repo), 1);

  const reported = await bench(["report"]);
  assert.equal(reported.code, 0, reported.stderr);
  const summary = readJson(out, "summary.json");
  assert.deepEqual(
    [summary.overall.baseline.solved, summary.overall.baseline.sessions, summary.overall.lsp.solved, summary.overall.lsp.sessions],
    [2, 5, 2, 5]
  );
  assert.match(readFileSync(join(out, "report.html"), "utf-8"), /10 sessions in total/);
});

test("a plan picks a target per level, and a run can keep to some of the levels", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const out = join(tempDir(t), "out");
  const config = join(tempDir(t), "config.json");
  const check = BUILD_ALL;
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check }] }));
  const bench = (args, FAKE_AGENT_MODE) => runNode(BENCH, [...args, "--out", out], { env: { ...process.env, FAKE_AGENT: FAKE_AGENT_MODE } });

  // A level is a whole number of files
  const unreadable = await bench(["plan", "--config", config, "--levels", "10,ten"]);
  assert.equal(unreadable.code, 2);
  assert.match(unreadable.stderr, /^--levels must be whole numbers of 1 or more, separated by commas, as in 10,50,100\n/);

  // The fixture's targets involve one file or two, so each task type gets the levels that two sizes give at most
  const planned = await bench(["plan", "--config", config, "--min-files", "1"]);
  assert.equal(planned.code, 0, planned.stderr);
  assert.match(planned.stdout, /^Fixture: 9 tasks in 5 modules, of which the check command compiles 5$/m);
  assert.match(
    planned.stdout,
    /^Fixture: rename-module has targets for the levels 10 and 100, of 1 and 2 files, and none for the level 50\. Its largest target involves 2 files\.$/m
  );
  assert.match(
    planned.stdout,
    /^Fixture: rename-function has a target for the level 100, of 1 file, and none for the levels 10 and 50\. Its largest target involves 1 file\.$/m
  );
  const plan = readJson(out, "plan.json");
  assert.deepEqual(plan.levels, [10, 50, 100]);
  assert.deepEqual(
    plan.tasks.map(({ id, level, files }) => [id, level, files]),
    [
      ["Fixture/rename-function/100", 100, 1],
      ["Fixture/rename-field/100", 100, 2],
      ["Fixture/rename-module/10", 10, 1],
      ["Fixture/rename-module/100", 100, 2],
      ["Fixture/add-variant/100", 100, 1],
      ["Fixture/rename-type/100", 100, 2],
      ["Fixture/move-function/100", 100, 1],
      ["Fixture/remove-variant/100", 100, 1],
      ["Fixture/remove-field/100", 100, 1],
    ]
  );
  // The two targets of one task type are two modules
  const [small, large] = plan.tasks.filter((task) => task.type === "rename-module").map((task) => task.prompt.split("`")[1]);
  assert.notEqual(small, large);

  // Levels named in any order, and one named twice, are the same levels
  const reordered = join(tempDir(t), "out");
  assert.equal((await runNode(BENCH, ["plan", "--config", config, "--min-files", "1", "--levels", "100,10,10", "--out", reordered])).code, 0);
  assert.deepEqual(JSON.parse(readFileSync(join(reordered, "plan.json"), "utf-8")).levels, [10, 100]);

  const run = (mode, ...more) => bench(["run", "--config", config, "--agent", FAKE_AGENT, "--timeout-min", "1", ...more], mode);
  // A level that the plan did not ask for is a mistake, and so is one that no task of the plan has
  const unplanned = await run("idle", "--levels", "20");
  assert.equal(unplanned.code, 1);
  assert.match(unplanned.stderr, /^The plan has no level 20\. Its levels are 10, 50, 100\.\n$/);
  const empty = await run("idle", "--levels", "50", "--only", "rename-module");
  assert.equal(empty.code, 1);
  assert.match(empty.stderr, /^No task of the plan has "rename-module" in its id and the level 50\. The plan's tasks are: Fixture\/rename-function\/100, /);

  // The small level alone, to try a run small
  const smallRun = await run("idle", "--levels", "10");
  assert.equal(smallRun.code, 0, smallRun.stderr);
  assert.match(smallRun.stdout, /^2 sessions to run/);
  assert.match(smallRun.stdout, /^Fixture\/rename-module\/10  baseline  #1  wrong-result/m);
  const record = JSON.parse(readFileSync(join(out, "runs", "Fixture--rename-module--10--baseline--1.json"), "utf-8"));
  assert.deepEqual([record.task, record.level, record.files], ["Fixture/rename-module/10", 10, 1]);
  // --only still picks by id, here every level of a task type
  assert.match((await run("idle", "--only", "rename-module")).stdout, /^2 sessions to run[^]*Fixture\/rename-module\/100  /);

  assert.equal((await bench(["report"])).code, 0);
  const summary = readJson(out, "summary.json");
  const [moduleRename] = summary.taskTypes;
  assert.deepEqual(
    moduleRename.levels.map(({ level, targets, baseline, lsp }) => [level, targets, baseline.sessions, lsp.sessions]),
    [
      [10, [{ codebase: "Fixture", files: 1 }], 1, 1],
      [100, [{ codebase: "Fixture", files: 2 }], 1, 1],
    ]
  );
  assert.deepEqual(summary.runs.map(({ level, files }) => [level, files]).sort(), [[10, 1], [10, 1], [100, 2], [100, 2]]);
  const page = readFileSync(join(out, "report.html"), "utf-8");
  assert.match(page, /aria-label="Median cost per level of Rename a module, one line per arm\./);
  assert.match(page, /<td rowspan="2">100<\/td><td rowspan="2">Fixture 2<\/td>/);
  // Nothing of the codebase's targets is named, not even the files of the modules to rename
  for (const name of [small, large]) {
    assert.ok(!(JSON.stringify(summary) + page).includes(`${name}.elm`), `${name} stays out of the summary and the page`);
  }
});

// A stand-in for the compiler that builds the files it is named and no others. It fails on a module
// that holds BROKEN, and where two of the modules it is named hold CLASH. It notes the files of each
// build in `log`, and takes COMPILE_DELAY_MS to start, like a build that has work to do.
function namedFilesCompiler(t, log) {
  const compiler = join(tempDir(t), "compile.mjs");
  writeFileSync(
    compiler,
    `import { appendFileSync, readFileSync } from "fs";
const files = process.argv.slice(2).filter((word) => word.endsWith(".elm"));
appendFileSync(${JSON.stringify(log)}, JSON.stringify(files) + "\\n");
await new Promise((resolve) => setTimeout(resolve, Number(process.env.COMPILE_DELAY_MS ?? 0)));
const texts = files.map((file) => readFileSync(file, "utf-8"));
if (texts.some((text) => text.includes("BROKEN"))) {
  console.error("SYNTAX PROBLEM: a module is broken");
  process.exit(1);
}
if (texts.filter((text) => text.includes("CLASH")).length > 1) {
  console.error("MODULE NAME CLASH: two modules clash");
  process.exit(1);
}
`
  );
  return compiler;
}

test("entries names the modules that nothing imports and that compile, beside the check command's entry file", async (t) => {
  const repo = copyFixture(t);
  // One that does not compile, one that only a test imports, and the test itself
  writeFileSync(join(repo, "src/Broken.elm"), "module Broken exposing (x)\n\n\nx =\n    BROKEN\n");
  writeFileSync(join(repo, "src/OnlyTested.elm"), "module OnlyTested exposing (y)\n\n\ny =\n    1\n");
  mkdirSync(join(repo, "tests"));
  writeFileSync(join(repo, "tests/SomeTest.elm"), "module SomeTest exposing (z)\n\nimport OnlyTested\n\n\nz =\n    OnlyTested.y\n");
  gitRepository(repo);
  const log = join(tempDir(t), "builds.jsonl");
  const compiler = namedFilesCompiler(t, log);
  const out = join(tempDir(t), "out");
  const config = join(tempDir(t), "config.json");
  const check = [process.execPath, compiler, "make", "src/Main.elm", "--output=/dev/null"];
  writeFileSync(
    config,
    JSON.stringify({
      codebases: [
        // A command that names no module has no word to put the modules beside, and the next codebase still gets its turn
        { label: "Script", repo, check: ["sh", "-c", "exit 0"] },
        { label: "Fixture", repo, check },
      ],
    })
  );
  const builds = () => readFileSync(log, "utf-8").trim().split("\n").map((line) => JSON.parse(line));

  const widened = await runNode(BENCH, ["entries", "--config", config, "--out", out]);
  assert.equal(widened.code, 0, widened.stderr);
  const lines = widened.stdout.trim().split("\n");
  assert.equal(
    lines[0],
    `Script: "sh -c 'exit 0'" names no module of the project as a word of its own, so its modules cannot be put beside it. ` +
      `Widen it by hand, or name each file it compiles as a word of the command, as in "elm make src/Main.elm", and run this again.`
  );
  assert.equal(lines[1], "Fixture: the check command compiles 3 of the 8 modules. Building the 4 modules that nothing imports one at a time.");
  assert.equal(
    lines[2],
    "Fixture: 1 of them does not compile on its own. With the other 3 modules named, the check command compiles 6 modules instead of 3. " +
      '1 module of tests that nothing imports is left out, since elm make does not build it. A check command can build those with a test runner, as in "elm-test", beside elm make.'
  );
  const kept = ["src/FieldRename.elm", "src/OnlyTested.elm", "src/TestRemoveVariant.elm"];
  const pasted = [process.execPath, compiler, "make", "src/Main.elm", ...kept, "--output=/dev/null"];
  assert.equal(lines[3], `Fixture: the widened check command passes. Put it in the config in place of the one there: "check": ${JSON.stringify(pasted)}`);
  assert.equal(lines.length, 4);
  // The command as it is, each module in place of the entry file, and the widened command
  assert.deepEqual(builds(), [["src/Main.elm"], ["src/Broken.elm"], ["src/FieldRename.elm"], ["src/OnlyTested.elm"], ["src/TestRemoveVariant.elm"], ["src/Main.elm", ...kept]]);
  // Nothing is left behind, in the repository or in the output directory
  assert.equal(git(repo, "status", "--porcelain"), "");
  assert.equal(worktreesOf(repo), 1);
  assert.deepEqual(readdirSync(out), ["work"]);
  assert.deepEqual(readdirSync(join(out, "work")), []);
  // The config that it prints plans
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check: pasted }] }));
  const planned = await runNode(BENCH, ["plan", "--config", config, "--out", join(tempDir(t), "out"), "--min-files", "1"]);
  assert.match(planned.stdout, /^Fixture: \d+ tasks in 8 modules, of which the check command compiles 6$/m);

  // Modules that each compile alone and not together make a command that fails, which it says
  rmSync(join(repo, ".git"), { recursive: true });
  for (const name of ["ClashA", "ClashB"]) writeFileSync(join(repo, `src/${name}.elm`), `module ${name} exposing (x)\n\n\nx =\n    "CLASH"\n`);
  gitRepository(repo);
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check }] }));
  const clashing = await runNode(BENCH, ["entries", "--config", config, "--out", out]);
  assert.equal(clashing.code, 0, clashing.stderr);
  assert.match(clashing.stdout, /^Fixture: each of those modules compiles on its own, and named together the check command fails: MODULE NAME CLASH: two modules clash$/m);
  assert.match(clashing.stdout, /^Fixture: so the widened check command is not fit for the config\. Name fewer of the modules\. It was "check": \[/m);
  assert.doesNotMatch(clashing.stdout, /Put it in the config/);

  // Ctrl-C ends the build under way, and the checkout goes
  const started = builds().length;
  const running = start(t, [BENCH, "entries", "--config", config, "--out", out], { COMPILE_DELAY_MS: "3000" });
  await waitFor(() => builds().length >= started + 2);
  running.child.kill("SIGINT");
  assert.deepEqual(await running.ended, [130, null]);
  assert.equal(running.said, "Interrupted. Whatever was running has been ended.\n");
  assert.equal(worktreesOf(repo), 1);
  assert.deepEqual(readdirSync(join(out, "work")), []);
  assert.equal(existsSync(join(out, "lock")), false);
});

test("sources that a link takes out of the Elm project root stop the plan", async (t) => {
  // The link stays in the checkout. The benchmark looks for the project's changes below that root only.
  const repo = tempDir(t);
  cpSync(copyFixture(t), join(repo, "client"), { recursive: true });
  mkdirSync(join(repo, "shared"));
  renameSync(join(repo, "client/src/Types.elm"), join(repo, "shared/Types.elm"));
  symlinkSync("../../shared/Types.elm", join(repo, "client/src/Types.elm"));
  const plan = await planOf(t, gitRepository(repo), { label: "Shared", elmRoot: "client", check: BUILD_MAIN });
  assert.equal(plan.code, 1);
  assert.match(plan.stderr, /^Shared: 1 source file lies outside the Elm project root, src\/Types\.elm: behind a link that leads out of it, or in a source directory that the commit's elm\.json lists there\. A session's edits there would count as changes beside the project/);
});

test("a checkout that is refused leaves nothing behind, and no command runs in it", async (t) => {
  // The project shares its elm.json with others, through a link the repository holds
  const repo = copyFixture(t);
  const shared = join(tempDir(t), "shared-elm.json");
  renameSync(join(repo, "elm.json"), shared);
  symlinkSync(shared, join(repo, "elm.json"));
  gitRepository(repo);
  const sharedText = readFileSync(shared, "utf-8");
  const ran = join(tempDir(t), "check-ran");
  // A check command that would write through the link, as a session that renames a package's module would
  const check = [process.execPath, "-e", `require("fs").writeFileSync(${JSON.stringify(ran)}, ""); require("fs").appendFileSync("elm.json", "\\n")`, "src/Main.elm"];
  // With temporary files of its own, so that what the plan leaves among them can be seen
  const temporary = tempDir(t);
  const plan = await planOf(t, repo, { label: "Shared", check, variables: { TMPDIR: temporary } });
  assert.equal(plan.code, 1);
  assert.match(plan.stderr, /^Shared: in HEAD, the Elm root "\." has no elm\.json of its own\. It is missing there, or it is a link\./);
  assert.equal(existsSync(ran), false, "no command ran in the checkout");
  assert.equal(readFileSync(shared, "utf-8"), sharedText);
  assert.deepEqual(plan.tasks, []);
  // No worktree, no directory for one, no note of where it was. Apple's git keeps a cache of its own among the
  // temporary files, which is none of the benchmark's.
  assert.equal(worktreesOf(repo), 1);
  assert.deepEqual(readdirSync(temporary).filter((name) => name.startsWith("checkout-")), []);
  assert.deepEqual(readdirSync(join(plan.out, "work")), []);
});

test("a field rename that deletes an Elm module or adds one is no solution", async (t) => {
  const repo = copyFixture(t);
  writeFileSync(join(repo, "src/Unused.elm"), "module Unused exposing (unused)\n\n\nunused =\n    1\n");
  const plan = await planned(t, gitRepository(repo));
  assert.match(plan.tasks.find((task) => task.type === "rename-field").prompt, /^Rename the field `name` of the record type alias `User` in `src\/Types\.elm` to `nameRenamed`\./);

  // A record travels anywhere, so this task has no list of files that may change. What a rename is still holds.
  const outcome = async (round, edit = "") => {
    const agent = standInAgent(t, `fs.writeFileSync("src/Types.elm", fs.readFileSync("src/Types.elm", "utf8").replace(/\\bname\\b/g, "nameRenamed"));\n  ${edit}`);
    const { outcome, problems } = await judged(plan, "rename-field", agent, round);
    return [outcome, ...problems];
  };
  assert.deepEqual(await outcome("1"), ["passed"]);
  // The module is used nowhere, so the compiler does not miss it
  assert.deepEqual(await outcome("2", `fs.rmSync("src/Unused.elm");`), ["wrong-result", "src/Unused.elm was deleted, which no rename asks for"]);
  assert.deepEqual(await outcome("3", `fs.writeFileSync("src/Extra.elm", "module Extra exposing (extra)\\n\\n\\nextra =\\n    1\\n");`), [
    "wrong-result",
    "src/Extra.elm is a new file, which no rename asks for",
  ]);
});

test("a module in a source directory below node_modules is renamed and judged like any other", async (t) => {
  // A package that came through npm, committed, and listed as a source directory
  const repo = tempDir(t);
  const elmJson = JSON.parse(readFileSync(join(REPO, "tests/fixture/elm.json"), "utf-8"));
  mkdirSync(join(repo, "src"));
  mkdirSync(join(repo, "node_modules/shared/src"), { recursive: true });
  writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...elmJson, "source-directories": ["src", "node_modules/shared/src"] }));
  writeFileSync(join(repo, "src/Main.elm"), "module Main exposing (main)\n\nimport Lib\n\n\nmain : String\nmain =\n    Lib.label\n");
  writeFileSync(join(repo, "node_modules/shared/src/Lib.elm"), 'module Lib exposing (label)\n\n\nlabel : String\nlabel =\n    "Lib"\n');
  const plan = await planned(t, gitRepository(repo), { check: BUILD_MAIN });
  assert.match(plan.tasks.find((task) => task.type === "rename-module").prompt, /^Rename the module `Lib` to `LibRenamed`/);

  const move = (from, to) => `const lib = fs.readFileSync("node_modules/shared/src/Lib.elm", "utf8");
  fs.rmSync("node_modules/shared/src/Lib.elm");
  fs.writeFileSync("node_modules/shared/src/LibRenamed.elm", lib.replace(${from}, "${to}"));
  fs.writeFileSync("src/Main.elm", fs.readFileSync("src/Main.elm", "utf8").replace(/\\bLib\\b/g, "LibRenamed"));`;

  // The module at its new place is no file of the commit, and it is the project's all the same.
  // What a package below it brings along is not.
  const right = await judged(plan, "rename-module", standInAgent(t, `${move("/^module Lib/", "module LibRenamed")}\n  fs.mkdirSync("node_modules/tool", { recursive: true });\n  fs.writeFileSync("node_modules/tool/Template.elm", "module Template exposing (x)\\n");`));
  assert.deepEqual({ outcome: right.outcome, problems: right.problems }, { outcome: "passed", problems: [] });
  assert.match(right.patch, /^\+module LibRenamed exposing \(label\)$/m);
  assert.ok(!right.patch.includes("Template"), right.patch);
  // A text replace that reached into the string it returns is seen there
  const wrong = await judged(plan, "rename-module", standInAgent(t, move("/Lib/g", "LibRenamed")), "2");
  assert.equal(wrong.outcome, "wrong-result");
  assert.match(wrong.problems.join("\n"), /^node_modules\/shared\/src\/LibRenamed\.elm changed in more than the name/);
});

test("the plan passes over what an Elm project inside the project uses", async (t) => {
  const repo = copyFixture(t);
  mkdirSync(join(repo, "examples/src"), { recursive: true });
  writeFileSync(join(repo, "examples/elm.json"), JSON.stringify({ type: "application", "source-directories": ["src", "../src"] }));
  writeFileSync(join(repo, "examples/src/Demo.elm"), "module Demo exposing (demo)\n\nimport Types\n\n\ndemo =\n    Types.defaultUser\n");
  const { stdout, tasks } = await planned(t, gitRepository(repo), { check: BUILD_MAIN });
  assert.match(
    stdout,
    /Fixture: 1 Elm file lies outside the project's source directories\. \d+ possible targets? w(as|ere) left out because such a file can use them\./
  );
  // Without the example, the function to rename is defaultUser of Types, which the example calls
  const prompts = tasks.map((task) => task.prompt).join("\n");
  assert.ok(tasks.length > 0 && !/`Types`/.test(prompts), prompts);

  // An elm.json can name "src" as "Src" where the file system ignores letter case, and the compiler builds the project.
  // Its modules are those under "src", and none of them lies outside the source directories.
  const shouting = copyFixture(t, "shouting");
  const ignoring = sameDirectory(join(shouting, "src"), join(shouting, "SRC"));
  await t.test("a source directory in another letter case", { skip: !ignoring && "the file system of the test tells upper from lower case" }, async () => {
    const elmJson = JSON.parse(readFileSync(join(shouting, "elm.json"), "utf-8"));
    writeFileSync(join(shouting, "elm.json"), JSON.stringify({ ...elmJson, "source-directories": ["Src"] }));
    const read = await planned(t, gitRepository(shouting), { check: [process.execPath, FAKE_COMPILER, "Src/Main.elm", "SRC/FieldRename.elm", "src/TestRemoveVariant.elm"] });
    assert.match(read.stdout, /^Fixture: 8 tasks in 5 modules, of which the check command compiles 5$/m);
    assert.doesNotMatch(read.stdout, /outside the project's source directories/);
  });
});

test("a plan of several codebases keeps the checkout of each apart, and Lamdera's modules their names", async (t) => {
  const first = gitRepository(copyFixture(t, "first"));
  // The second project uses Lamdera, which finds Types, Env, Frontend and Backend by their names
  const second = copyFixture(t, "second");
  const elmJson = JSON.parse(readFileSync(join(second, "elm.json"), "utf-8"));
  elmJson.dependencies.direct["lamdera/core"] = "1.0.0";
  writeFileSync(join(second, "elm.json"), JSON.stringify(elmJson));
  gitRepository(second);
  const out = join(tempDir(t), "out");
  const seen = join(tempDir(t), "slots.jsonl");
  // A check command that notes which checkouts the benchmark remembers while it runs
  const note = `require("fs").appendFileSync(${JSON.stringify(seen)}, JSON.stringify(require("fs").readdirSync(${JSON.stringify(join(out, "work"))})) + "\\n")`;
  const check = [process.execPath, "-e", note, "src/Main.elm"];
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "First", repo: first, check }, { label: "Second", repo: second, check }] }));

  const planned = await runNode(BENCH, ["plan", "--config", config, "--out", out, "--min-files", "1", "--levels", "100"]);
  assert.equal(planned.code, 0, planned.stderr);
  // One slot per codebase: a plan that is killed in the second still finds the checkout of the first
  const slots = readFileSync(seen, "utf-8").trim().split("\n").map((line) => JSON.parse(line));
  assert.deepEqual([...new Set(slots.map(String))], ["First.plan", "Second.plan"]);
  assert.deepEqual(readdirSync(join(out, "work")), []);

  const { tasks } = readJson(out, "plan.json");
  const moduleRename = (label) => tasks.find((task) => task.id === `${label}/rename-module/100`).prompt;
  assert.match(moduleRename("First"), /^Rename the module `Types` to `TypesRenamed`\./);
  assert.match(moduleRename("Second"), /^Rename the module `Utils` to `UtilsRenamed`\./);
  // Every prompt says that nothing else is to change, which is what the verdict holds a session to
  assert.ok(tasks.every((task) => task.prompt.includes("\n\nChange nothing else. The project compiles with ")));
  // An application lists no modules in its elm.json, so no request names that file
  assert.ok(tasks.every((task) => !task.prompt.includes("elm.json")));
  // The check command is written as a shell takes it. This one has an argument with spaces and brackets in it.
  assert.ok(tasks.every((task) => task.prompt.includes(`compiles with \`${process.execPath} -e 'require("fs").appendFileSync(`)));
});

test("the request to rename a module that a package exposes names elm.json", async (t) => {
  const repo = copyFixture(t);
  const elmJson = JSON.parse(readFileSync(join(repo, "elm.json"), "utf-8"));
  // The modules come in groups with a title each, as a package can list them
  writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...elmJson, "exposed-modules": { Core: ["Types"], More: ["Utils"] } }));
  const { tasks } = await planned(t, gitRepository(repo), { check: BUILD_MAIN });
  assert.match(
    tasks.find((task) => task.type === "rename-module").prompt,
    /^Rename the module `Types` to `TypesRenamed`\. .* The package exposes the module, so change its name in the `exposed-modules` of `elm\.json` as well\.\n\nChange nothing else\./
  );
  // No other request has to do with that list
  assert.deepEqual(tasks.filter((task) => task.prompt.includes("elm.json")).map((task) => task.type), ["rename-module"]);
});

test("a session that commits its changes is judged by all of them, and told that it committed", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const plan = await planned(t, repo);

  // It renames the function, adds a function to a module that cannot use the target, and commits both.
  // "git -C . commit" is not among the commands a session is denied.
  const agent = standInAgent(
    t,
    `for (const file of ["src/Types.elm", "src/Main.elm", "src/Utils.elm"]) {
    fs.writeFileSync(file, fs.readFileSync(file, "utf8").replace(/\\bdefaultUser\\b/g, "defaultUserRenamed"));
  }
  fs.appendFileSync("src/FieldRename.elm", "\\n\\nextra : Int\\nextra =\\n    1\\n");
  require("child_process").execFileSync("git", ["-C", ".", "-c", "user.name=agent", "-c", "user.email=agent@example.com", "-c", "commit.gpgsign=false", "commit", "--quiet", "--all", "--message", "done"]);`
  );
  const { patch, ...result } = await judged(plan, "rename-function", agent);
  assert.deepEqual(result, {
    outcome: "wrong-result",
    problems: [
      "src/FieldRename.elm changed in more than the name: the end of the file became extra",
      "changed files that cannot use the target: src/FieldRename.elm",
      "the session created a commit, which the task told it not to",
    ],
    changedFiles: 3,
  });
  assert.match(patch, /^\+extra : Int$/m);
  assert.equal(worktreesOf(repo), 1);
});

test("a rename that also rewrites a file of the commit beside the Elm project is no solution, and what a build wrote is no change", async (t) => {
  // The Elm project is one directory of the repository, and the repository's README lies beside it
  const repo = tempDir(t);
  cpSync(copyFixture(t), join(repo, "client"), { recursive: true });
  writeFileSync(join(repo, "README.md"), "How to build\n");
  const plan = await planned(t, gitRepository(repo), { elmRoot: "client" });
  // A session works in the Elm root
  const also = (edit) =>
    standInAgent(
      t,
      `for (const file of ["src/Types.elm", "src/Main.elm"]) {
    fs.writeFileSync(file, fs.readFileSync(file, "utf8").replace(/\\bdefaultUser\\b/g, "defaultUserRenamed"));
  }
  ${edit}`
    );

  const meddling = await judged(plan, "rename-function", also(`fs.writeFileSync("../README.md", "Nothing to build\\n");`));
  assert.deepEqual([meddling.outcome, meddling.problems, meddling.changedFiles], ["wrong-result", ["changed files that are no Elm sources of the project: ../README.md"], 3]);
  assert.match(meddling.patch, /^-How to build$/m);

  // The page that "elm make" writes without --output, and a note beside the project. The commit holds neither. They are
  // kept in the patch and are no changed files of the project.
  const untidy = await judged(plan, "rename-function", also(`fs.writeFileSync("../notes.txt", "done\\n");\n  fs.writeFileSync("index.html", "<html></html>\\n");`), "2");
  assert.deepEqual([untidy.outcome, untidy.problems, untidy.changedFiles], ["passed", [], 2]);
  assert.match(untidy.patch, /^\+done$/m);
  assert.equal(worktreesOf(repo), 1);
});

test("a plan without a target names the file that holds back the most candidates, and counts the others", async (t) => {
  // The check command builds Main.elm alone. The field to rename is "name" of a record in Types.elm, and
  // two modules outside that build name a field so called: FieldRename.elm, and Guests.elm, which is new here.
  const repo = copyFixture(t);
  writeFileSync(
    join(repo, "src/Guests.elm"),
    "module Guests exposing (first)\n\nimport FieldRename exposing (Person)\n\n\nfirst : Person -> String\nfirst person =\n    person.name\n"
  );
  const { stdout } = await planned(t, gitRepository(repo), { check: BUILD_MAIN });
  assert.match(
    stdout,
    /Fixture: no suitable target for rename-field\. 2 of its candidates involve src\/FieldRename\.elm, which the check command does not compile, and 1 other such file holds candidates back too$/m
  );
  assert.match(stdout, /Fixture: no suitable target for add-variant\. 2 of its candidates involve src\/TestRemoveVariant\.elm, which the check command does not compile$/m);
});

test("a type that cannot be given a variant is passed over, and a plan says why no type was a target", async (t) => {
  const repo = copyFixture(t);
  const typed = (name, oneLine) => (oneLine ? [`type ${name} = ${name}A | ${name}B | ${name}C`] : [`type ${name}`, `    = ${name}A`, `    | ${name}B`, `    | ${name}C`]);
  const used = (name) => ["", "", `name${name} : ${name} -> Int`, `name${name} value =`, "    case value of", `        ${name}A ->`, "            1", "", "        _ ->", "            2"];
  const many = (names, note = []) =>
    ["module Many exposing (..)", ...note, ...names.flatMap((name) => ["", "", ...typed(name, name !== "Last"), ...used(name)]), ""].join("\n");
  const main = readFileSync(join(repo, "src/Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Many\n");
  writeFileSync(join(repo, "src/Main.elm"), main);
  const plan = async (source, codebase = { check: BUILD_MAIN }) => {
    writeFileSync(join(repo, "src/Many.elm"), source);
    rmSync(join(repo, ".git"), { recursive: true, force: true });
    const { tasks, ...ran } = await planOf(t, gitRepository(repo), codebase);
    return { ...ran, task: tasks.find((task) => task.type === "add-variant") };
  };

  // Six types written on one line come first. The seventh has a line for each variant, which the plan can add to.
  const found = await plan(many(["A", "B", "C", "D", "E", "F", "Last"]));
  assert.match(found.task.prompt, /as the last variant of the custom type `Last` in `src\/Many\.elm`/);

  // The stand-in compiler takes the note for a branch, as the real one takes a catch-all: nothing breaks
  const none = await plan(many(["Last"], ["", '-- AddedByBenchmark -> Debug.todo "is what a branch would read"']));
  assert.equal(none.task, undefined);
  assert.match(none.stdout, /^Fixture: no suitable target for add-variant\. The project still compiled with the change made to the one target that was tried, so there was no work to ask for$/m);

  // Where every type is written on one line, none could be tried
  const untried = await plan(many(["A", "B"]));
  assert.equal(untried.task, undefined);
  assert.match(untried.stdout, /^Fixture: no suitable target for add-variant\. The plan adds a variant on a line of its own, as elm-format lays a type out, and none of the 2 targets is written that way$/m);

  // A build that runs out of time once the variant is added has not said whether the compiler asks for a branch
  const slow = `if (require("fs").readFileSync("src/Many.elm", "utf-8").includes("AddedByBenchmark")) setTimeout(() => {}, 60000)`;
  const cut = await plan(many(["Last"]), { check: [process.execPath, "-e", slow, "--", "src/Main.elm"], checkTimeoutMs: 2000 });
  assert.equal(cut.code, 1);
  assert.match(
    cut.stderr,
    /^Fixture: with the variant AddedByBenchmark added to the type Last in src\/Many\.elm, the check command ran out of time\. Its limit is 2000 ms, and whether the variant breaks the build is not known\. Raise checkTimeoutMs in the config\.$/m
  );
  assert.equal(existsSync(join(cut.out, "plan.json")), false);
  assert.equal(worktreesOf(repo), 1);
});

test("a check command that writes what would count against a session stops the plan", async (t) => {
  // A copy of the fixture with these files as well, planned with a check command that runs `script`
  const plannedWith = async (script, files = {}) => {
    const repo = copyFixture(t);
    for (const [file, text] of Object.entries(files)) {
      mkdirSync(dirname(join(repo, file)), { recursive: true });
      writeFileSync(join(repo, file), text);
    }
    const plan = await planOf(t, gitRepository(repo), { check: [process.execPath, "-e", script, "src/Main.elm"] });
    assert.equal(worktreesOf(repo), 1);
    return plan;
  };
  const refused = async (message, ...how) => {
    const { code, stderr, tasks } = await plannedWith(...how);
    assert.equal(code, 1);
    assert.match(stderr, message);
    assert.deepEqual(tasks, []);
  };
  const compile = `import(${JSON.stringify(FAKE_COMPILER)})`;
  // The bundle is checked in, and the build writes it anew each time. A bundle in step with its sources is written the
  // bytes it has, until a session changes the sources.
  for (const written of ["// built again\\n", "// built\\n"]) {
    await refused(
      /^Fixture: ".*" writes 1 file that the commit holds, public\/elm\.js\. A session that ran it would be judged by what it wrote there, and one that did not would not\. Have it write where the repository holds nothing, as with --output=\/dev\/null\.$/m,
      `require("fs").writeFileSync("public/elm.js", "${written}")`,
      { "public/elm.js": "// built\n" }
    );
  }
  // The compiler's cache has no other place to go, so a commit that holds it gets other advice
  await refused(
    /writes 1 file that the commit holds, elm-stuff\/0\.19\.1\/Main\.elmo\. .* would not\. The commit holds the compiler's cache\. Benchmark a commit without elm-stuff\.$/m,
    `require("fs").writeFileSync("elm-stuff/0.19.1/Main.elmo", "new")`,
    { "elm-stuff/0.19.1/Main.elmo": "old" }
  );
  // An Elm source that the commit does not hold counts against a session as well, whatever it holds. This one holds a
  // digest of another module, which is the same text in both builds of the plan and another one after a session's edit.
  await refused(
    /^Fixture: ".*" writes 1 Elm file that the commit does not hold, src\/Digest\.elm\. A session that ran it would be judged by what it wrote there, and one that did not would not\. Commit what it generates, and leave the generator out of the check command\.$/m,
    `const digest = require("crypto").createHash("sha256").update(require("fs").readFileSync("src/Types.elm")).digest("hex"); ` +
      `require("fs").writeFileSync("src/Digest.elm", "module Digest exposing (text)\\n\\n\\ntext : String\\ntext =\\n    \\"" + digest + "\\"\\n"); ${compile}`,
    { ".gitignore": "src/Digest.elm\n" }
  );
  // This build writes an Elm file once an earlier build has left its log behind. A session's builds come after the
  // one that its checkout has before the session, so a session that ran the command would write that file.
  await refused(
    /^Fixture: ".*" writes 1 Elm file when it runs a second time without a change, src\/Late\.elm\. A session that ran it would be judged by what it wrote there, and one that did not would not\. Have it write the same files each time\.$/m,
    `const fs = require("fs"); if (fs.existsSync("build.log")) fs.writeFileSync("src/Late.elm", "module Late exposing (late)\\n"); fs.writeFileSync("build.log", ""); ${compile}`
  );
  // This build leaves a lock behind, and the next one fails on it. A session that ran the command twice would see it fail.
  await refused(
    /^Fixture: on .*, built a second time without a change, the check command fails: build\.lock is in the way$/m,
    `const fs = require("fs"); if (fs.existsSync("build.lock")) { console.error("build.lock is in the way"); process.exit(1); } fs.writeFileSync("build.lock", "")`
  );
  // A log with the time of each build is written anew each time as well. git does not track it and no verdict reads it, so the plan goes on.
  const logged = await plannedWith(`require("fs").writeFileSync("build.log", "built at " + Date.now() + "\\n"); ${compile}`);
  assert.equal(logged.code, 0, logged.stderr);
});

test("a file beside an Elm root that is a link is named from where the root really lies", async (t) => {
  // The commit has "client" as a link to packages/app. A session works there, and "../Extra.elm" is packages/Extra.elm.
  const repo = tempDir(t);
  cpSync(copyFixture(t), join(repo, "packages/app"), { recursive: true });
  symlinkSync("packages/app", join(repo, "client"));
  const plan = await planned(t, gitRepository(repo), { elmRoot: "client" });
  const agent = standInAgent(
    t,
    `for (const file of ["src/Types.elm", "src/Main.elm"]) {
    fs.writeFileSync(file, fs.readFileSync(file, "utf8").replace(/\\bdefaultUser\\b/g, "defaultUserRenamed"));
  }
  fs.writeFileSync("../Extra.elm", "module Extra exposing (x)\\n\\n\\nx =\\n    1\\n");`
  );
  const { outcome, problems } = await judged(plan, "rename-function", agent);
  assert.deepEqual([outcome, ...problems], ["wrong-result", "../Extra.elm is a new file, which no rename asks for", "changed files that cannot use the target: ../Extra.elm"]);
  assert.equal(worktreesOf(repo), 1);
});

test("the plan passes over what a source file behind a link uses", async (t) => {
  // These modules of the fixture are links to files elsewhere in the project. git names a change to one by that other
  // file, where no expectation looks for it.
  const plannedWith = (...modules) => {
    const repo = copyFixture(t);
    mkdirSync(join(repo, "shared"));
    for (const module of modules) {
      renameSync(join(repo, `src/${module}.elm`), join(repo, `shared/${module}.elm`));
      symlinkSync(`../shared/${module}.elm`, join(repo, `src/${module}.elm`));
    }
    return planned(t, gitRepository(repo));
  };
  const { stdout, tasks, out } = await plannedWith("Types");
  assert.match(stdout, /Fixture: 5 possible targets were left out because a file they involve is reached through a link\./);
  assert.match(stdout, /^Fixture: no suitable target for rename-type\. Its candidates were left out: 1 that involves a file that is reached through a link$/m);
  assert.equal(readJson(out, "plan.json").codebases[0].linked, 5);
  // Without the link, the function to rename is one of Types.elm
  const mayChange = tasks.flatMap((task) => task.expect.filter((expectation) => expectation.kind === "changes-only-in").flatMap((expectation) => expectation.files));
  assert.ok(tasks.length > 0 && !mayChange.includes("src/Types.elm"), JSON.stringify(mayChange));

  // With Utils.elm behind a link as well, no module is left to rename, and the plan says what became of each candidate
  const none = await plannedWith("Types", "Utils");
  assert.match(none.stdout, /^Fixture: no suitable target for rename-function\. Its candidates were left out: 1 that an Elm file outside the project can use, 2 that involve a file that is reached through a link$/m);
  assert.match(none.stdout, /^Fixture: no suitable target for rename-module\. Its candidates were left out: 1 that an Elm file outside the project can use, 1 that involves a file that is reached through a link$/m);
});

// A git for the benchmark to find first on PATH, which hands every command on to the real one.
// It notes when a command that adds or removes a worktree starts and ends, and says when a
// listing of the worktrees begins. Those three it holds up for a moment.
function slowGit(t, { log, listing }) {
  const bin = tempDir(t);
  const real = execFileSync("which", ["git"]).toString().trim();
  writeFileSync(
    join(bin, "git"),
    `#!${process.execPath}
const fs = require("fs");
const args = process.argv.slice(2);
const pause = () => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 150);
const changes = args.includes("worktree") && (args.includes("add") || args.includes("remove"));
if (changes) fs.appendFileSync(${JSON.stringify(log)}, "start " + Date.now() + "\\n");
if (args.includes("worktree") && args.includes("list")) fs.writeFileSync(${JSON.stringify(listing)}, "");
if (args.includes("worktree")) pause();
const { status } = require("child_process").spawnSync(${JSON.stringify(real)}, args, { stdio: "inherit" });
if (changes) fs.appendFileSync(${JSON.stringify(log)}, "end " + Date.now() + "\\n");
process.exit(status ?? 1);
`,
    { mode: 0o755 }
  );
  return `${bin}:${process.env.PATH}`;
}

const plannedFixture = (t) => planned(t, gitRepository(copyFixture(t)));

test("Ctrl-C in a terminal ends the sessions and lets the benchmark's own git commands finish", async (t) => {
  const { repo, out, config } = await plannedFixture(t);
  const [log, listing] = [join(tempDir(t), "git.log"), join(tempDir(t), "listing")];
  // A process group of its own, as a terminal gives a command. Ctrl-C goes to every process in it.
  const args = [BENCH, "run", "--config", config, "--out", out, "--agent", FAKE_AGENT, "--arms", "baseline", "--only", "rename-function"];
  const running = start(t, args, { PATH: slowGit(t, { log, listing }), FAKE_AGENT: "solve" }, { detached: true });
  // The first listing of the worktrees is the one that removes the session's checkout, with its result judged
  await waitFor(() => existsSync(listing));
  process.kill(-running.child.pid, "SIGINT");
  assert.deepEqual(await running.ended, [130, null]);
  // The session has its record, so no later run comes back for its checkout. It has to be gone now.
  assert.deepEqual(recordsIn(out), ["Fixture--rename-function--100--baseline--1.json"]);
  assert.deepEqual(readdirSync(join(out, "work")), []);
  assert.equal(worktreesOf(repo), 1);
});

test("a reader of stdout that goes away ends the sessions as an interrupt does, and fails a run whose sessions had all ended", async (t) => {
  // Node passes over the first write that meets EPIPE, and throws at the next
  const reading = async (mode, args, { both = false } = {}) => {
    const { repo, out, config } = await plannedFixture(t);
    const command = [BENCH, "run", "--config", config, "--out", out, "--agent", FAKE_AGENT, "--arms", "baseline", "--only", "rename-function", ...args];
    const running = start(t, command, { FAKE_AGENT: mode, FAKE_AGENT_FIRST: join(tempDir(t), "first") });
    // As "| head -n 2" does: the reader takes the two lines that come before the sessions, and goes
    let read = "";
    running.child.stdout.on("data", (chunk) => {
      read += chunk;
      if (read.split("\n").length > 2) {
        running.child.stdout.destroy();
        if (both) running.child.stderr.destroy();
      }
    });
    const [code] = await running.ended;
    // The sessions that finished keep their records. One that worked on leaves nothing.
    assert.equal(recordsIn(out).length, 2);
    assert.deepEqual(readdirSync(join(out, "work")), []);
    assert.equal(worktreesOf(repo), 1);
    return { code, said: running.said };
  };
  // The first session works on while two others solve their tasks one after the other, so their lines are written while a session runs
  const busy = ["--repeat", "3", "--concurrency", "2"];
  const interrupted = await reading("first-busy", busy);
  assert.equal(interrupted.code, 130, interrupted.said);
  assert.match(interrupted.said, /^write EPIPE\nInterrupted\. Whatever was running has been ended\. Finished sessions keep their records/);
  assert.doesNotMatch(interrupted.said, /\n {4}at /, "no stack trace");
  // The reader of stderr goes as well, so the benchmark's message has nowhere to go
  assert.equal((await reading("first-busy", busy, { both: true })).code, 130);
  // Two sessions, one after the other. The line of the second is the write that throws, and by then nothing runs. Nothing
  // was interrupted, so the status is the one of an error and not 130.
  assert.deepEqual(await reading("solve", ["--repeat", "2"]), { code: 1, said: "write EPIPE\n" });
});

test("a stop while the plan removes its last checkout leaves no plan", async (t) => {
  // A git that stops the benchmark as Ctrl-C does before it removes a worktree, and then removes it.
  // The signal comes before the command starts, so the benchmark has it before the command ends.
  const bin = tempDir(t);
  const real = execFileSync("which", ["git"]).toString().trim();
  writeFileSync(join(bin, "git"), `#!/bin/sh\ncase " $* " in *" worktree remove "*) kill -INT $PPID ;; esac\nexec ${JSON.stringify(real)} "$@"\n`, { mode: 0o755 });

  const { repo, out, code, stderr } = await planOf(t, gitRepository(copyFixture(t)), { variables: { PATH: `${bin}:${process.env.PATH}` } });
  assert.equal(code, 130, stderr);
  assert.match(stderr, /^Interrupted\. Whatever was running has been ended\. No plan was written\.$/m);
  assert.equal(existsSync(join(out, "plan.json")), false);
  assert.equal(worktreesOf(repo), 1);
});

test("sessions that run side by side add and remove their checkouts one after the other", async (t) => {
  const plan = await plannedFixture(t);
  const { repo, out } = plan;
  const [log, listing] = [join(tempDir(t), "git.log"), join(tempDir(t), "listing")];

  const ran = await run(plan, "solve", ["--only", "rename-function", "--repeat", "4", "--concurrency", "4"], { PATH: slowGit(t, { log, listing }) });
  assert.equal(ran.code, 0, ran.stderr);
  assert.equal(recordsIn(out).length, 8);

  // git removes the directory of a repository's worktrees with the last of them. An add
  // beside that remove finds the directory gone, so no two of these commands may overlap.
  const events = readFileSync(log, "utf-8").trim().split("\n").map((line) => line.split(" ")[0]);
  assert.equal(events.length, 2 * 2 * 8);
  assert.deepEqual([...new Set(events.map((event, index) => `${index % 2}${event}`))], ["0start", "1end"]);
  assert.equal(worktreesOf(repo), 1);

  // A record says how many sessions ran beside it, since its time depends on that. A resumed run may take another number.
  const concurrencyOf = (repetition) => ["baseline", "lsp"].map((arm) => readJson(out, "runs", `Fixture--rename-function--100--${arm}--${repetition}.json`).concurrency);
  assert.deepEqual([1, 2, 3, 4].flatMap(concurrencyOf), Array(8).fill(4));
  const resumed = await run(plan, "solve", ["--only", "rename-function", "--repeat", "5"]);
  assert.equal(resumed.code, 0, resumed.stderr);
  assert.deepEqual(concurrencyOf(5), [1, 1]);
});

test("a lock names its holder from the instant it exists", async (t) => {
  const { config } = await plannedFixture(t);
  const out = tempDir(t);
  const observer = join(tempDir(t), "observe.mjs");
  const observed = join(tempDir(t), "observed");
  // Run an observer immediately after either operation that can publish the lock. Buffer
  // writes use openSync even on Node versions whose string writes go straight to native code.
  writeFileSync(observer, `
import assert from "node:assert/strict";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
const lock = ${JSON.stringify(join(out, "lock"))};
const write = fs.writeFileSync;
const opened = fs.openSync;
const linked = fs.linkSync;
const observe = (path) => {
  if (path !== lock) return;
  assert.equal(fs.readFileSync(lock, "utf8"), String(process.pid), "lock was visible without its holder");
  write(${JSON.stringify(observed)}, "observed");
};
fs.writeFileSync = (path, data, options) => write(path, typeof data === "string" ? Buffer.from(data) : data, options);
fs.openSync = (path, ...args) => {
  const fd = opened(path, ...args);
  if (String(args[0]).includes("w")) observe(path);
  return fd;
};
fs.linkSync = (source, destination) => {
  const result = linked(source, destination);
  observe(destination);
  return result;
};
syncBuiltinESMExports();
`);
  // Load the observer before the command, without exposing it to compiler subprocesses.
  const checked = await runNode("--import", [observer, BENCH, "plan", "--config", config, "--out", out, "--min-files", "1", "--levels", "100"]);
  assert.equal(checked.code, 0, checked.stderr);
  assert.equal(readFileSync(observed, "utf8"), "observed");
  assert.equal(existsSync(join(out, "lock")), false);
  assert.deepEqual(readdirSync(out).filter((file) => file.endsWith(".holder")), []);
});

test("an output directory on a file system without hard links is refused, since it cannot hold the lock", async (t) => {
  const { config } = await plannedFixture(t);
  // The link that publishes the lock fails as such a file system makes it fail
  const unlinkable = join(tempDir(t), "unlinkable.mjs");
  writeFileSync(unlinkable, `
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
fs.linkSync = () => {
  throw Object.assign(new Error("link refused"), { code: process.env.LINK_ERROR });
};
syncBuiltinESMExports();
`);
  for (const code of ["EPERM", "ENOTSUP", "EXDEV"]) {
    const out = tempDir(t);
    const refused = await runNode("--import", [unlinkable, BENCH, "plan", "--config", config, "--out", out, "--min-files", "1", "--levels", "100"], {
      env: { ...process.env, LINK_ERROR: code },
    });
    assert.equal(refused.code, 1, code);
    assert.equal(refused.stderr, `The file system of ${out} takes no hard links, so it cannot hold the lock of the benchmark. Use another --out.\n`, code);
    assert.deepEqual(readdirSync(out), [], code);
  }
});

test("a lock that names no positive whole process id can be taken over", async (t) => {
  const { config } = await plannedFixture(t);
  for (const text of ["", "-1", "someone"]) {
    const out = tempDir(t);
    writeFileSync(join(out, "lock"), text);
    const ran = await runNode(BENCH, ["plan", "--config", config, "--out", out, "--min-files", "1", "--levels", "100"]);
    assert.equal(ran.code, 0, `${JSON.stringify(text)}: ${ran.stderr}`);
    assert.equal(existsSync(join(out, "lock")), false);
    assert.equal(existsSync(join(out, "plan.json")), true);
  }
});

test("a lock that names the benchmark's own process id was left behind, and is taken over", async (t) => {
  const { config } = await plannedFixture(t);
  const out = tempDir(t);
  // In a container the benchmark gets the same process id each time. The shell writes its own id and makes way for the benchmark.
  const script = 'echo $$ > "$1/lock"; exec "$2" "$3" plan --config "$4" --out "$1" --min-files 1';
  execFileSync("sh", ["-c", script, "sh", out, process.execPath, BENCH, config], { stdio: "pipe" });
  assert.equal(existsSync(join(out, "plan.json")), true);
  assert.equal(existsSync(join(out, "lock")), false);
});

test("one benchmark at a time works in an output directory, and clears what an earlier one left there", async (t) => {
  const plan = await plannedFixture(t);
  const { repo, out, config } = plan;
  const args = ["--only", "rename-function", "--arms", "baseline"];
  const first = start(t, [BENCH, "run", "--config", config, "--out", out, "--agent", FAKE_AGENT, ...args], { FAKE_AGENT: "busy" });
  await waitFor(() => existsSync(join(out, "lock")));
  // A second one would take the checkout of the first for a leftover and remove it under its session
  const second = await run(plan, "solve", args);
  assert.equal(second.code, 1);
  assert.match(second.stderr, new RegExp(`^Another benchmark, process ${first.child.pid}, is working in .*\\. Wait for it, or use another --out\\.`));
  first.child.kill("SIGINT");
  assert.deepEqual(await first.ended, [130, null]);
  assert.equal(existsSync(join(out, "lock")), false);

  // A benchmark that was killed outright leaves its lock, and the checkout of the session it was at
  writeFileSync(join(out, "lock"), "999999999");
  assert.equal((await run(plan, "solve", args)).code, 0);
  const slot = join(out, "work", "Fixture--rename-function--100--baseline--1");
  const left = await openCheckout(loadConfig(config).codebases[0], slot);
  assert.equal(worktreesOf(repo), 2);
  // That session has its record, so no run would open its slot again. The next run clears it all the same.
  assert.match((await run(plan, "solve", args)).stdout, /0 sessions to run/);
  assert.equal(existsSync(slot), false);
  assert.equal(existsSync(dirname(left.dir)), false);
  assert.equal(worktreesOf(repo), 1);

  // A slot is a file. One that names a directory which is no checkout of the benchmark's removes nothing.
  const own = join(tempDir(t), "own-worktree");
  git(repo, "worktree", "add", "--quiet", "--detach", own);
  writeFileSync(slot, JSON.stringify({ dir: own, label: "Fixture" }));
  await run(plan, "solve", args);
  assert.equal(existsSync(slot), false);
  assert.ok(existsSync(join(own, "elm.json")), "the operator's own worktree is still there");
});

test("Ctrl-C during the build before a session, or of a plan, ends the build and leaves nothing", async (t) => {
  const { repo, out, config } = await plannedFixture(t);
  const commands = [
    ["run", out, ["--agent", FAKE_AGENT, "--arms", "baseline"], "Finished sessions keep their records, and the same command picks up from there."],
    ["plan", join(tempDir(t), "out"), ["--min-files", "1"], "No plan was written."],
  ];
  for (const [command, dir, args, said] of commands) {
    const running = start(t, [BENCH, command, "--config", config, "--out", dir, ...args], { FAKE_AGENT: "solve", FAKE_COMPILER_DELAY_MS: "3000" });
    // The checkout is there, so its build is under way
    const work = join(dir, "work");
    await waitFor(() => existsSync(work) && readdirSync(work).length > 0);
    const interrupted = Date.now();
    running.child.kill("SIGINT");
    assert.deepEqual(await running.ended, [130, null]);
    assert.ok(Date.now() - interrupted < 2000, "the build was ended, not waited for");
    assert.equal(running.said, `Interrupted. Whatever was running has been ended. ${said}\n`);
    assert.deepEqual(readdirSync(work), []);
    assert.equal(worktreesOf(repo), 1);
  }
  // No session began, and no plan was made
  assert.deepEqual(readdirSync(join(out, "runs")), []);
  assert.deepEqual(readdirSync(commands[1][1]), ["work"]);
});

for (const signal of ["SIGINT", "SIGHUP"]) {
  test(`${signal} while a result is judged leaves no record of it`, async (t) => {
    const { repo, out, config } = await plannedFixture(t);
    // Every build takes a second and a half: the one before the session, and the one that judges it
    const args = [BENCH, "run", "--config", config, "--out", out, "--agent", FAKE_AGENT, "--arms", "baseline", "--only", "rename-function"];
    const running = start(t, args, { FAKE_AGENT: "solve", FAKE_COMPILER_DELAY_MS: "1500" });
    // The session is over once its transcript holds the result. The build that judges it follows.
    const transcript = join(out, "runs", "Fixture--rename-function--100--baseline--1.jsonl");
    const sessionOver = () => existsSync(transcript) && readFileSync(transcript, "utf-8").includes('"type":"result"');
    await waitFor(sessionOver);
    assert.ok(sessionOver(), "the session never finished");
    await sleep(300);
    running.child.kill(signal);
    assert.deepEqual(await running.ended, [130, null]);
    // A build that was cut short is no failed build: the session solved its task and is not on record as anything
    assert.deepEqual(readdirSync(join(out, "runs")), []);
    assert.equal(worktreesOf(repo), 1);
  });
}

test("run stops before its first session when it cannot list the machine's processes", async (t) => {
  const plan = await plannedFixture(t);

  // A PATH that has git, and no ps
  const bin = tempDir(t);
  symlinkSync(execFileSync("which", ["git"]).toString().trim(), join(bin, "git"));
  const blind = await run(plan, "solve", [], { PATH: bin });
  assert.equal(blind.code, 1);
  assert.match(blind.stderr, /^Cannot list the processes of this machine with "ps": .*Without that, what a session starts could outlive it\.$/m);
  assert.deepEqual(readdirSync(join(plan.out, "runs")), []);
  assert.equal(worktreesOf(plan.repo), 1);
});

test("a session that waits for the model until its time is up is no result of its arm", async (t) => {
  const plan = await plannedFixture(t);

  // The first stand-in gets no answer and waits. A little over a second in, the benchmark tells it to stop.
  // The second works one turn before that, and asks again for the answer to its next request.
  const waits = [
    ["stalled", /--1: the session ended before the model answered once \(error_during_execution\)\. Nothing was recorded for it\./],
    ["stalled-later", /--1: the session was still waiting for the API when its time was up \(error_during_execution\)\. Nothing was recorded for it\./],
  ];
  for (const [mode, message] of waits) {
    const stalled = await run(plan, mode, ["--arms", "baseline", "--timeout-min", "0.02"]);
    assert.equal(stalled.code, 1);
    assert.match(stalled.stderr, message);
    assert.deepEqual(readdirSync(join(plan.out, "runs")), []);
    assert.equal(worktreesOf(plan.repo), 1);
  }
});

test("a run is held to the version of Claude Code that its first session reported", async (t) => {
  const plan = await plannedFixture(t);
  const runAs = (versions, ...more) => run(plan, "solve", ["--only", "rename-function", "--arms", "baseline", ...more], versions);

  // Claude Code updated itself while a run was under way: the session of the task reports another version than the first one
  const updated = await runAs({ FAKE_AGENT_VERSION: "2.1.311", FAKE_AGENT_VERSION_LATER: "3.0.0" });
  assert.equal(updated.code, 1);
  assert.match(updated.stderr, /the session was not set up as its arm requires: it ran in Claude Code 3\.0\.0, and this run began with Claude Code 2\.1\.311/);
  assert.deepEqual(recordsIn(plan.out), []);

  const first = await runAs({ FAKE_AGENT_VERSION: "2.1.311" });
  assert.equal(first.code, 0, first.stderr);
  assert.equal(readJson(plan.out, "run.json").agent, "Claude Code 2.1.311");
  // It updated itself between two runs into one directory
  const later = await runAs({ FAKE_AGENT_VERSION: "3.0.0" }, "--repeat", "2");
  assert.equal(later.code, 1);
  assert.match(later.stderr, /runs holds records of sessions that ran differently: the agent was Claude Code 2\.1\.311 and is now Claude Code 3\.0\.0\. Run as before, or use another --out\./);
  // A stand-in that names no version is another agent as well
  assert.match((await runAs({}, "--repeat", "2")).stderr, /the agent was Claude Code 2\.1\.311 and is now an agent that names no version/);
  assert.equal(recordsIn(plan.out).length, 1);
  // The version of the first sessions goes on
  assert.equal((await runAs({ FAKE_AGENT_VERSION: "2.1.311" }, "--repeat", "2")).code, 0);
  assert.equal(recordsIn(plan.out).length, 2);
});

test("a run is held to the effort it was started with, and one that named none to none", async (t) => {
  const recorded = async (effort, others) => {
    const plan = await plannedFixture(t);
    const runAt = (round, ...more) => run(plan, "solve", ["--only", "rename-function", "--arms", "baseline", "--repeat", round, ...more]);
    const first = await runAt("1", ...(effort ? ["--effort", effort] : []));
    assert.equal(first.code, 0, first.stderr);
    for (const [other, message] of others) {
      const refused = await runAt("2", ...(other ? ["--effort", other] : []));
      assert.equal(refused.code, 1);
      assert.match(refused.stderr, message);
    }
    assert.equal(recordsIn(plan.out).length, 1);
    return [readJson(plan.out, "run.json").effort, readJson(plan.out, "runs", recordsIn(plan.out)[0]).effort];
  };
  assert.deepEqual(
    await recorded("high", [
      [null, /runs holds records of sessions that ran differently: --effort was high and is now Claude Code's default\. Run as before, or use another --out\./],
      ["low", /--effort was high and is now low\./],
    ]),
    ["high", "high"]
  );
  assert.deepEqual(await recorded(null, [["high", /--effort was Claude Code's default and is now high\./]]), [null, null]);
});

test("a session that wrecks its project or comes up wrongly equipped is accounted for", async (t) => {
  const plan = await planned(t, gitRepository(copyFixture(t)), { check: BUILD_MAIN });
  const { repo, out } = plan;
  const report = () => runNode(BENCH, ["report", "--out", out]);
  const runOn = (only, mode, ...more) => run(plan, mode, ["--only", only, ...more]);
  const recordOf = (id) => readJson(out, "runs", `${id}.json`);

  // With elm.json gone the project cannot be read, and that is still a result
  const wrecked = await runOn("rename-module", "wreck", "--arms", "baseline");
  assert.equal(wrecked.code, 0, wrecked.stderr);
  // So far one arm was asked for, and the report is of that arm alone
  assert.equal((await report()).code, 0);
  const oneArm = /1 session in total\..* Only one arm was run, so this page compares nothing\./;
  assert.match(readFileSync(join(out, "report.html"), "utf-8"), oneArm);
  // A run of both arms that stops before its first session leaves the report waiting for nothing
  assert.equal((await runOn("rename-module", "leaky")).code, 1);
  assert.equal((await report()).code, 0);
  assert.match(readFileSync(join(out, "report.html"), "utf-8"), oneArm);
  // The stand-in compiler reads no elm.json, so the build passed. What is known of a result is
  // kept when the rest cannot be judged.
  const judged = recordOf("Fixture--rename-module--100--baseline--1");
  assert.equal(judged.outcome, "wrong-result");
  assert.match(judged.problems[0], /^the result could not be judged: /);
  assert.equal(worktreesOf(repo), 1);

  // Without its .git a checkout cannot be read at all, and the check never runs. That is counted with what
  // does not compile. The record says why in one line, where git goes on with how it is to be used.
  assert.match((await runOn("rename-module", "unreadable", "--arms", "lsp")).stdout, /Fixture\/rename-module\/100  lsp  #1  does-not-compile/);
  assert.match(recordOf("Fixture--rename-module--100--lsp--1").problems[0], /^the result could not be judged: git diff [^\n]+: [^\n]*Not a git repository[^\n]*$/);
  assert.equal(worktreesOf(repo), 1);

  // The language server not starting is the lsp arm's failure, whatever the agent then did by hand
  assert.match((await runOn("rename-function", "serverless")).stdout, /lsp  #1  server-failed/);
  assert.equal(recordOf("Fixture--rename-function--100--baseline--1").outcome, "wrong-result");

  // A tool that neither arm should have stops the run before it measures the wrong thing. Such a session is ended at
  // its first event. This stand-in would otherwise work for the twenty minutes a session has.
  const busy = await runOn("rename-function", "equipped-busy", "--repeat", "2");
  assert.equal(busy.code, 1);
  assert.match(busy.stderr, /the session was not set up as its arm requires: it had tools that its arm is not given: WebSearch/);
  // A plugin that is not built into Claude Code comes from the machine's setup, at the isolation check or later
  const plugged = await runOn("rename-function", "plugged", "--repeat", "2");
  assert.equal(plugged.code, 1);
  assert.match(plugged.stderr, /^Sessions are not isolated from this machine's Claude Code setup\. A test session loaded: plugins \(someones-plugin\)\./);
  const pluggedLater = await runOn("rename-function", "plugged-later", "--repeat", "2");
  assert.equal(pluggedLater.code, 1);
  assert.match(pluggedLater.stderr, /the session was not set up as its arm requires: it loaded plugins of this machine's setup: someones-plugin/);
  // A server of the machine's setup that is still starting has no tools to show yet, in either arm
  for (const arm of ["baseline", "lsp"]) {
    const foreign = await runOn("rename-function", "foreign-later", "--repeat", "2", "--arms", arm);
    assert.equal(foreign.code, 1);
    assert.match(foreign.stderr, /the session was not set up as its arm requires: it had MCP servers that its arm is not given: someones-server/);
  }
  assert.deepEqual(readdirSync(join(out, "runs")).filter((file) => file.includes("--2.")), []);

  // A request that the API turns down as too long is the session's own doing, and a result of its arm
  const overlong = await runOn("rename-function", "overlong", "--repeat", "2", "--arms", "baseline");
  assert.equal(overlong.code, 0, overlong.stderr);
  const { outcome, failure, apiErrorStatus, apiRetries } = recordOf("Fixture--rename-function--100--baseline--2");
  assert.deepEqual({ outcome, failure, apiErrorStatus, apiRetries }, { outcome: "agent-failed", failure: "error", apiErrorStatus: 400, apiRetries: 1 });
  // The API answers with the same status once a spending limit is reached. That is a lost API, and so
  // is a connection that broke and left no word behind.
  const third = () => readdirSync(join(out, "runs")).filter((file) => file.includes("--3."));
  const capped = await runOn("rename-function", "capped", "--repeat", "3", "--arms", "baseline");
  assert.equal(capped.code, 1);
  assert.match(capped.stderr, /--baseline--3: the session lost the API in the middle of its work \(API Error: 400 · the stand-in has reached its specified usage limits\)\. Nothing was recorded for it\./);
  const dropped = await runOn("rename-function", "dropped", "--repeat", "3", "--arms", "baseline");
  assert.equal(dropped.code, 1);
  assert.match(dropped.stderr, /--baseline--3: the session lost the API in the middle of its work \(no answer from the API\)\. Nothing was recorded for it\./);
  assert.deepEqual(third(), []);
  // A 413 says that the request held too much, whatever words come with it. Its session is recorded, and the next one runs.
  const oversized = await runOn("rename-function", "oversized", "--repeat", "4", "--arms", "baseline");
  assert.equal(oversized.code, 0, oversized.stderr);
  for (const round of ["3", "4"]) {
    const { outcome, failure, apiErrorStatus } = recordOf(`Fixture--rename-function--100--baseline--${round}`);
    assert.deepEqual({ outcome, failure, apiErrorStatus }, { outcome: "agent-failed", failure: "error", apiErrorStatus: 413 });
  }

  // A language server that was still starting may or may not have given the session its tools
  const starting = await runOn("rename-function", "starting", "--repeat", "2", "--arms", "lsp");
  assert.equal(starting.code, 1);
  assert.match(starting.stderr, /the session was not set up as its arm requires: its language server was "pending" when it began/);
  // One that is connected and hands over no tool leaves the arm the baseline under another name
  const toolless = await runOn("rename-function", "toolless", "--repeat", "2", "--arms", "lsp");
  assert.equal(toolless.code, 1);
  assert.match(toolless.stderr, /the session was not set up as its arm requires: its language server was connected and handed it no tool/);

  assert.equal((await report()).code, 0);
  assert.match(readFileSync(join(out, "report.html"), "utf-8"), /<td>Server did not start<\/td>/);

  // A record is written whole or not at all. One that something else cut short is named.
  assert.deepEqual(readdirSync(join(out, "runs")).filter((file) => file.endsWith(".part")), []);
  const record = join(out, "runs", "Fixture--rename-function--100--baseline--1.json");
  writeFileSync(record, readFileSync(record, "utf-8").slice(0, 200));
  const cut = await report();
  assert.equal(cut.code, 1);
  assert.ok(cut.stderr.startsWith(`${record} cannot be read: `), cut.stderr);
});

// An agent stand-in for one test. It answers the isolation check, and for a
// task it runs `edit`, the source of a function body, in the session's directory.
function standInAgent(t, edit) {
  const path = join(tempDir(t), "agent.js");
  writeFileSync(
    path,
    `#!${process.execPath}
const fs = require("fs");
const args = process.argv.slice(2);
const prompt = args[args.indexOf("--print") + 1];
const emit = (event) => console.log(JSON.stringify(event));
emit({ type: "system", subtype: "init", tools: args[args.indexOf("--tools") + 1].split(",").filter(Boolean), mcp_servers: [] });
if (!prompt.includes("SENTINEL")) {
  ${edit}
}
emit({ type: "result", subtype: "success", is_error: false, result: "NONE", total_cost_usd: 0.1, num_turns: 2, usage: {} });
`
  );
  chmodSync(path, 0o755);
  return path;
}

// For a test that needs the real compiler
const REAL = (() => {
  try {
    if (execFileSync("elm", ["--version"]).toString().trim() === "0.19.1") return {};
  } catch {
    // Not on PATH
  }
  return { skip: "needs elm 0.19.1 on PATH" };
})();
const ELM_MAKE = ["elm", "make", "src/Main.elm", "--output=/dev/null"];

// A directory with the fixture's elm.json and these sources
function elmProject(t, sources, dir = tempDir(t)) {
  mkdirSync(join(dir, "src"), { recursive: true });
  cpSync(join(REPO, "tests/fixture/elm.json"), join(dir, "elm.json"));
  for (const [file, text] of Object.entries(sources)) writeFileSync(join(dir, file), text);
  return dir;
}

test("with the real compiler, added branches in a subdirectory keep strings unchanged", REAL, async (t) => {
  const repo = tempDir(t);
  elmProject(t, { "src/Main.elm": SHAPE_EXAMPLE }, join(repo, "client"));
  const plan = await planned(t, gitRepository(repo), { elmRoot: "client", check: ELM_MAKE });
  for (const [at, mode] of ["body", "string lines", "string type"].entries()) {
    const agent = standInAgent(t, `fs.writeFileSync("src/Main.elm", ${JSON.stringify(addShapeBranch(SHAPE_EXAMPLE, mode))});`);
    const { outcome, problems } = await judged(plan, "add-variant", agent, String(at + 1));
    if (SHAPE_EDITS[mode].taken) assert.deepEqual([outcome, ...problems], ["passed"], mode);
    else assert.match([outcome, ...problems].join("\n"), /^wrong-result\nchanged more than the variant and its branches/, mode);
  }
});

test("with the real compiler, a declaration whose name stands on a line below its first word compiles", REAL, (t) => {
  // What the scan reads of this text is in the test of a declaration's layout
  execFileSync("elm", ["make", "src/Layout.elm", "--output=/dev/null"], { cwd: elmProject(t, { "src/Layout.elm": SPREAD }), stdio: "pipe" });
});

// The outcome of the add-variant task in a project of one module, src/Main.elm, which the session
// turns from `before` into `after`
async function addVariantOutcome(t, before, after) {
  const plan = await planned(t, gitRepository(elmProject(t, { "src/Main.elm": before })), { check: ELM_MAKE });
  const { outcome, problems } = await judged(plan, "add-variant", standInAgent(t, `fs.writeFileSync("src/Main.elm", ${JSON.stringify(after)});`));
  return { outcome, problems };
}

// A module with the type Shape, written with `bar` in front of each variant after the first, and `name` below it
const shapeModule = (name, bar = "| ") =>
  ["module Main exposing (Shape(..), name)", "", "", "type Shape", "    = Circle", `    ${bar}Square`, `    ${bar}Triangle`, "", "", "name : Shape -> String", "name shape =", ...name].join("\n");

test("with the real compiler, a variant added in the style of its type without a space behind the bar passes", REAL, async (t) => {
  const name = ["    case shape of", "        Circle ->", '            "circle"', "", "        Square ->", '            "square"', "", "        Triangle ->", '            "triangle"', ""];
  const added = [...name, "        AddedByBenchmark ->", '            Debug.todo "AddedByBenchmark"', ""];
  const before = shapeModule(name, "|");
  const after = shapeModule(added, "|").replace("    |Triangle\n", "    |Triangle\n    |AddedByBenchmark\n");
  assert.deepEqual(await addVariantOutcome(t, before, after), { outcome: "passed", problems: [] });
});

test("with the real compiler, a branch that takes over the lines below it is told from one that ends where it should", REAL, async (t) => {
  const branch = ["        AddedByBenchmark ->", '            Debug.todo "later"'];
  const withVariant = (text) => text.replace("    | Triangle\n", "    | Triangle\n    | AddedByBenchmark\n");
  const outcome = (name, added) => addVariantOutcome(t, shapeModule(name), withVariant(shapeModule(added)));
  const passed = { outcome: "passed", problems: [] };

  // Put between "boxy" and the String.trim below it, the branch takes that line over, and Square loses it
  const trimmed = ["    case shape of", "        Circle ->", '            "circle"', "", "        Square ->", '            "boxy"', "                |> String.trim", "", "        Triangle ->", '            "triangle"', ""];
  assert.deepEqual(await outcome(trimmed, [...trimmed.slice(0, 6), "", ...branch, ...trimmed.slice(6)]), {
    outcome: "wrong-result",
    problems: ["a branch for AddedByBenchmark takes over the line below it, which is indented deeper than the branch's pattern"],
  });
  // How deep a pattern is indented is read where it begins, also where its arrow stands on a line further in
  const unaligned = trimmed.map((line) => line.replace(/^ +\|>/, "            |>"));
  const brackets = ["        ( AddedByBenchmark", "            ) ->", branch[1]];
  assert.deepEqual(await outcome(unaligned, [...unaligned.slice(0, 6), "", ...brackets, ...unaligned.slice(6)]), {
    outcome: "wrong-result",
    problems: ["a branch for AddedByBenchmark takes over the line below it, which is indented deeper than the branch's pattern"],
  });

  // A branch above another one, or above the end of its case, ends where it should
  const later = ["    case shape of", "        Circle ->", '            "circle"', "", "        Square ->", '            Debug.todo "later"', "", "        Triangle ->", '            Debug.todo "later"', ""];
  // Below its neighbour, with the same body, and above one with the same body
  assert.deepEqual(await outcome(later, [...later.slice(0, 7), ...branch, "", ...later.slice(7)]), passed);
  // Put first
  assert.deepEqual(await outcome(later, [later[0], ...branch, "", ...later.slice(1)]), passed);
  // Last in a file without a final line break
  const named = [...trimmed.slice(0, 6), ...trimmed.slice(7, -1)];
  assert.deepEqual(await outcome(named, [...named, "", ...branch]), passed);
  // In brackets that close below the case, and in a let that "in" follows
  const bracketed = ["    (case shape of", ...later.slice(1), "    )", "        |> String.trim", ""];
  assert.deepEqual(await outcome(bracketed, [...bracketed.slice(0, 10), ...branch, ...bracketed.slice(10)]), passed);
  const bound = ["    let", "        label =", ...later.slice(0, -1).map((line) => (line === "" ? "" : `        ${line}`)), "    in", "    label", ""];
  assert.deepEqual(await outcome(bound, [...bound.slice(0, 11), "", ...branch.map((line) => `        ${line}`), ...bound.slice(11)]), passed);
});

test("with the real compiler, a line below a branch is read where its literal begins, and a closing bracket or a comma ends the case", REAL, async (t) => {
  const branch = (indent) => [`${indent}AddedByBenchmark ->`, `${indent}    Debug.todo "later"`];
  const withVariant = (text) => text.replace("    | Triangle\n", "    | Triangle\n    | AddedByBenchmark\n");
  const outcome = (name, added) => addVariantOutcome(t, shapeModule(name), withVariant(shapeModule(added)));

  // Put between Debug.todo "round" and the string below it, the branch takes that string over as an argument
  const handedOn = ["    case shape of", "        Circle ->", '            "circle"', "", "        Square ->", '            Debug.todo "round"', '                "left behind"', "", "        Triangle ->", '            "triangle"', ""];
  assert.deepEqual(await outcome(handedOn, [...handedOn.slice(0, 6), "", ...branch("        "), ...handedOn.slice(6)]), {
    outcome: "wrong-result",
    problems: ["a branch for AddedByBenchmark takes over the line below it, which is indented deeper than the branch's pattern"],
  });

  // A bracket around the case that closes deeper than its patterns, and a comma of a tuple around it, end the case
  const closed = ["    (case shape of", "        Circle ->", '            "circle"', "", "        Square ->", '            "square"', "", "        Triangle ->", '            "triangle"', "            )", "        |> String.trim", ""];
  assert.deepEqual(await outcome(closed, [...closed.slice(0, 9), "", ...branch("        "), ...closed.slice(9)]), { outcome: "passed", problems: [] });
  const paired = ["    Tuple.first", "        ( case shape of", "            Circle ->", '                "circle"', "", "            Square ->", '                "square"', "", "            Triangle ->", '                "triangle"', "                , 1", "        )", ""];
  assert.deepEqual(await outcome(paired, [...paired.slice(0, 10), "", ...branch("            "), ...paired.slice(10)]), { outcome: "passed", problems: [] });
  // So do the brackets of a list and of a record
  const listed = ["    String.concat", ...paired.slice(1, 10).map((line) => line.replace("( case", "[ case")), "                ]", ""];
  assert.deepEqual(await outcome(listed, [...listed.slice(0, 10), "", ...branch("            "), ...listed.slice(10)]), { outcome: "passed", problems: [] });
  const recorded = ["    .label", "        { label =", ...paired.slice(1, 10).map((line) => (line === "" ? "" : `    ${line.replace("( case", "case")}`)), "                    }", ""];
  assert.deepEqual(await outcome(recorded, [...recorded.slice(0, 11), "", ...branch("                "), ...recorded.slice(11)]), { outcome: "passed", problems: [] });
});

test("with the real compiler, a module, a variant and a function named in letters outside ASCII are renamed whole", REAL, async (t) => {
  const sources = {
    "src/Café.elm": [
      "module Café exposing (État(..), libellé)",
      "",
      "",
      "type État",
      "    = Ouverte",
      "    | Fermée",
      "    | Complète",
      "",
      "",
      "libellé : État -> String",
      "libellé état =",
      "    case état of",
      "        Ouverte ->",
      '            "ouverte"',
      "",
      "        Fermée ->",
      '            "fermée"',
      "",
      "        Complète ->",
      '            "complète"',
      "",
    ].join("\n"),
    "src/Main.elm": "module Main exposing (shown)\n\nimport Café exposing (État(..))\n\n\nshown : String\nshown =\n    Café.libellé Fermée\n",
  };
  const plan = await planned(t, gitRepository(elmProject(t, sources)), { check: ELM_MAKE });
  const prompts = Object.fromEntries(plan.tasks.map((task) => [task.type, task.prompt.split(",")[0]]));
  assert.deepEqual(prompts, {
    "rename-function": "Rename the function `libellé` of the module `Café` (`src/Café.elm`) to `libelléRenamed`",
    "rename-variant": "Rename the variant `Fermée` of the custom type `État` in `src/Café.elm` to `FerméeRenamed`",
    "rename-module": "Rename the module `Café` to `CaféRenamed`. Move `src/Café.elm` to `src/CaféRenamed.elm`",
    "add-variant": "Add a variant `AddedByBenchmark`",
    "remove-variant": "Remove the variant `Fermée` from the custom type `État` in `src/Café.elm`. Remove every branch of a `case` whose pattern names `Fermée`",
  });

  // The agent takes the two names from the request, and writes the new one wherever the old one stands whole
  const agent = standInAgent(
    t,
    `const [, from, to] = /^Rename the \\w+ \`([^\`]+)\`.*? to \`([^\`]+)\`/.exec(prompt);
  const whole = new RegExp("(?<![\\\\p{L}\\\\d_])" + from + "(?![\\\\p{L}\\\\d_])", "gu");
  if (fs.existsSync("src/" + from + ".elm")) fs.renameSync("src/" + from + ".elm", "src/" + to + ".elm");
  for (const name of fs.readdirSync("src")) {
    fs.writeFileSync("src/" + name, fs.readFileSync("src/" + name, "utf8").replace(whole, to));
  }`
  );
  for (const type of ["rename-function", "rename-variant", "rename-module"]) {
    const { outcome, problems } = await judged(plan, type, agent);
    assert.deepEqual({ type, outcome, problems }, { type, outcome: "passed", problems: [] });
  }
});

test("with the real compiler, the plan leaves out a removal that does not compile and a field that a record of a package has", REAL, async (t) => {
  const sources = {
    "src/Signal.elm": [
      "module Signal exposing (Light(..), Page, describe, documentTitle)",
      "",
      "import Browser",
      "",
      "",
      "type Light",
      "    = Walk",
      "    | Wait",
      "    | Halt",
      "",
      "",
      "type alias Page =",
      "    { title : String",
      "    , id : Int",
      "    }",
      "",
      "",
      "describe : Light -> String",
      "describe light =",
      "    case light of",
      "        Walk ->",
      '            "walk"',
      "",
      "        Wait ->",
      '            "wait"',
      "",
      "        _ ->",
      '            "halt"',
      "",
      "",
      "documentTitle : Browser.Document msg -> String",
      "documentTitle document =",
      "    document.title",
      "",
    ].join("\n"),
    "src/Main.elm":
      'module Main exposing (main)\n\nimport Browser\nimport Html exposing (Html, text)\nimport Signal exposing (Light(..))\n\n\nmain : Html msg\nmain =\n    text (Signal.describe Halt ++ Signal.documentTitle (Browser.Document "t" []))\n',
  };
  const { stdout, tasks } = await planned(t, gitRepository(elmProject(t, sources)), { check: ELM_MAKE });
  // Halt is used in two files and the others in one, so it is tried first. Without it the catch-all
  // would match nothing that the branches above it do not, which the compiler rejects.
  assert.match(tasks.find((task) => task.type === "remove-variant").prompt, /^Remove the variant `Wait` /);
  // The rename of the field reaches the read of a record of a package, which then does not compile
  assert.equal(tasks.filter((task) => task.type === "remove-field").length, 0);
  assert.match(
    stdout,
    /^Fixture: no suitable target for remove-field\. The project did not compile once the plan had removed the field of the one target that was tried, or renamed it wherever the plan reads a use of it$/m
  );
});

test("with the real compiler, a module whose new path holds a file is no target, whatever the scan makes of that file", REAL, async (t) => {
  const modules = ["Alpha", "Beta", "Gamma"];
  const repo = elmProject(t, {
    ...Object.fromEntries(modules.map((module) => [`src/${module}.elm`, `module ${module} exposing (shown)\n\n\nshown : Int\nshown =\n    1\n`])),
    "src/Main.elm": `module Main exposing (total)\n\n${modules.map((module) => `import ${module}\n`).join("")}\n\ntotal : Int\ntotal =\n    ${modules.map((module) => `${module}.shown`).join(" + ")}\n`,
  });
  // A placeholder without a module line, a link whose end is gone, and a name in another letter case
  writeFileSync(join(repo, "src/AlphaRenamed.elm"), "-- module AlphaRenamed exposing (shown)\n");
  symlinkSync("Gone.elm", join(repo, "src/BetaRenamed.elm"));
  writeFileSync(join(repo, "src/gammarenamed.elm"), "-- module GammaRenamed exposing (shown)\n");
  gitRepository(repo);
  const ignoresCase = sameDirectory(repo, join(dirname(repo), basename(repo).toUpperCase()));
  const { stdout, tasks } = await planned(t, repo, { check: ELM_MAKE });
  const task = tasks.find((task) => task.type === "rename-module");
  if (ignoresCase) {
    assert.equal(task, undefined);
    assert.match(stdout, /Fixture: no suitable target for rename-module\. Its candidates were left out: 3 whose new path holds a file already\n/);
  } else {
    assert.match(task?.prompt ?? stdout, /^Rename the module `Gamma` to `GammaRenamed`\./);
  }
});

test("a run takes a plan only from the state of the benchmark that made it", async (t) => {
  const plan = await plannedFixture(t);
  // What a task expects is written into the plan, and another state of the code may check other things
  const path = join(plan.out, "plan.json");
  writeFileSync(path, JSON.stringify({ ...readJson(path), benchmark: "0000000" }));
  const ran = await run(plan, "idle", ["--arms", "baseline"]);
  assert.equal(ran.code, 1);
  assert.match(ran.stderr, /plan\.json was made by another state of the benchmark's code \(0000000, and this is .+\)\. What its tasks expect may not be what this code checks\. Plan again/);
  assert.deepEqual(readdirSync(join(plan.out, "runs")), []);
  rmSync(path);
  assert.match((await run(plan, "idle")).stderr, /^.*plan\.json does not exist\. Run the plan command first\.\n$/);

  // The benchmark imports modules of the wrapper too. workspace.mjs decides which source directories count, for one.
  const copy = await plannedCopy(t);
  appendFileSync(join(copy.root, "mcp-wrapper/workspace.mjs"), "\n");
  const edited = await runNode(copy.bench, ["run", "--config", copy.config, "--out", copy.out, "--arms", "baseline", "--agent", FAKE_AGENT]);
  assert.equal(edited.code, 1);
  assert.match(edited.stderr, /plan\.json was made by another state of the benchmark's code/);
});

test("a run is held to the recorded language server only while sessions of the lsp arm are left to do", async (t) => {
  const { root, binary, bench, config, out } = await plannedCopy(t);
  const held = { model: "claude-opus-5-5", maxBudgetUsd: 5, timeoutMin: 20, benchmark: stateOfSources(root, BENCHMARK_SOURCES), languageServer: "the recorded server", agent: "an agent that names no version", arms: ["lsp"] };
  mkdirSync(join(out, "runs"));
  const lspRecord = join(out, "runs/Fixture--rename-function--100--lsp--1.json");
  writeFileSync(lspRecord, JSON.stringify({ arm: "lsp", languageServer: held.languageServer }));
  writeFileSync(join(out, "run.json"), JSON.stringify(held));
  const command = ["run", "--config", config, "--out", out, "--only", "rename-function", "--agent", join(out, "missing-agent")];
  const ago = new Date(Date.now() - 3600000);
  const binaryText = readFileSync(binary);
  for (const state of ["stale", "missing", "different"]) {
    writeFileSync(binary, binaryText, { mode: 0o755 });
    if (state === "stale") utimesSync(binary, ago, ago);
    if (state === "missing") rmSync(binary);
    if (state === "different") appendFileSync(join(root, "mcp-wrapper/index.mjs"), "\n");
    const baseline = await runNode(bench, command);
    assert.equal(baseline.code, 1);
    // It got as far as session setup, past every server check, without starting a paid agent.
    assert.match(baseline.stderr, /Could not start .*missing-agent/);
    assert.doesNotMatch(baseline.stderr, /Usage:|lsp arm needs|MCP server|sessions that ran differently/);
    assert.deepEqual(JSON.parse(readFileSync(join(out, "run.json"), "utf-8")), held);
  }
  // No work remains in either arm, so the server is not needed then either.
  writeFileSync(join(out, "runs/Fixture--rename-function--100--baseline--1.json"), JSON.stringify({ arm: "baseline" }));
  assert.equal((await runNode(bench, command)).code, 0);
  // A later lsp session is still held to the server of the recorded ones.
  const later = await runNode(bench, [...command, "--repeat", "2"]);
  assert.equal(later.code, 1);
  assert.match(later.stderr, /records of sessions that ran differently: the language server/);
});

test("the command line names what is missing", async (t) => {
  const out = tempDir(t);
  const cases = [
    [["frobnicate"], /Unknown command "frobnicate"/],
    [["plan"], /--out is required/],
    [["plan", "--out", out], /--config is required/],
    [["run", "--out", out, "--config"], /Expected --<option> <value>, got "--config"/],
    [["plan", "--out", out, "--confg", "x.json"], /Unknown option --confg\. This command takes: --out, --config, --min-files/],
    [["report", "--out", out, "--repeat", "2"], /Unknown option --repeat\. This command takes: --out/],
    [["plan", "--out", out, "--config", "x.json", "--min-files", "0"], /--min-files must be a whole number of 1 or more/],
  ];
  for (const [args, message] of cases) {
    const result = await runNode(BENCH, args);
    assert.equal(result.code, 2, args.join(" "));
    assert.match(result.stderr, message);
  }
  // Inside a hook, git tells every git command where its repository is, and none of them would look at the config's
  for (const command of ["plan", "run"]) {
    const hooked = await runNode(BENCH, [command, "--out", out, "--config", "x.json"], { env: { ...process.env, GIT_DIR: join(out, ".git") } });
    assert.equal(hooked.code, 1);
    assert.doesNotMatch(hooked.stderr, /Usage:/);
    assert.match(hooked.stderr, /^GIT_DIR is set, so git would work in the repository it names and not in the codebases of the config\. Unset it and run again\.$/m);
  }
  const emptyReport = await runNode(BENCH, ["report", "--out", out]);
  assert.equal(emptyReport.code, 1);
  assert.doesNotMatch(emptyReport.stderr, /Usage:/);
  assert.match(emptyReport.stderr, /No run records in /);
  assert.match((await runNode(BENCH, ["--help"])).stdout, /^Usage: node benchmarks\/bench\.mjs <command>/);
});

// A copy of the benchmark and the wrapper in a checkout of their own, where a test builds the language server as it likes
function benchmarkCopy(t) {
  const { binary } = wrapperCopy(t);
  const root = join(binary, "../../..");
  cpSync(join(REPO, "benchmarks"), join(root, "benchmarks"), { recursive: true });
  cpSync(join(REPO, ".claude-plugin"), join(root, ".claude-plugin"), { recursive: true });
  return { root, binary, bench: join(root, "benchmarks/bench.mjs") };
}

// Put a stand-in for the language server into a benchmarkCopy, with the dependency file that cargo writes beside
// the binary: one rule that names it and the whole path of each source, with a backslash in front of a space
function buildStandIn({ root, binary }, sources = ["src/main.rs"]) {
  // It answers the two commands that "cli.mjs doctor" sends, which run sends too before a session of the lsp arm
  installLanguageServerStandIn(binary, `(message) => ({ "elm.syncWithDisk": { synced: true }, "elm.unreadRanges": { ranges: [] } })[message.params?.command] ?? null`);
  const [target, ...paths] = [binary, ...sources.map((file) => join(root, file))].map((path) => path.replaceAll(" ", "\\ "));
  writeFileSync(`${binary}.d`, `${target}: ${paths.join(" ")}\n`);
}

test("run checks its numbers and the language server before it starts a session", async (t) => {
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "A", repo: gitRepository(copyFixture(t)), check: ["true"] }] }));
  let runOut = tempDir(t);
  let runConfig = config;
  const run = (bench, args) => runNode(bench, ["run", "--out", runOut, "--config", runConfig, "--agent", join(runOut, "missing-agent"), ...args]);

  for (const [args, message] of [
    [["--concurrency", "0"], /--concurrency must be a whole number of 1 or more/],
    [["--max-budget-usd", "Infinity"], /--max-budget-usd must be a positive number/],
    // A timer takes a longer time for 1 millisecond, and every session would end at once
    [["--timeout-min", "40000"], /--timeout-min must be at most 35791, the longest that a timer of Node\.js waits/],
    [["--arms", "baseline,fast"], /Unknown arm "fast"\. Known: baseline, lsp/],
    // The levels that Claude Code takes for --effort, as it spells them
    [["--effort", "High"], /Unknown effort "High"\. Known: low, medium, high, xhigh, max/],
  ]) {
    const result = await run(BENCH, args);
    assert.equal(result.code, 2, args.join(" "));
    assert.match(result.stderr, message);
  }

  // A checkout where the language server was never built
  const copy = await plannedCopy(t);
  const { root, binary, bench } = copy;
  runOut = copy.out;
  runConfig = copy.config;
  rmSync(binary);
  const unbuilt = await run(bench, []);
  assert.equal(unbuilt.code, 1);
  assert.match(unbuilt.stderr, /^The lsp arm needs the language server, and .*elm_lsp is missing\. Run scripts\/setup\.sh to build it\./);

  // Built, and then a source was edited. The report would name the sources beside a binary of older ones.
  const ago = (hours) => new Date(Date.now() - hours * 3600 * 1000);
  const write = (file, hours) => {
    mkdirSync(dirname(join(root, file)), { recursive: true });
    writeFileSync(join(root, file), "fn main() {}\n");
    utimesSync(join(root, file), ago(hours), ago(hours));
  };
  for (const file of ["src/main.rs", "src/a module.rs", "src/bin/benchmark.rs", "Cargo.toml", "Cargo.lock"]) write(file, 2);
  // The other binaries under src/bin are no part of what cargo lists
  buildStandIn(copy, ["src/main.rs", "src/a module.rs", "Cargo.toml", "Cargo.lock"]);
  utimesSync(binary, ago(1), ago(1));
  write("src/main.rs", 0);
  // The stand-in agent is missing, so a valid server cannot start a paid session.
  const pastServer = /Could not start .*missing-agent/;
  const stale = (file) => new RegExp(`^The lsp arm needs a language server built from its sources as they are, and .*elm_lsp is older than ${file}\\. Run scripts/setup\\.sh to build it again\\.`);
  const edited = await run(bench, []);
  assert.equal(edited.code, 1);
  assert.match(edited.stderr, stale("src/main\\.rs"));
  // The baseline arm has no language server
  assert.match((await run(bench, ["--arms", "baseline"])).stderr, pastServer);
  // Built again. An edit to another binary leaves this one as it was, and so does the build that follows it.
  utimesSync(binary, ago(0), ago(0));
  write("src/bin/benchmark.rs", -1);
  assert.match((await run(bench, [])).stderr, pastServer);
  // A file of this binary. git tracks none of them here, and cargo builds them all the same.
  write("src/a module.rs", -1);
  assert.match((await run(bench, [])).stderr, stale("src/a module\\.rs"));
  // Built again. A checkout writes the manifest and the lock file again, and cargo builds nothing new for that.
  utimesSync(binary, ago(-2), ago(-2));
  write("Cargo.toml", -3);
  write("Cargo.lock", -3);
  assert.match((await run(bench, [])).stderr, pastServer);

  // Nobody knows what a binary was built from where cargo's list is missing, or where none of the files it names is
  // there any more, as after the checkout was moved. The report would name sources all the same.
  const list = readFileSync(`${binary}.d`, "utf-8");
  rmSync(`${binary}.d`);
  const unlisted = await run(bench, []);
  assert.equal(unlisted.code, 1);
  assert.match(unlisted.stderr, /^The lsp arm needs a language server whose sources are known, and .*elm_lsp\.d, the list of the files it was built from, is missing\. Build it with scripts\/setup\.sh, which writes that list\./);
  writeFileSync(`${binary}.d`, list.replaceAll(root, join(root, "moved")));
  const gone = await run(bench, []);
  assert.equal(gone.code, 1);
  assert.match(gone.stderr, /^The lsp arm needs a language server whose sources are known, and none of the files that .*elm_lsp\.d names as its sources is there any more, as after the checkout was moved\. Build it again with scripts\/setup\.sh/);
  assert.match((await run(bench, ["--arms", "baseline"])).stderr, pastServer);

  // A binary built after its sources that exits at once. The wrapper would start it at a session's first tool call.
  const planned = await plannedCopy(t);
  writeFileSync(planned.binary, "#!/bin/sh\nexit 3\n");
  // The stand-in notes each session it starts, the isolation check's among them
  const started = join(tempDir(t), "started");
  const agent = join(tempDir(t), "agent.mjs");
  writeFileSync(agent, `#!${process.execPath}\nimport { appendFileSync } from "fs";\nappendFileSync(${JSON.stringify(started)}, "started\\n");\nawait import(${JSON.stringify(FAKE_AGENT)});\n`);
  chmodSync(agent, 0o755);
  const runPlanned = (...arms) =>
    runNode(planned.bench, ["run", "--config", planned.config, "--out", planned.out, "--agent", agent, "--only", "rename-function", ...arms], {
      env: { ...process.env, FAKE_AGENT: "solve" },
    });
  const dead = await runPlanned();
  assert.equal(dead.code, 1, dead.stderr);
  assert.match(dead.stderr, /^The lsp arm needs a language server that starts and answers, and the checks of "cli\.mjs doctor" fail:\n(.*\n)*fail +language server +.*elm_lsp did not start: LSP process exited with code 3$/m);
  assert.equal(existsSync(started), false, "no session started, and no isolation check");
  assert.deepEqual(readdirSync(join(planned.out, "runs")), []);
  // The baseline arm starts no language server
  const baseline = await runPlanned("--arms", "baseline");
  assert.equal(baseline.code, 0, baseline.stderr);
});

test("run starts no session after its MCP pre-flight fails", async (t) => {
  const { root, bench, config, out } = await plannedCopy(t);
  writeFileSync(join(root, "mcp-wrapper/index.mjs"), "process.exit(3);\n");
  const started = join(tempDir(t), "started");
  const agent = join(tempDir(t), "agent.mjs");
  writeFileSync(agent, `#!${process.execPath}\nimport { writeFileSync } from "fs"; writeFileSync(${JSON.stringify(started)}, "started");\n`, { mode: 0o755 });
  const ran = await runNode(bench, ["run", "--config", config, "--out", out, "--agent", agent]);
  assert.equal(ran.code, 1, ran.stderr);
  assert.match(ran.stderr, /MCP server "elm-lsp" ended before it answered initialize and tools\/list/);
  assert.doesNotMatch(ran.stderr, /Usage:/);
  assert.equal(existsSync(started), false);
  assert.deepEqual(readdirSync(join(out, "runs")), []);
});

test("Ctrl-C during the MCP pre-flight keeps the sessions from starting", async (t) => {
  const { root, bench, config, out } = await plannedCopy(t);
  const asked = join(tempDir(t), "asked");
  writeFileSync(join(root, "mcp-wrapper/index.mjs"), `import { writeFileSync } from "fs";\nwriteFileSync(${JSON.stringify(asked)}, "asked");\nsetInterval(() => {}, 1000);\n`);
  const started = join(tempDir(t), "started");
  const agent = join(tempDir(t), "agent.mjs");
  writeFileSync(agent, `#!${process.execPath}\nimport { writeFileSync } from "fs"; writeFileSync(${JSON.stringify(started)}, "started");\n`, { mode: 0o755 });
  const running = start(t, [bench, "run", "--config", config, "--out", out, "--agent", agent]);
  // The server is started, and the pre-flight waits for its answer
  await waitFor(() => existsSync(asked));
  assert.ok(existsSync(asked), "the pre-flight started the server");
  running.child.kill("SIGINT");
  assert.deepEqual(await running.ended, [130, null]);
  assert.equal(running.said, "Interrupted. Whatever was running has been ended. Finished sessions keep their records, and the same command picks up from there.\n");
  assert.equal(existsSync(started), false, "no session started, and no isolation check");
  assert.deepEqual(readdirSync(join(out, "runs")), []);
});

// A benchmarkCopy whose language server is built from what git holds, with a plan of the fixture
async function plannedCopy(t) {
  const copy = benchmarkCopy(t);
  const { root, bench } = copy;
  mkdirSync(join(root, "src"));
  writeFileSync(join(root, "src/main.rs"), "fn main() {}\n");
  git(root, "init", "--quiet");
  git(root, "add", "src", "mcp-wrapper");
  git(root, "commit", "--quiet", "--message", "sources");
  buildStandIn(copy);
  return { ...copy, ...(await planned(t, gitRepository(copyFixture(t)), { bench, check: BUILD_MAIN })) };
}

test("a resumed run is held to the language server's version and sources, and not to when its binary was built", async (t) => {
  const { root, binary, bench, config, out } = await plannedCopy(t);
  const runIn = (dir, ...more) =>
    runNode(bench, ["run", "--config", config, "--out", dir, "--agent", FAKE_AGENT, "--only", "rename-function", "--arms", "lsp", ...more], {
      env: { ...process.env, FAKE_AGENT: "solve" },
    });
  const run = (...more) => runIn(out, ...more);
  const recorded = (repetition) => readJson(out, "runs", `Fixture--rename-function--100--lsp--${repetition}.json`).languageServer;

  const first = await run();
  assert.equal(first.code, 0, first.stderr);
  // The record names the build, and the run is held to the rest
  const held = readJson(out, "run.json").languageServer;
  assert.match(held, /^\S+ \([0-9a-f]{40}\)$/);
  assert.match(recorded(1), new RegExp(`^${held.replace(/[()]/g, "\\$&")}, built \\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d UTC$`));
  // Built again from the same sources, an hour later
  const later = new Date(Date.now() + 3600 * 1000);
  utimesSync(binary, later, later);
  const rebuilt = await run("--repeat", "2");
  assert.equal(rebuilt.code, 0, rebuilt.stderr);
  assert.notEqual(recorded(2), recorded(1));
  // The other binaries under src/bin are programs of their own, edited or committed
  mkdirSync(join(root, "src/bin"));
  writeFileSync(join(root, "src/bin/benchmark.rs"), "fn main() {}\n");
  assert.equal((await run("--repeat", "3")).code, 0);
  git(root, "add", "src/bin");
  git(root, "commit", "--quiet", "--message", "another binary");
  assert.equal((await run("--repeat", "4")).code, 0);
  assert.equal(recorded(4), recorded(2));
  // Other sources are another server
  writeFileSync(join(root, "src/main.rs"), "fn main() { }\n");
  const edited = await run("--repeat", "5");
  assert.equal(edited.code, 1);
  assert.match(edited.stderr, /holds records of sessions that ran differently: the language server was \S+ \([0-9a-f]{40}\) and is now \S+ \([0-9a-f]{40}, with uncommitted changes [0-9a-f]{8}\)\. Run as before/);

  // A directory where the lsp arm never ran is held to no language server
  const alone = join(tempDir(t), "out");
  mkdirSync(alone);
  cpSync(join(out, "plan.json"), join(alone, "plan.json"));
  assert.equal((await runIn(alone, "--arms", "baseline")).code, 0);
  // Nor after a run of the lsp arm whose session lost the API at its first request. No record names its server.
  const lost = await runNode(bench, ["run", "--config", config, "--out", alone, "--agent", FAKE_AGENT, "--only", "rename-function", "--arms", "lsp"], {
    env: { ...process.env, FAKE_AGENT: "unreachable" },
  });
  assert.equal(lost.code, 1);
  assert.match(lost.stderr, /the session ended before the model answered once .*\. Nothing was recorded for it\./);
  appendFileSync(join(root, "mcp-wrapper/index.mjs"), "\n");
  const baseline = await runIn(alone, "--arms", "baseline", "--repeat", "2");
  assert.equal(baseline.code, 0, baseline.stderr);
  // From the first run of the lsp arm there, later lsp sessions are held to that server
  const joined = await runIn(alone, "--repeat", "2");
  assert.equal(joined.code, 0, joined.stderr);
  writeFileSync(join(root, "src/main.rs"), "fn main() {   }\n");
  const serverBeforeBaseline = readJson(alone, "run.json").languageServer;
  const after = await runIn(alone, "--arms", "baseline", "--repeat", "3");
  assert.equal(after.code, 0, after.stderr);
  assert.equal(readJson(alone, "run.json").languageServer, serverBeforeBaseline);
  const lspAfter = await runIn(alone, "--repeat", "3");
  assert.equal(lspAfter.code, 1);
  assert.match(lspAfter.stderr, /holds records of sessions that ran differently: the language server was \S+ \([0-9a-f]{40}, with uncommitted changes ([0-9a-f]{8})\) and is now \S+ \([0-9a-f]{40}, with uncommitted changes (?!\1)[0-9a-f]{8}\)\. Run as before/);
});

test("a run stops before a session of the lsp arm, and after one, once the language server of this checkout has changed", async (t) => {
  // Each session of the arm starts the server afresh from the checkout, at its first tool call and again after ten idle
  // minutes, and this stand-in changes the checkout in each session on a task. Here the first session may have run
  // another server than the run began with.
  const changes = [
    // An edit to the wrapper, which the session would load once it starts the server again
    [
      (root) => `fs.appendFileSync(${JSON.stringify(join(root, "mcp-wrapper/index.mjs"))}, "\\n")`,
      /^The language server was \S+ \([0-9a-f]{40}\) when this run began, and is now \S+ \([0-9a-f]{40}, with uncommitted changes [0-9a-f]{8}\)\. The session of the lsp arm that ran meanwhile may have run another one, and nothing was recorded for it\. .*leave the checkout as it is while a run goes on\.$/m,
    ],
    // A source written again with what it held, as a checkout of another branch and back writes it. The sources are as
    // they were, and the binary is older than one of them.
    [
      (root) => `const later = new Date(Date.now() + 3600 * 1000); fs.utimesSync(${JSON.stringify(join(root, "src/main.rs"))}, later, later)`,
      /^The lsp arm needs a language server built from its sources as they are, and .*elm_lsp is older than src\/main\.rs\. Run scripts\/setup\.sh to build it again\.$/m,
    ],
  ];
  // A copy of this checkout, planned, and a run of two sessions of each of `arms` on one task with a stand-in that makes
  // `change` in the sessions where `when` holds
  const runChanging = async (change, arms, when = "true") => {
    const { root, bench, config, out } = await plannedCopy(t);
    const agent = join(tempDir(t), "agent.mjs");
    writeFileSync(
      agent,
      `#!${process.execPath}
import * as fs from "fs";
const args = process.argv.slice(2);
if (!args[args.indexOf("--print") + 1].includes("SENTINEL") && ${when}) {
  ${change(root)};
}
await import(${JSON.stringify(FAKE_AGENT)});
`
    );
    chmodSync(agent, 0o755);
    const ran = await runNode(bench, ["run", "--config", config, "--out", out, "--agent", agent, "--only", "rename-function", "--arms", arms, "--repeat", "2"], {
      env: { ...process.env, FAKE_AGENT: "solve" },
    });
    return { ran, files: readdirSync(join(out, "runs")).sort() };
  };
  // The session during which the checkout changed leaves no record, no transcript and no patch
  for (const [change, message] of changes) {
    const { ran, files } = await runChanging(change, "lsp");
    assert.equal(ran.code, 1, ran.stderr);
    assert.match(ran.stderr, message);
    assert.deepEqual(files, []);
  }
  // A session of the baseline that goes first changes the checkout, and the session of the lsp arm after it does not start
  const inBaseline = `Object.keys(JSON.parse(args[args.indexOf("--mcp-config") + 1]).mcpServers).length === 0`;
  const before = await runChanging(changes[0][0], "lsp,baseline", inBaseline);
  assert.equal(before.ran.code, 1, before.ran.stderr);
  assert.match(before.ran.stderr, /^The language server was .* A session of the lsp arm would run another server than its record names\. /m);
  assert.deepEqual(before.files, ["jsonl", "json", "patch"].map((ending) => `Fixture--rename-function--100--baseline--1.${ending}`).sort());
  // A session of the baseline starts no server. A run of the baseline alone goes on while the checkout changes.
  const { ran, files } = await runChanging(changes[0][0], "baseline");
  assert.equal(ran.code, 0, ran.stderr);
  assert.deepEqual(
    files.filter((file) => file.endsWith(".json")),
    ["Fixture--rename-function--100--baseline--1.json", "Fixture--rename-function--100--baseline--2.json"]
  );
});

// Records as bench.mjs writes and reads them, for a test that calls the probe without the command line
const probeFiles = {
  readJson,
  writeJson: (path, value) => writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`),
};

test("the probe judges each tool call as a session, tells a refusal from an error and puts the checkout back after each target", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const out = tempDir(t);
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check: BUILD_ALL }] }));
  const [codebase] = loadConfig(config).codebases;

  // Stands in for the tools. Each call notes whether it found the checkout as the commit has it.
  const found = [];
  const edit = (path, change) => writeFileSync(path, change(readFileSync(path, "utf-8")));
  const everywhere = (root, from, to) => {
    for (const file of readdirSync(join(root, "src"))) edit(join(root, "src", file), (text) => text.replace(new RegExp(`\\b${from}\\b`, "g"), to));
  };
  const call = async (name, args) => {
    const root = dirname(dirname(args.file_path));
    found.push(git(root, "status", "--porcelain", "--untracked-files=all"));
    if (name === "elm_rename_function" && args.old_name === "defaultUser") everywhere(root, args.old_name, args.newName);
    else if (name === "elm_rename_function" && args.old_name === "formatName") {
      // The rename, and a string that it had no business with
      everywhere(root, args.old_name, args.newName);
      edit(join(root, "src/Utils.elm"), (text) => text.replace('"Hello, "', '"Hi, "'));
    } else if (name === "elm_rename_function") throw new ToolError(`Error: Cannot rename greet to ${args.newName}: at src/Utils.elm:3 a local ${args.newName} would shadow the renamed function, which Elm does not allow. No file was changed`);
    else if (name === "elm_rename_field") edit(args.file_path, (text) => text.replace("name : String", "nameRenamed : String -- BROKEN"));
    else if (name === "elm_rename_file" && args.file_path.endsWith("Utils.elm")) {
      everywhere(root, "Utils", "UtilsRenamed");
      renameSync(args.file_path, join(root, "src", args.new_name));
    } else if (name === "elm_rename_file") {
      // Half a change, and then the server is gone
      edit(args.file_path, (text) => text.replace("module Types", "module TypesRenamed"));
      throw new ToolError("Request workspace/executeCommand timed out");
    } else if (name === "elm_add_variant") return "Successfully: Added variant";
    else if (name === "elm_rename_type") everywhere(root, args.old_name, args.newName);
    else if (name === "elm_move_function" && args.function_name === "greet") throw new ToolError("Moving greet would create an import cycle");
    return `${name} done`;
  };
  const settings = { out, minFiles: 1, perType: 30, only: "", languageServer: "the test's", assertServer: () => {}, ...probeFiles, call };
  const records = await probeCodebase(codebase, settings);
  const outcomes = Object.fromEntries(records.map(({ type, key, outcome, unmet }) => [`${type} ${key}`, [outcome, ...unmet]]));
  assert.deepEqual(outcomes, {
    "rename-function src/Types.elm:defaultUser": ["solved"],
    "rename-function src/Utils.elm:formatName": ["wrong-result", "renames-only"],
    "rename-function src/Utils.elm:greet": ["tool-refused"],
    "rename-field src/Types.elm:User.name": ["does-not-compile"],
    "rename-module src/Utils.elm": ["solved"],
    "rename-module src/Types.elm": ["tool-error"],
    // The stand-in compiler breaks with the variant added to either type
    "add-variant src/TestRemoveVariant.elm:Color": ["wrong-result", "type-has-variant", "adds-variant-and-branches"],
    "add-variant src/TestRemoveVariant.elm:Message": ["wrong-result", "type-has-variant", "adds-variant-and-branches"],
    "rename-type src/Types.elm:User": ["solved"],
    // A move that changed nothing, and one that the tool refused
    "move-function src/Types.elm:defaultUser": ["wrong-result", "declares-function", "lacks-function"],
    "move-function src/Utils.elm:formatName": ["wrong-result", "declares-function", "lacks-function"],
    "move-function src/Utils.elm:greet": ["tool-refused"],
    // Tools that change nothing leave every variant and field where it was
    ...Object.fromEntries(
      [
        "remove-variant src/Main.elm:Msg.Decrement",
        "remove-variant src/Main.elm:Msg.Increment",
        "remove-variant src/TestRemoveVariant.elm:Color.Blue",
        "remove-variant src/TestRemoveVariant.elm:Color.Green",
        "remove-variant src/TestRemoveVariant.elm:Color.Unused",
        "remove-variant src/TestRemoveVariant.elm:Message.ImageMsg",
        "remove-variant src/TestRemoveVariant.elm:Message.SystemMsg",
        "remove-variant src/TestRemoveVariant.elm:Message.TextMsg",
        "remove-variant src/TestRemoveVariant.elm:Status.Active",
        "remove-variant src/TestRemoveVariant.elm:Status.Inactive",
      ].map((key) => [key, ["wrong-result", "type-lacks-variant", "removes-only"]])
    ),
    "remove-field src/Main.elm:Model.count": ["wrong-result", "alias-lacks-field", "removes-only"],
    "remove-field src/Main.elm:Model.user": ["wrong-result", "alias-lacks-field", "removes-only"],
  });
  // Every call found the checkout as the commit has it, after a change, a broken build, a move and half a change
  const twoCalls = records.filter((record) => ["add-variant", "remove-variant", "remove-field"].includes(record.type)).length;
  assert.equal(found.length, records.length + twoCalls, "add-variant and the removals make two calls each");
  assert.deepEqual(new Set(found), new Set([""]));
  // The tool's own words are kept, with what it changed
  const [refused, failed] = ["greet", "src/Types.elm"].map((end) => records.find((record) => record.key.endsWith(end) && record.outcome.startsWith("tool")));
  assert.match(refused.text, /^Error: Cannot rename greet to greetRenamed: at src\/Utils\.elm:3 a local greetRenamed would shadow/);
  assert.deepEqual([refused.diff, refused.checkSeconds], [{ files: 0, added: 0, removed: 0 }, null]);
  assert.equal(failed.text, "Request workspace/executeCommand timed out");
  assert.deepEqual(failed.diff, { files: 1, added: 1, removed: 1 });
  const wrong = records.find((record) => record.outcome === "wrong-result" && record.type === "rename-function");
  assert.match(wrong.problems[0], /src\/Utils\.elm changed in more than the name: "Hello, " became "Hi, "/);
  assert.equal(typeof wrong.checkSeconds, "number");
  // The records and the patches are in the output directory, the checkout is gone and the repository as it was
  const written = readJson(out, "probe", "Fixture.json");
  assert.deepEqual(written.records, records);
  assert.equal(written.commit, git(repo, "rev-parse", "HEAD").trim());
  assert.equal(readdirSync(join(out, "probe", "Fixture")).length, records.length - 2, "a refusal changed nothing, and leaves no patch");
  assert.deepEqual(readdirSync(join(out, "work")), []);
  assert.equal(worktreesOf(repo), 1);
  assert.equal(git(repo, "status", "--porcelain"), "");

  // Started again after the repository moved on, it stays on the commit of its records and calls no
  // tool for a target that has its record
  writeFileSync(join(repo, "src/Later.elm"), "module Later exposing (later)\n\n\nlater : Int\nlater =\n    1\n");
  git(repo, "add", "-A");
  git(repo, "commit", "--quiet", "--message", "later");
  const again = await probeCodebase(codebase, { ...settings, call: () => assert.fail("a target with a record was probed again") });
  assert.deepEqual(again, records);
  assert.equal(readJson(out, "probe", "Fixture.json").commit, written.commit);
  // Records made under other settings would be counted with the new ones
  await assert.rejects(
    probeCodebase(codebase, { ...settings, minFiles: 2 }),
    /Fixture\.json holds records that were made differently: --min-files was 1 and is now 2\. Probe as before, or use another --out\./
  );
  await assert.rejects(probeCodebase(codebase, { ...settings, languageServer: "another" }), /the language server was "the test's" and is now "another"/);
});

test("the probe drives the real language server, and tells a rename that it got right from one that it got wrong", async (t) => {
  // The language server leaves the snapshots and migrations of Lamdera under src/Evergreen as they are, so a
  // module rename keeps an import of the module there. The stand-in compiler takes the result and the verdict
  // does not. The name of the module in elm.json changes, and in a string it stays, both as the verdict wants.
  const repo = tempDir(t);
  mkdirSync(join(repo, "src/Shop"), { recursive: true });
  mkdirSync(join(repo, "src/Evergreen/Migrate"), { recursive: true });
  writeFileSync(join(repo, "src/Evergreen/Migrate/V2.elm"), "module Evergreen.Migrate.V2 exposing (version)\n\nimport Shop.Units\n\n\nversion : Int\nversion =\n    2\n");
  const elmJson = JSON.parse(readFileSync(join(REPO, "tests/fixture/elm.json"), "utf-8"));
  writeFileSync(join(repo, "elm.json"), JSON.stringify({ ...elmJson, "exposed-modules": ["Shop.Units"] }));
  writeFileSync(join(repo, "src/Shop/Units.elm"), "module Shop.Units exposing (Weight, grams)\n\n\ntype alias Weight =\n    Int\n\n\ngrams : Int -> Weight\ngrams amount =\n    amount\n");
  writeFileSync(
    join(repo, "src/Main.elm"),
    'module Main exposing (main)\n\nimport Html exposing (Html, text)\nimport Shop.Units\n\n\nweightType : String\nweightType =\n    "Shop.Units.Weight"\n\n\nmain : Html msg\nmain =\n    text (weightType ++ String.fromInt (Shop.Units.grams 5))\n'
  );
  gitRepository(repo);
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Shop", repo, check: [process.execPath, FAKE_COMPILER, "src/Main.elm", "src/Evergreen/Migrate/V2.elm"] }] }));
  const out = join(tempDir(t), "out");
  // The migration would take the function in a move, which is not what this test is about
  const probe = () => runNode(BENCH, ["probe", "--config", config, "--out", out, "--min-files", "1", "--only", "rename"]);

  const probed = await probe();
  assert.equal(probed.code, 0, probed.stderr);
  const { records } = JSON.parse(readFileSync(join(out, "probe", "Shop.json"), "utf-8"));
  assert.deepEqual(
    records.map(({ type, key, outcome, unmet }) => [type, key, outcome, unmet]),
    [
      ["rename-function", "src/Shop/Units.elm:grams", "solved", []],
      ["rename-module", "src/Shop/Units.elm", "wrong-result", ["no-import-of"]],
    ]
  );
  assert.match(records[0].text, /^Renamed function "grams" to "gramsRenamed"/);
  assert.deepEqual(records[1].problems, ["Shop.Units is still imported by src/Evergreen/Migrate/V2.elm"]);
  const patches = readdirSync(join(out, "probe", "Shop")).map((name) => readFileSync(join(out, "probe", "Shop", name), "utf-8"));
  assert.ok(patches.some((patch) => patch.includes('+{"type":"application",') && patch.includes('"exposed-modules":["Shop.UnitsRenamed"]}')), patches.join("\n"));
  // A line per task type on stderr, and counts on stdout and in probe.json, which name nothing of the codebase
  assert.match(probed.stderr, /^Shop: rename-function, 1 of 1 target: 1 solved, in \d+ s$/m);
  assert.match(probed.stderr, /^Shop: rename-module, 1 of 1 target: 1 wrong-result, in \d+ s$/m);
  assert.match(probed.stdout, /^Shop +rename-module +all +1 +0 +1 +0 +0 +0$/m);
  const summary = readFileSync(join(out, "probe.json"), "utf-8");
  assert.doesNotMatch(summary + probed.stdout, /Units|grams|Weight/);
  assert.equal(worktreesOf(repo), 1);
  assert.equal(git(repo, "status", "--porcelain"), "");

  // Given again, the command finds every target recorded and writes the same counts
  const recordsBefore = readFileSync(join(out, "probe", "Shop.json"), "utf-8");
  const again = await probe();
  assert.equal(again.code, 0, again.stderr);
  assert.equal(again.stdout, probed.stdout);
  assert.equal(readFileSync(join(out, "probe", "Shop.json"), "utf-8"), recordsBefore);
  // A text that names no task type is a mistake
  const none = await runNode(BENCH, ["probe", "--config", config, "--out", out, "--only", "rename-nothing"]);
  assert.equal(none.code, 1);
  assert.match(none.stderr, /^No task type of the config's codebases has "rename-nothing" in its id\./);
});

test("Ctrl-C in the middle of a probe keeps the records of the targets that finished, and the same command does the rest", async (t) => {
  const repo = gitRepository(copyFixture(t));
  const config = join(tempDir(t), "config.json");
  writeFileSync(config, JSON.stringify({ codebases: [{ label: "Fixture", repo, check: BUILD_ALL }] }));
  const out = join(tempDir(t), "out");
  const args = [BENCH, "probe", "--config", config, "--out", out, "--min-files", "1"];
  // Each build takes a while, so the probe is still at work when the first task type is done
  const probing = start(t, args, { FAKE_COMPILER_DELAY_MS: "300" });
  await waitFor(() => /rename-function, 3 of 3 targets/.test(probing.said), 30000);
  probing.child.kill("SIGINT");
  assert.deepEqual(await probing.ended, [130, null], probing.said);
  assert.match(probing.said, /^Interrupted\. Whatever was running has been ended\. Finished targets keep their records, and the same command picks up from there\.$/m);
  const kept = readJson(out, "probe", "Fixture.json").records;
  assert.ok(kept.length >= 3 && kept.length < 24, `${kept.length} records`);
  assert.equal(existsSync(join(out, "lock")), false);
  assert.deepEqual(readdirSync(join(out, "work")), []);
  assert.equal(worktreesOf(repo), 1);

  const resumed = await runNode(BENCH, args.slice(1));
  assert.equal(resumed.code, 0, resumed.stderr);
  const { records } = readJson(out, "probe", "Fixture.json");
  assert.deepEqual(records.slice(0, kept.length), kept);
  assert.equal(records.length, 24);
});
