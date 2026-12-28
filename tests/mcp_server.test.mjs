/**
 * The MCP server as a harness sees it: what it lists and how it answers.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import {
  chmodSync,
  cpSync,
  existsSync,
  linkSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  truncateSync,
  utimesSync,
  writeFileSync,
} from "fs";
import { basename, delimiter, dirname, join } from "path";
import { once } from "node:events";
import { request } from "node:http";
import { setTimeout as sleep } from "node:timers/promises";
import { LATEST_PROTOCOL_VERSION } from "@modelcontextprotocol/sdk/types.js";
import { KEEP_ALIVE_MS, SESSION_IDLE_MS } from "../mcp-wrapper/sessions.mjs";
import { PATH_ARGUMENTS, tools } from "../mcp-wrapper/tools.mjs";
import {
  callTool,
  connect,
  connectOverHttp,
  copyFixture,
  installLanguageServerStandIn,
  installLocalTool,
  installTool,
  REPO,
  runNode,
  runsUntil,
  SERVER,
  tempDir,
  wrapperCopy,
} from "./support.mjs";

// Root reads and writes every file, whatever its permissions say
const asRoot = process.getuid?.() === 0 && "permissions do not hold root back";

// The text of every Elm file in the project's src
function sourcesOf(project) {
  const src = join(project, "src");
  const names = readdirSync(src, { recursive: true }).filter((name) => name.endsWith(".elm"));
  return Object.fromEntries(names.sort().map((name) => [name, readFileSync(join(src, name), "utf-8")]));
}

// Add a source directory to the project's elm.json.
function addSourceDirectory(project, directory) {
  const elmJson = JSON.parse(readFileSync(join(project, "elm.json"), "utf-8"));
  elmJson["source-directories"].push(directory);
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));
}

// Rename or move formatName, which stands on line 7 of Utils.elm. Main.elm imports it by name and calls it.
const renameFormatName = (client, project, old_name = "formatName", newName = "shout") =>
  callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name, newName });
const moveFormatName = (client, project, target) =>
  callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 6,
    character: 0,
    function_name: "formatName",
    target_module: join(project, "src", target),
  });

test("a relative path resolves against the server's working directory", async (t) => {
  const project = copyFixture(t);
  const elsewhere = tempDir(t);

  const inProject = await connect(t, { cwd: project });
  const found = await callTool(inProject, "elm_symbols", { file_path: "src/Types.elm" });
  assert.match(found.text, /Found 4 symbols/);

  // From another directory the same path points nowhere, and the error shows where it pointed
  const outside = await connect(t, { cwd: elsewhere });
  const lost = await callTool(outside, "elm_symbols", { file_path: "src/Types.elm" });
  assert.equal(lost.isError, true);
  assert.ok(lost.text.includes(join(elsewhere, "src/Types.elm")), lost.text);
});

test("one server serves several projects in turn", async (t) => {
  const first = copyFixture(t, "first");
  const second = copyFixture(t, "second");
  const client = await connect(t, { cwd: tempDir(t) });

  for (const project of [first, second, first, second]) {
    const symbols = await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") });
    assert.deepEqual(symbols, {
      text: "Found 4 symbols:\nUser (Event) at line 4\ndefaultUser (Function) at line 11\nGuest (Event) at line 19\ncreateGuest (Function) at line 24",
      isError: false,
    });
  }
});

// The second name holds characters that URL libraries disagree about escaping
for (const name of ["my élm project", "a~b [1] ^c|d #2 50%"]) {
  test(`a project in a directory called "${name}" works end to end`, async (t) => {
    const project = copyFixture(t, name);
    const client = await connect(t, { cwd: tempDir(t) });
    const utils = join(project, "src/Utils.elm");
    const original = readFileSync(utils, "utf-8");

    const definition = await callTool(client, "elm_definition", {
      file_path: join(project, "src/Main.elm"),
      line: 30,
      character: 13,
    });
    assert.equal(definition.text, `Definition at ${join(project, "src/Types.elm")}:12:0`);

    // formatName is defined in Utils.elm and used in Main.elm
    const rename = await renameFormatName(client, project);
    assert.equal(rename.isError, false, rename.text);
    assert.match(rename.text, /Applied 6 edit\(s\) in 2 file\(s\)/);
    assert.match(readFileSync(utils, "utf-8"), /^shout name =$/m);
    assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /shout model\.user\.name/);
    // A second refactoring works on what the first one wrote
    const back = await renameFormatName(client, project, "shout", "formatName");
    assert.match(back.text, /Applied 6 edit\(s\) in 2 file\(s\)/);
    assert.equal(readFileSync(utils, "utf-8"), original);
  });
}

test("two calls for one project at the same time run one after the other", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  const rename = (line, old_name, newName) => callTool(client, "elm_rename_function", { file_path: utils, line, character: 0, old_name, newName });

  // Sent together, as a harness does when the model asks for two tool calls in one turn
  const answers = await Promise.all([rename(6, "formatName", "formatTheName"), rename(11, "greet", "welcome")]);

  assert.deepEqual(answers.map((answer) => answer.isError), [false, false]);
  // Computed from the same text, the second rename would write its edits where the first moved everything along
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import Utils exposing \(formatTheName, welcome\)$/m);
  assert.match(readFileSync(utils, "utf-8"), /^module Utils exposing \(formatTheName, welcome, helper\)$/m);
});

test("calls that read are answered while the compiler of another one runs, and a refactoring waits for its end", async (t) => {
  const project = copyFixture(t);
  const bin = tempDir(t);
  const done = join(bin, "done");
  installTool(bin, "elm", runsUntil(done));
  const client = await connect(t, { cwd: project, env: { PATH: `${bin}:${process.env.PATH}` } });
  const order = [];
  const noted = async (name, call) => {
    const { text } = await call;
    order.push(name);
    return text;
  };
  const symbols = () => callTool(client, "elm_symbols", { file_path: join(project, "src/Utils.elm") });

  const report = noted("diagnostics", callTool(client, "elm_diagnostics", { file_path: join(project, "src/Main.elm") }));
  const before = noted("symbols", symbols());
  const renamed = noted("rename", renameFormatName(client, project));
  const after = noted("symbols again", symbols());
  assert.match(await before, /^formatName \(Function\)/m);
  assert.deepEqual(order, ["symbols"]);

  writeFileSync(done, "");
  assert.equal(await report, "No errors or warnings");
  assert.match(await renamed, /Applied 6 edit\(s\)/);
  assert.match(await after, /^shout \(Function\)/m);
  assert.deepEqual(order, ["symbols", "diagnostics", "rename", "symbols again"]);
});

test("calls that are cancelled while they wait change no file and start no program", async (t) => {
  const project = copyFixture(t);
  const [main, utils] = [join(project, "src/Main.elm"), join(project, "src/Utils.elm")];
  const bin = tempDir(t);
  const [done, started] = [join(bin, "done"), join(bin, "started")];
  installTool(bin, "elm", `echo "elm make $2" >> '${started}'\n${runsUntil(done)}`);
  installTool(bin, "elm-format", `echo "elm-format $2" >> '${started}'`);
  const client = await connect(t, { cwd: project, env: { PATH: `${bin}:${process.env.PATH}` } });
  const before = sourcesOf(project);
  const symbols = () => callTool(client, "elm_symbols", { file_path: utils });
  const harness = new AbortController();
  const givenUp = { signal: harness.signal };

  const report = callTool(client, "elm_diagnostics", { file_path: main });
  const waiting = [callTool(client, "elm_diagnostics", { file_path: utils }, givenUp)];
  const answered = symbols();
  waiting.push(
    callTool(client, "elm_rename", { file: utils, old_name: "formatName", new_name: "shout" }, givenUp),
    callTool(client, "elm_format", { file_path: utils }, givenUp)
  );
  // By then one of them waits for the compiler of the first call, and two for their turns
  await answered;
  harness.abort();
  await Promise.all(waiting.map((call) => assert.rejects(call, /abort/i)));

  writeFileSync(done, "");
  assert.equal((await report).text, "No errors or warnings");
  // The turn of this call comes after theirs
  assert.match((await symbols()).text, /^formatName \(Function\)/m);
  assert.deepEqual(sourcesOf(project), before);
  assert.equal(readFileSync(started, "utf-8"), `elm make ${main}\n`);
});

test("calls that arrive in one write take their turns in the order they were written", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const rename = { file_path: utils, line: 6, character: 0, old_name: "formatName", newName: "formatTheName" };
  const messages = [
    {
      id: 1,
      method: "initialize",
      params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "pipe", version: "1" } },
    },
    { method: "notifications/initialized" },
    // A refactoring with five arguments, then a call with one. The SDK checks five arguments for longer.
    { id: 2, method: "tools/call", params: { name: "elm", arguments: { action: "rename_function", params: rename } } },
    { id: 3, method: "tools/call", params: { name: "elm", arguments: { action: "symbols", params: { file: utils } } } },
  ];
  const input = messages.map((message) => JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n").join("");
  const { stdout } = await runNode(SERVER, [], { cwd: project, input });

  const answers = stdout.trim().split("\n").map((line) => JSON.parse(line));
  const symbols = answers.find((answer) => answer.id === 3).result.content[0].text;
  assert.match(symbols, /^formatTheName \(Function\)/m);
  assert.doesNotMatch(symbols, /^formatName /m);
});

test("calls that arrive in one HTTP batch take their turns in the order they were listed", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const { port } = await connectOverHttp(t);
  const url = `http://127.0.0.1:${port}/mcp`;
  const headers = { "content-type": "application/json", accept: "application/json, text/event-stream" };
  const post = (body, extra = {}) => fetch(url, { method: "POST", headers: { ...headers, ...extra }, body: JSON.stringify(body) });
  const clientInfo = { name: "batch", version: "1" };
  // A batch is a message of the protocol version before 2025-06-18
  const version = "2025-03-26";
  const opened = await post({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: version, capabilities: {}, clientInfo } });
  await opened.text();
  const session = { "mcp-session-id": opened.headers.get("mcp-session-id"), "mcp-protocol-version": version };
  await (await post({ jsonrpc: "2.0", method: "notifications/initialized" }, session)).text();

  const rename = { file_path: utils, line: 6, character: 0, old_name: "formatName", newName: "formatTheName" };
  const answers = await post(
    [
      { jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "elm", arguments: { action: "rename_function", params: rename } } },
      { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "elm", arguments: { action: "symbols", params: { file: utils } } } },
    ],
    session
  );
  const text = await answers.text();
  assert.match(text, /formatTheName \(Function\)/);
  assert.doesNotMatch(text, /formatName \(Function\)/);
});

test("a project that is reached through a link takes its turn with the same project under its own path", async (t) => {
  const project = copyFixture(t);
  const linked = join(tempDir(t), "linked");
  symlinkSync(project, linked);
  const client = await connect(t, { cwd: project });
  const rename = (root, line, old_name, newName) =>
    callTool(client, "elm_rename_function", { file_path: join(root, "src/Utils.elm"), line, character: 0, old_name, newName });

  // The two spellings have a language server each. What they write is the same files.
  const answers = await Promise.all([rename(project, 6, "formatName", "formatTheName"), rename(linked, 11, "greet", "welcome")]);

  assert.deepEqual(answers.map((answer) => answer.isError), [false, false]);
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import Utils exposing \(formatTheName, welcome\)$/m);
});

test("a file is never renamed or moved onto an existing file", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  const types = join(project, "src/Types.elm");
  const before = { utils: readFileSync(utils, "utf-8"), types: readFileSync(types, "utf-8") };

  const renamed = await callTool(client, "elm_rename_file", { file_path: utils, new_name: "Types.elm" });
  assert.deepEqual(renamed, { text: `Cannot rename file: ${types} already exists`, isError: true });

  const moved = await callTool(client, "elm_move_file", { file_path: utils, target_path: "src/Types.elm" });
  assert.deepEqual(moved, { text: `Cannot move file: ${types} already exists`, isError: true });

  // Neither file was touched, not even by the import edits that precede the move
  assert.deepEqual({ utils: readFileSync(utils, "utf-8"), types: readFileSync(types, "utf-8") }, before);

  // Two links to one file are two files of the project, and neither replaces the other
  const shared = join(project, "shared.elm");
  const [first, second] = ["First.elm", "Second.elm"].map((name) => join(project, "src", name));
  writeFileSync(shared, "module First exposing (one)\n\n\none =\n    1\n");
  for (const link of [first, second]) symlinkSync(shared, link);
  const onto = await callTool(client, "elm_rename_file", { file_path: first, new_name: "Second.elm" });
  assert.deepEqual(onto, { text: `Cannot rename file: ${second} already exists`, isError: true });
  assert.deepEqual([first, second].map((link) => existsSync(link)), [true, true]);

  // Two names of one file are two entries as well. Renaming one to the other would change nothing and report success.
  const [third, fourth] = ["Third.elm", "Fourth.elm"].map((name) => join(project, "src", name));
  const text = "module Third exposing (one)\n\n\none =\n    1\n";
  writeFileSync(third, text);
  linkSync(third, fourth);
  const ontoName = await callTool(client, "elm_rename_file", { file_path: third, new_name: "Fourth.elm" });
  assert.deepEqual(ontoName, { text: `Cannot rename file: ${fourth} already exists`, isError: true });
  assert.deepEqual([third, fourth].map((name) => readFileSync(name, "utf-8")), [text, text]);
});

test("a file is never renamed or moved out of its project", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  const outside = join(dirname(project), "Outside.elm");
  const noDirectory = "New name must be a file name without a directory. elm_move_file moves a file to another directory.";
  const leavesProject = `Path ${outside} is outside workspace ${project}`;
  const rename = (new_name) => callTool(client, "elm_rename_file", { file_path: utils, new_name });
  const move = (target_path) => callTool(client, "elm_move_file", { file_path: utils, target_path });

  assert.deepEqual(await rename("../../Outside.elm"), { text: noDirectory, isError: true });
  assert.deepEqual(await rename("Helpers/Utils.elm"), { text: noDirectory, isError: true });
  assert.deepEqual(await move("../Outside.elm"), { text: leavesProject, isError: true });
  assert.deepEqual(await move("src/../../Outside.elm"), { text: leavesProject, isError: true });
  assert.deepEqual(await move(outside), { text: leavesProject, isError: true });
  assert.equal(existsSync(outside), false);
  assert.ok(existsSync(utils));

  // A roundabout spelling of a place inside the project is taken for the place it names
  const moved = await move("./src/Helpers/../Helpers/Text.elm");
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(join(project, "src/Helpers/Text.elm"), "utf-8"), /^module Helpers\.Text exposing/);
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import Helpers\.Text exposing/m);
});

test("a file is not moved out of its project through a linked directory", async (t) => {
  const project = copyFixture(t);
  const elsewhere = tempDir(t);
  symlinkSync(elsewhere, join(project, "src/External"));
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);

  const moved = await callTool(client, "elm_move_file", { file_path: join(project, "src/Utils.elm"), target_path: "src/External/Utils.elm" });
  assert.deepEqual(moved, {
    text: `Path ${join(project, "src/External/Utils.elm")} leads out of workspace ${project}, through a link to ${join(realpathSync(elsewhere), "Utils.elm")}`,
    isError: true,
  });
  assert.deepEqual(readdirSync(elsewhere), []);
  assert.deepEqual(sourcesOf(project), before);
});

test("a moved module is named by its path below its source directory, or not moved", async (t) => {
  const project = copyFixture(t);
  addSourceDirectory(project, "lib");
  mkdirSync(join(project, "lib"));
  // The server runs somewhere else. A relative target still starts at the project root.
  const client = await connect(t, { cwd: tempDir(t) });
  const utils = join(project, "src/Utils.elm");
  const before = sourcesOf(project);
  const move = (target_path) => callTool(client, "elm_move_file", { file_path: utils, target_path });
  const noName = (part) =>
    `Error: "${part}" cannot be part of a module name. Below the source directory, every directory and the file need a name that starts with an upper-case letter and holds only letters, digits and underscores`;

  assert.deepEqual(await move("tests/Utils.elm"), {
    text: `Error: ${join(project, "tests/Utils.elm")} is in no source directory of elm.json (src, lib)`,
    isError: true,
  });
  assert.deepEqual(await move("src/helpers/Utils.elm"), { text: noName("helpers"), isError: true });
  // A file where a directory would have to be
  assert.deepEqual(await move("src/Main.elm/Sub/Utils.elm"), { text: noName("Main.elm"), isError: true });
  assert.deepEqual(await move("src/Helpers/utils.elm"), { text: noName("utils"), isError: true });
  assert.deepEqual(await callTool(client, "elm_rename_file", { file_path: utils, new_name: "utils.elm" }), {
    text: 'Error: "utils" is no module name. It has to start with an upper-case letter and hold only letters, digits and underscores',
    isError: true,
  });
  // What only looks like a letter is none for the compiler: a mark that joins the letter before it, a letter in a square
  for (const odd of ["A\u0345", "A\u05b0", "\u{1F130}x"]) {
    assert.deepEqual(await callTool(client, "elm_rename_file", { file_path: utils, new_name: `${odd}.elm` }), {
      text: `Error: "${odd}" is no module name. It has to start with an upper-case letter and hold only letters, digits and underscores`,
      isError: true,
    });
  }
  assert.deepEqual(sourcesOf(project), before);

  // Into another source directory, the module keeps the name it had: "lib" is no part of it
  const moved = await move("lib/Utils.elm");
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(join(project, "lib/Utils.elm"), "utf-8"), /^module Utils exposing/);
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import Utils exposing/m);
  assert.equal(existsSync(utils), false);

  // A letter of any script is a letter, as for the compiler, in the name of a file and of a directory
  const accented = await callTool(client, "elm_rename_file", { file_path: join(project, "lib/Utils.elm"), new_name: "Été.elm" });
  assert.equal(accented.isError, false, accented.text);
  assert.match(readFileSync(join(project, "lib/Été.elm"), "utf-8"), /^module Été exposing/);
  const below = await callTool(client, "elm_move_file", { file_path: join(project, "src/Types.elm"), target_path: "src/Modèles/Types.elm" });
  assert.equal(below.isError, false, below.text);
  assert.match(readFileSync(join(project, "src/Modèles/Types.elm"), "utf-8"), /^module Modèles\.Types exposing/);
  const main = join(project, "src/Main.elm");
  assert.match(readFileSync(main, "utf-8"), /^import Modèles\.Types exposing \(User, defaultUser\)\nimport Été exposing \(formatName, greet\)$/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
});

test("a rename that only changes letter case goes through", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });

  // On a file system that ignores case, UTILS.elm already "exists" as Utils.elm
  const renamed = await callTool(client, "elm_rename_file", {
    file_path: join(project, "src/Utils.elm"),
    new_name: "UTILS.elm",
  });
  assert.equal(renamed.isError, false, renamed.text);
  assert.ok(readdirSync(join(project, "src")).includes("UTILS.elm"));
  assert.match(readFileSync(join(project, "src/UTILS.elm"), "utf-8"), /^module UTILS exposing/);
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import UTILS exposing/m);
});

// A compiler stand-in. It rejects every build with one error that carries its
// own name as the title, for the file it was given ($2).
const compilerNamed = (name) => `cat >&2 <<JSON
{"type":"compile-errors","errors":[{"path":"$2","name":"Main","problems":[{"title":"${name}","region":{"start":{"line":3,"column":1},"end":{"line":3,"column":7}},"message":["this compiler ran"]}]}]}
JSON
exit 1`;

// Ask for diagnostics of the project's Main.elm and return the name of the compiler that answered.
// `globalTools` maps tool names to scripts that are installed at the front of the server's PATH.
async function compilerUsed(t, project, globalTools, { restOfPath = process.env.PATH, args = [] } = {}) {
  const globalBin = tempDir(t);
  for (const [name, script] of Object.entries(globalTools)) {
    installTool(globalBin, name, script);
  }
  const client = await connect(t, { args, cwd: tempDir(t), env: { PATH: `${globalBin}:${restOfPath}` } });
  const diagnostics = await callTool(client, "elm_diagnostics", { file_path: join(project, "src/Main.elm") });
  return /^Line 3:1 - (.*)\n\nthis compiler ran$/.exec(diagnostics.text)?.[1] ?? diagnostics.text;
}

const globalCompilers = { elm: compilerNamed("GLOBAL ELM"), lamdera: compilerNamed("GLOBAL LAMDERA") };

test("with --project-tools an Elm project is built with the elm in its node_modules", async (t) => {
  const project = copyFixture(t);
  installLocalTool(project, "elm", compilerNamed("PROJECT ELM"));

  assert.equal(await compilerUsed(t, project, globalCompilers, { args: ["--project-tools"] }), "PROJECT ELM");
});

test("without --project-tools nothing in a project's node_modules is run", async (t) => {
  const project = copyFixture(t);
  const ran = join(project, "project-tool-ran");
  for (const tool of ["elm", "lamdera", "elm-format"]) {
    installLocalTool(project, tool, `echo ${tool} >> "${ran}"`);
  }
  const globalBin = tempDir(t);
  installTool(globalBin, "elm", "exit 0");
  installTool(globalBin, "elm-format", "exit 0");
  const file = join(project, "src/Main.elm");

  // The read-only server is the one a harness may call without asking
  const client = await connect(t, { args: ["--read-only"], cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });

  const writing = await connect(t, { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
  assert.equal((await callTool(writing, "elm_format", { file_path: file })).isError, false);
  assert.equal(existsSync(ran), false, "no program from the project's node_modules ran");
});

test("a Lamdera project is built with lamdera, not with the elm in its node_modules", async (t) => {
  const project = copyFixture(t);
  const elmJson = JSON.parse(readFileSync(join(project, "elm.json"), "utf-8"));
  elmJson.dependencies.direct["lamdera/core"] = "1.0.0";
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));
  installLocalTool(project, "elm", compilerNamed("PROJECT ELM"));

  assert.equal(await compilerUsed(t, project, globalCompilers), "GLOBAL LAMDERA");
});

test("lamdera builds an Elm project on a machine without elm", async (t) => {
  const project = copyFixture(t);

  // A PATH with the system tools and no Elm compiler other than the stand-in
  const used = await compilerUsed(t, project, { lamdera: globalCompilers.lamdera }, { restOfPath: "/usr/bin:/bin" });
  assert.equal(used, "GLOBAL LAMDERA");
});

test("elm_diagnostics fails when it has no verdict from a compiler", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Main.elm");
  const diagnosticsWith = async (globalTools) => {
    const globalBin = tempDir(t);
    for (const [name, script] of Object.entries(globalTools)) {
      installTool(globalBin, name, script);
    }
    const client = await connect(t, { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
    return callTool(client, "elm_diagnostics", { file_path: file });
  };

  // "No errors or warnings" here would send an agent on with a project nobody compiled
  assert.deepEqual(await diagnosticsWith({}), {
    text: "Could not run the Elm compiler: neither elm nor lamdera could be started. Is one of them on PATH?",
    isError: true,
  });
  assert.deepEqual(await diagnosticsWith({ elm: "echo 'elm: Map.!: given key is not an element in the map' >&2\nexit 1" }), {
    text: "The compiler failed, and its report could not be read: elm: Map.!: given key is not an element in the map",
    isError: true,
  });
});

test("a tool that is missing from PATH points at the project's own copy and --project-tools", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Main.elm");
  const bin = join(project, "node_modules", ".bin");
  installLocalTool(project, "elm", "exit 0");
  installLocalTool(project, "elm-format", "exit 0");
  const client = await connect(t, { cwd: project, env: { PATH: "/usr/bin:/bin" } });

  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), {
    text:
      "Could not run the Elm compiler: neither elm nor lamdera could be started. Is one of them on PATH?" +
      ` This project has elm in ${bin}. Pass --project-tools to use it.`,
    isError: true,
  });
  assert.deepEqual(await callTool(client, "elm_format", { file_path: file }), {
    text: `elm-format is not on PATH. This project has elm-format in ${bin}. Pass --project-tools to use it.`,
    isError: true,
  });
});

test("elm_diagnostics knows its file under the path the compiler resolved", async (t) => {
  const project = copyFixture(t);
  const link = join(tempDir(t), "link");
  symlinkSync(project, link);
  const globalBin = tempDir(t);
  // A compiler that names the file by its resolved path, as elm does
  installTool(
    globalBin,
    "elm",
    `resolved="$(cd "$(dirname "$2")" && pwd -P)/$(basename "$2")"
cat >&2 <<JSON
{"type":"compile-errors","errors":[{"path":"$resolved","name":"Main","problems":[{"title":"NAMING ERROR","region":{"start":{"line":3,"column":1},"end":{"line":3,"column":7}},"message":["broken"]}]}]}
JSON
exit 1`
  );
  const client = await connect(t, { cwd: tempDir(t), env: { PATH: `${globalBin}:/usr/bin:/bin` } });

  // Read as another file's error, this would say that Main.elm itself is fine
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: join(link, "src/Main.elm") }), {
    text: "Line 3:1 - NAMING ERROR\n\nbroken",
    isError: false,
  });
});

test("elm_diagnostics says when the errors are in other files", async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  const types = join(project, "src/Types.elm");
  // A compiler that fails with whatever report the test wrote last
  const globalBin = tempDir(t);
  const report = join(globalBin, "report.json");
  installTool(globalBin, "elm", `cat "${report}" >&2\nexit 1`);
  const client = await connect(t, { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
  const problem = (title, line) => ({
    title,
    region: { start: { line, column: 1 }, end: { line, column: 7 } },
    message: ["broken"],
  });
  const diagnosticsOf = (file, problemsByPath) => {
    const errors = Object.entries(problemsByPath).map(([path, problems]) => ({ path, name: "Module", problems }));
    writeFileSync(report, JSON.stringify({ type: "compile-errors", errors }));
    return callTool(client, "elm_diagnostics", { file_path: file });
  };

  const inTypes = { [types]: [problem("NAMING ERROR", 3)] };
  assert.deepEqual(await diagnosticsOf(main, inTypes), {
    text: `No errors in this file, but the project does not compile. Errors in other files:\n  ${types}:3 - NAMING ERROR`,
    isError: false,
  });
  assert.deepEqual(await diagnosticsOf(types, inTypes), { text: "Line 3:1 - NAMING ERROR\n\nbroken", isError: false });
  assert.deepEqual(await diagnosticsOf(main, { ...inTypes, [main]: [problem("TYPE MISMATCH", 9)] }), {
    text: `Line 9:1 - TYPE MISMATCH\n\nbroken\n\nErrors in other files:\n  ${types}:3 - NAMING ERROR`,
    isError: false,
  });

  // A long list is cut after 20 entries
  const many = { [types]: Array.from({ length: 23 }, (_, i) => problem("NAMING ERROR", i + 1)) };
  const lines = (await diagnosticsOf(main, many)).text.split("\n");
  assert.equal(lines.length, 22);
  assert.deepEqual(lines.slice(-2), [`  ${types}:20 - NAMING ERROR`, "  ... and 3 more"]);
});

test("only elm_diagnostics runs the compiler", async (t) => {
  const project = copyFixture(t);
  const runs = join(project, "compiler-runs.log");
  // A compiler that records each build and finds nothing wrong. Asking it for its version is no build.
  const recordingCompiler = `if [ "$1" = make ]; then echo run >> "${runs}"; fi`;
  installLocalTool(project, "lamdera", recordingCompiler);
  installLocalTool(project, "elm", recordingCompiler);
  const client = await connect(t, { args: ["--project-tools"], cwd: project });
  const utils = join(project, "src/Utils.elm");

  // Navigation and a refactoring open and change documents, which used to start a build each time
  await callTool(client, "elm_symbols", { file_path: utils });
  await callTool(client, "elm_references", { file_path: utils, line: 6, character: 0 });
  const rename = await callTool(client, "elm_rename_function", {
    file_path: utils,
    line: 16,
    character: 0,
    old_name: "helper",
    newName: "assist",
  });
  assert.equal(rename.isError, false, rename.text);
  assert.equal(existsSync(runs), false, "no tool has run the compiler yet");

  const diagnostics = await callTool(client, "elm_diagnostics", { file_path: utils });
  assert.deepEqual(diagnostics, { text: "No errors or warnings", isError: false });
  assert.equal(readFileSync(runs, "utf-8"), "run\n");
});

test("elm_diagnostics leaves the project to the compiler, which needs no index of it", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  // No module imports this file, and no index is complete without it
  const stray = join(project, "src/Stray.elm");
  writeFileSync(stray, Buffer.from([0xff]));
  const client = await connect(t, { cwd: tempDir(t) });

  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: utils }), { text: "No errors or warnings", isError: false });
  assert.deepEqual(await callTool(client, "elm_symbols", { file_path: utils }), {
    text: `Cannot read ${stray}: stream did not contain valid UTF-8.`,
    isError: true,
  });
});

test("with --project-tools, tools at the root of a monorepo are found from the Elm project inside it", async (t) => {
  const project = copyFixture(t, "client");
  const monorepo = dirname(project);
  installLocalTool(monorepo, "elm-format", 'echo "$@" > "$(dirname "$0")/elm-format.called"');
  const client = await connect(t, { args: ["--project-tools"], cwd: tempDir(t) });

  const file = join(project, "src/Main.elm");
  const formatted = await callTool(client, "elm_format", { file_path: file });
  assert.deepEqual(formatted, { text: `Successfully formatted ${file}`, isError: false });
  const record = join(monorepo, "node_modules/.bin/elm-format.called");
  assert.ok(existsSync(record), "the monorepo's elm-format ran");
  assert.equal(readFileSync(record, "utf-8"), `--yes ${file}\n`);
});

test("elm_format works in a server whose GHCRTS has options for the compiler", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Laid.elm");
  writeFileSync(file, "module Laid exposing (..)\nx=1\n");
  const client = await connect(t, { cwd: project, env: { ...process.env, GHCRTS: "-A32m" } });
  assert.deepEqual(await callTool(client, "elm_format", { file_path: file }), { text: `Successfully formatted ${file}`, isError: false });
  assert.equal(readFileSync(file, "utf-8"), "module Laid exposing (..)\n\n\nx =\n    1\n");
});

test("elm_format formats an Elm file and nothing else", async (t) => {
  const project = copyFixture(t);
  const src = join(project, "src");
  // Laid out in a way that elm-format changes
  const types = join(src, "Types.elm");
  writeFileSync(types, readFileSync(types, "utf-8").replace("module Types exposing", "module  Types exposing"));
  const notes = join(project, "notes.txt");
  const note = "module  Notes exposing (x)\n\nx = 1\n";
  writeFileSync(notes, note);
  const before = sourcesOf(project);
  const client = await connect(t, { cwd: project });
  const format = (file_path) => callTool(client, "elm_format", { file_path });

  // elm-format formats every .elm file below a directory
  assert.deepEqual(await format(src), { text: `Cannot read ${src}: it is not a file`, isError: true });
  assert.deepEqual(sourcesOf(project), before);
  // A value that begins with a dash is a path, and no option of elm-format
  assert.deepEqual(await format("--help"), { text: `Cannot read ${join(project, "--help")}: it does not exist`, isError: true });
  assert.deepEqual(await format(notes), { text: `Cannot format ${notes}: the name of an Elm file ends in .elm`, isError: true });
  assert.equal(readFileSync(notes, "utf-8"), note);
  // So is the name of a file that begins with one
  const dashed = join(project, "-Dashed.elm");
  writeFileSync(dashed, note.replace("Notes", "Dashed"));
  assert.deepEqual(await format("-Dashed.elm"), { text: `Successfully formatted ${dashed}`, isError: false });
  assert.match(readFileSync(dashed, "utf-8"), /^module Dashed exposing \(x\)\n/);
  // A lone Elm file needs no project around it
  const lone = join(tempDir(t), "Lone.elm");
  writeFileSync(lone, note.replace("Notes", "Lone"));
  assert.deepEqual(await format(lone), { text: `Successfully formatted ${lone}`, isError: false });
  assert.match(readFileSync(lone, "utf-8"), /^module Lone exposing \(x\)\n/);
});

// The language server counts columns in bytes, and a string is indexed in UTF-16 code units
test("a rename lands on its symbol on a line with non-ASCII text before it", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Two bytes for one code unit, and four bytes for two, in front of the name. Together more bytes than the
  // name has letters, so a column taken for a count of characters points past the name.
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace('" - Formatted: "', '"café \u{1F600}\u{1F600}\u{1F600}\u{1F600}: "'));
  // A module whose own name holds such letters has them on its module line and in every import of it
  writeFileSync(
    at("\u00c9t\u00e9.elm"),
    "module \u00c9t\u00e9 exposing (first, greeting, last)\n\n\nfirst =\n    1\n\n\ngreeting =\n    2\n\n\nlast =\n    3\n\n\n\u00e9t\u00e9 =\n    last\n\n\nagain =\n    \u00e9t\u00e9\n"
  );
  writeFileSync(at("Types.elm"), readFileSync(at("Types.elm"), "utf-8").replace("\n\n", "\n\nimport \u00c9t\u00e9 exposing (first, greeting, last)\n"));
  const client = await connect(t, { cwd: project });

  // A column that a result gives is one that a tool takes: the use behind those characters, back to its definition
  const uses = await callTool(client, "elm_references", { file_path: at("Utils.elm"), line: 6, character: 0 });
  const line = readFileSync(at("Main.elm"), "utf-8").split("\n").findIndex((text) => text.includes("café"));
  const [, column] = uses.text.match(new RegExp(`${at("Main.elm")}:${line + 1}:(\\d+)$`, "m")) ?? [];
  assert.ok(column, uses.text);
  const found = await callTool(client, "elm_definition", { file_path: at("Main.elm"), line, character: Number(column) });
  assert.match(found.text, new RegExp(`${at("Utils.elm")}:\\d+:0`));
  // A column inside a letter of two bytes means that letter: the second byte of the last letter of the use of été
  const within = await callTool(client, "elm_definition", { file_path: at("\u00c9t\u00e9.elm"), line: 20, character: 8 });
  assert.match(within.text, new RegExp(`${at("\u00c9t\u00e9.elm")}:16:0`));

  const renamed = await renameFormatName(client, project);
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /"café \u{1F600}{4}: " \+\+ shout model\.user\.name/u);

  const inside = await callTool(client, "elm_rename_function", { file_path: at("\u00c9t\u00e9.elm"), line: 7, character: 0, old_name: "greeting", newName: "welcome" });
  assert.equal(inside.isError, false, inside.text);
  assert.match(readFileSync(at("\u00c9t\u00e9.elm"), "utf-8"), /^module \u00c9t\u00e9 exposing \(first, welcome, last\)$/m);
  assert.match(readFileSync(at("Types.elm"), "utf-8"), /^import \u00c9t\u00e9 exposing \(first, welcome, last\)$/m);
});

test("a moved function takes along the imports it needs", async (t) => {
  const project = copyFixture(t);
  const target = join(project, "src/Target.elm");
  writeFileSync(target, "module Target exposing (..)\n");
  const main = join(project, "src/Main.elm");
  writeFileSync(main, readFileSync(main, "utf-8").replace("import Browser\n", "import Browser\nimport Target\n"));
  const client = await connect(t, { cwd: project });

  // greet : User -> String. User comes from an import of Utils, and helper is a function of Utils. Both get the
  // whole name of their module, which the target imports.
  const moved = await callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 11,
    character: 0,
    function_name: "greet",
    target_module: target,
  });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /^- Imported Types, Utils in target module$/m);
  assert.equal(
    readFileSync(target, "utf-8"),
    ["module Target exposing (..)", "", "import Types", "import Utils", "", "", "greet : Types.User -> String", "greet user =", '    "Hello, " ++ Utils.helper user.name ++ "!"', ""].join("\n")
  );
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
});

// A project of the fixture's packages with these modules besides, which Main.elm imports so that a build compiles them
function moveProject(t, modules) {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  for (const [name, lines] of Object.entries(modules)) writeFileSync(at(name), lines.join("\n") + "\n");
  const imports = Object.keys(modules).map((name) => `import ${name.replace(/\.elm$/, "").replaceAll("/", ".")}\n`);
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", `import Browser\n${imports.join("")}`));
  return { project, at, text: (name) => readFileSync(at(name), "utf-8") };
}

const STATUS = ["module Session exposing (Status(..), yesNo)", "", "", "type Status", "    = Active", "    | Gone"];
const YES_NO = ["", "", "yesNo : Bool -> String", "yesNo answer =", "    if answer then", '        "yes"', "", "    else", '        "no"'];
const MODEL = ["module Model exposing (Model)", "", "import Session", "", "", "type alias Model =", "    { status : Session.Status", "    }"];

test("a move that would close an import cycle is refused, and changes no file", async (t) => {
  // Session calls yesNo, so it would import it from Model, which imports Session
  const shown = ["", "", "shown : Status -> String", "shown status =", "    yesNo (status == Active)"];
  const { project, at } = moveProject(t, { "Session.elm": [...STATUS, ...shown, ...YES_NO], "Model.elm": MODEL });
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);
  const line = readFileSync(at("Session.elm"), "utf-8").split("\n").indexOf("yesNo answer =");
  assert.deepEqual(await callTool(client, "elm_move_function", { file_path: at("Session.elm"), line, function_name: "yesNo", target_module: at("Model.elm") }), {
    text: 'Cannot move function: moving "yesNo" is not possible: it would close an import cycle: Session would import Model, which imports Session. No file was changed',
    isError: true,
  });
  assert.deepEqual(sourcesOf(project), before);
});

test("a function is not moved to a module that has its name already, nor to a copy of another module", async (t) => {
  const named = ["module Named exposing (..)", "", "", "formatName =", "    1"];
  const local = ["module Local exposing (..)", "", "", "one =", "    let", "        formatName =", "            1", "    in", "    formatName"];
  const { project, at } = moveProject(t, { "Named.elm": named, "Local.elm": local });
  writeFileSync(at("Copy.elm"), local.join("\n"));
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);
  const refused = (reason) => ({ text: `Cannot move function: moving "formatName" is not possible: ${reason}. No file was changed`, isError: true });
  assert.deepEqual(await moveFormatName(client, project, "Named.elm"), refused("Named already declares a formatName"));
  assert.deepEqual(await moveFormatName(client, project, "Local.elm"), refused("at src/Local.elm:6 Local binds a local formatName, which the moved function would be hidden by"));
  assert.match((await moveFormatName(client, project, "Copy.elm")).text, /Copy\.elm declares module Local, .* Give it a name of its own with elm_rename_file/);
  assert.deepEqual(sourcesOf(project), before);
});

test("every call of a moved function names its new module", async (t) => {
  const price = ["module Price exposing (Price, format)", "", "", "type alias Price =", "    Int", "", "", "format : Int -> String", "format cents =", '    String.fromInt cents ++ " cents"'];
  const shout = ["", "", "shout : String -> String", "shout words =", "    String.toUpper words"];
  const use = (body) => ["", "", "use : String", "use =", `    ${body}`];
  const { project, at, text } = moveProject(t, {
    "Price.elm": price,
    "Text.elm": ["module Text exposing (shout)", ...shout],
    // A qualified call in a module that imports Text and one that does not, one through an alias of Price and of
    // Text, and a call without a qualifier in a module that imports Text without an exposing list
    "Shop.elm": ["module Shop exposing (use)", "", "import Price", "import Text", ...use("Text.shout (Price.format 250)")],
    "Till.elm": ["module Till exposing (use)", "", "import Price", ...use("Price.format 250")],
    "Desk.elm": ["module Desk exposing (use)", "", "import Price as P", "import Text as T", ...use("T.shout (P.format 250)")],
    "Stand.elm": ["module Stand exposing (use)", "", "import Price exposing (format)", "import Text", ...use("Text.shout (format 250)")],
  });
  const client = await connect(t, { cwd: project });
  const moved = await callTool(client, "elm_move_function", { file_path: at("Price.elm"), line: 8, function_name: "format", target_module: at("Text.elm") });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /- Updated imports in 4 other file\(s\)\.$/m);
  assert.equal(text("Price.elm"), ["module Price exposing (Price)", "", "", "type alias Price =", "    Int", ""].join("\n"));
  assert.equal(text("Shop.elm"), ["module Shop exposing (use)", "", "import Price", "import Text", ...use("Text.shout (Text.format 250)"), ""].join("\n"));
  assert.equal(text("Till.elm"), ["module Till exposing (use)", "", "import Text", "import Price", ...use("Text.format 250"), ""].join("\n"));
  assert.equal(text("Desk.elm"), ["module Desk exposing (use)", "", "import Price as P", "import Text as T", ...use("T.shout (T.format 250)"), ""].join("\n"));
  assert.equal(text("Stand.elm"), ["module Stand exposing (use)", "", "import Price", "import Text exposing (format)", ...use("Text.shout (format 250)"), ""].join("\n"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("the new module of a moved function calls it bare, and no longer imports it from the old one", async (t) => {
  const price = ["module Price exposing (Price, format)", "", "", "type alias Price =", "    Int", "", "", "format : Int -> String", "format cents =", '    String.fromInt cents ++ " cents"'];
  const shout = (body) => ["", "", "shout : String -> String", "shout words =", `    ${body}`];
  const { project, at, text } = moveProject(t, {
    "Price.elm": price,
    "Text.elm": ["module Text exposing (shout)", "", "import Price exposing (format)", ...shout("String.toUpper (words ++ format 1 ++ Price.format 2)")],
  });
  const client = await connect(t, { cwd: project });
  const moved = await callTool(client, "elm_move_function", { file_path: at("Price.elm"), line: 8, function_name: "format", target_module: at("Text.elm") });
  assert.equal(moved.isError, false, moved.text);
  // The import of Price stays, as every other import does, also one that the move leaves unused
  assert.equal(
    text("Text.elm"),
    ["module Text exposing (shout, format)", "", "import Price", ...shout("String.toUpper (words ++ format 1 ++ format 2)"), "", "", ...price.slice(-3), ""].join("\n")
  );
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("the uses of a variant that starts with a letter outside ASCII are found", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Saison.elm");
  // ÀÉté holds the variant's name behind a letter of two bytes, and is another variant
  const lines = [
    "module Saison exposing (Saison(..), nom)",
    "",
    "",
    "type Saison",
    "    = Été",
    "    | Hiver",
    "    | Automne",
    "",
    "",
    "nom : Saison -> String",
    "nom saison =",
    "    case saison of",
    "        Été ->",
    '            "été"',
    "",
    "        Hiver ->",
    '            "hiver"',
    "",
    "        Automne ->",
    '            "automne"',
    "",
    "",
    "type Durée",
    "    = ÀÉté",
    "",
    "",
    "durée : Durée",
    "durée =",
    "    ÀÉté",
    "",
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const preview = await callTool(client, "elm_prepare_remove_variant", { file_path: file, line: 4, character: 6, variant_name: "Été" });
  assert.equal(preview.isError, false, preview.text);
  assert.match(preview.text, /^Variant: Été \(1\/3 in type Saison\)/);
  assert.match(preview.text, /^Pattern usages \(auto-removable\): 1\nCan remove: Yes$/m);
  const removed = await callTool(client, "elm_remove_variant", { file_path: file, line: 4, character: 6, variant_name: "Été" });
  assert.equal(removed.isError, false, removed.text);
  assert.equal(readFileSync(file, "utf-8"), [...lines.slice(0, 4), "    = Hiver", ...lines.slice(6, 12), ...lines.slice(15)].join("\n"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a function and a variant take a name that starts with a letter outside ASCII", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Saison.elm");
  // étés holds the name été, and is another function
  const lines = [
    ...["module Saison exposing (Saison(..), saison, étés)", "", "", "type Saison", "    = Hiver", "    | Automne", "", ""],
    ...["saison : Saison", "saison =", "    Hiver", "", "", "étés : Int", "étés =", "    2", "", ""],
    ...["type alias Jour =", "    { nom : String }", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });
  const rename = (kind, line, character, from, to) => callTool(client, `elm_rename_${kind}`, { file_path: file, line, character, old_name: from, newName: to });

  // What is no name does not reach the language server: nothing, two words, a letter of the wrong case
  for (const [kind, line, character, from, to] of [
    ["function", 9, 0, "saison", ""],
    ["function", 9, 0, "saison", "Format Name"],
    ["function", 9, 0, "saison", "Été"],
    ["variant", 4, 6, "Hiver", "été"],
    ["type", 3, 5, "Saison", "saison"],
    ["field", 19, 6, "nom", "Nom"],
  ]) {
    assert.deepEqual(await rename(kind, line, character, from, to), {
      text: `"${to}" is no name for a ${kind}. It has to start with ${["function", "field"].includes(kind) ? "a lower-case" : "an upper-case"} letter and hold only letters, digits and underscores`,
      isError: true,
    });
  }
  // Nor does a word that the compiler keeps for itself
  for (const [kind, line, character, from, to] of [
    ["function", 9, 0, "saison", "type"],
    ["field", 19, 6, "nom", "of"],
  ]) {
    assert.deepEqual(await rename(kind, line, character, from, to), { text: `"${to}" is no name for a ${kind}. It is one of Elm's reserved words`, isError: true });
  }
  // A new variant is named the same way. What it holds is another argument, and no part of its name.
  for (const tool of ["elm_prepare_add_variant", "elm_add_variant"]) {
    assert.deepEqual(await callTool(client, tool, { file_path: file, type_name: "Saison", new_variant_name: "Été Int" }), {
      text: '"Été Int" is no name for a variant. It has to start with an upper-case letter and hold only letters, digits and underscores',
      isError: true,
    });
  }
  assert.equal(readFileSync(file, "utf-8"), lines.join("\n"));

  // The name of another function in the file is taken, and a name that only begins like it is free
  assert.deepEqual(await rename("function", 9, 0, "saison", "étés"), { text: "Error: Cannot rename saison to étés: Saison already declares a function étés. No file was changed", isError: true });
  assert.equal((await rename("function", 9, 0, "saison", "été")).isError, false);
  assert.equal((await rename("variant", 4, 6, "Hiver", "Été")).isError, false);
  assert.equal(readFileSync(file, "utf-8"), lines.join("\n").replaceAll("saison", "été").replaceAll("Hiver", "Été"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("an answer that quotes non-ASCII source text arrives", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Drinks.elm");
  writeFileSync(
    file,
    [
      "module Drinks exposing (Drink(..), favourite)",
      "",
      "",
      "type Drink",
      "    = Coffee",
      "    | Tea",
      "",
      "",
      "favourite : ( Drink, String )",
      "favourite =",
      '    ( Coffee, "café crème ☕" )',
      "",
    ].join("\n")
  );
  const client = await connect(t, { cwd: project });

  // The preview quotes the line that constructs Coffee
  const preview = await callTool(client, "elm_prepare_remove_variant", { file_path: file, line: 4, character: 6 });
  assert.equal(preview.isError, false, preview.text);
  assert.match(preview.text, /Variant: Coffee/);
  assert.match(preview.text, /café crème ☕/);
});

test("a position past the end of a line with non-ASCII text gets an answer", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Accents.elm");
  writeFileSync(
    file,
    ["module Accents exposing (label)", "", "", "label : String", "label =", '    "ééééééééé" ++ "x"', ""].join("\n")
  );
  const client = await connect(t, { cwd: project });

  // Line 5 has 22 characters and 31 bytes. Character 25 is past its end but within its byte length.
  const pastTheEnd = await callTool(client, "elm_definition", { file_path: file, line: 5, character: 25 });
  assert.deepEqual(pastTheEnd, { text: "No definition found", isError: false });
});

test("the server sends compact startup instructions documenting addressing and tool usage", async (t) => {
  const client = await connect(t, { cwd: tempDir(t) });
  const instructions = client.getInstructions();
  assert.ok(instructions);
  assert.match(instructions, /elm_rename/);
  const { tools } = await client.listTools();
  const query = tools.find((tool) => tool.name === "elm_query");
  assert.match(query.description, /0-indexed/);
  assert.match(query.description, /UTF-8/);
  const help = await callTool(client, "elm_query", { action: "help" });
  assert.equal(help.isError, false);
  assert.match(help.text, /0-indexed/);
});

test("an option the server does not know stops it with the usage text", async () => {
  const cases = [
    // A typo of --read-only must not start a server that offers every tool
    [["--readonly"], /^Unknown option "--readonly"\n\nUsage: node index\.mjs \[options\]/],
    [["--http", "--stdio"], /^Choose either --http or --stdio/],
    [["--http", "--port"], /^--port needs a value/],
    [["--http", "--port", "seventy"], /^Invalid port: seventy/],
    [["--http", "--port", "3333abc"], /^Invalid port: 3333abc/],
    [["--build-memory", "much"], /^Invalid number of gigabytes: much/],
    // An option in a value's place must not be swallowed as the value, least of all --read-only
    [["--host", "--read-only"], /^--host needs a value/],
    [["--http", "--port", "--read-only"], /^--port needs a value/],
    // Over stdio these two would be ignored without a word
    [["--port", "4000"], /^--port can only be used with --http/],
    [["--stdio", "--host", "0.0.0.0", "--port", "4000"], /^--host and --port can only be used with --http/],
  ];
  for (const [args, message] of cases) {
    const result = await runNode(SERVER, args);
    assert.equal(result.code, 2, args.join(" "));
    assert.equal(result.stdout, "");
    assert.match(result.stderr, message);
  }

  const help = await runNode(SERVER, ["--help"]);
  assert.equal(help.code, 0);
  assert.match(help.stdout, /^Usage: node index\.mjs \[options\]/);
});

test("requests that arrived before the input closed are answered", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const rename = { file_path: utils, line: 6, character: 0, old_name: "formatName", newName: "shout" };
  const messages = [
    {
      id: 1,
      method: "initialize",
      params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "pipe", version: "1" } },
    },
    { method: "notifications/initialized" },
    { id: 2, method: "tools/call", params: { name: "elm", arguments: { action: "rename_function", params: rename } } },
  ];

  // As from "cat requests | node index.mjs": all three are in the pipe, and it is closed behind them
  const input = messages.map((message) => JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n").join("");
  const { code, stdout } = await runNode(SERVER, [], { cwd: project, input });

  assert.equal(code, 0);
  const answers = stdout.trim().split("\n").map((line) => JSON.parse(line));
  assert.match(answers.find((answer) => answer.id === 2).result.content[0].text, /Applied 6 edit\(s\) in 2 file\(s\)/);
  // The refactoring wrote every file before the server left
  assert.match(readFileSync(utils, "utf-8"), /^shout name =$/m);
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /shout model\.user\.name/);
});

test("no refactoring writes in the Evergreen snapshots of a Lamdera project", async (t) => {
  const project = copyFixture(t);
  const snapshots = join(project, "src/Evergreen/V1");
  mkdirSync(snapshots, { recursive: true });
  const file = join(snapshots, "Types.elm");
  const text = "module Evergreen.V1.Types exposing (..)\n\n\ntype ToBackend\n    = Draw\n    | Erase\n\n\ntype alias Pen =\n    { width : Int, colour : Int }\n\n\nthick : Int\nthick =\n    3\n";
  writeFileSync(file, text);
  const client = await connect(t, { cwd: project });

  for (const [name, args] of [
    ["elm_add_variant", { file, type: "ToBackend", variant: "Fill" }],
    ["elm_remove_variant", { file, type: "ToBackend", name: "Erase" }],
    ["elm_remove_field", { file, type: "Pen", name: "colour" }],
    ["elm_rename", { file, type: "ToBackend", name: "Draw", new_name: "Paint" }],
    ["elm_rename", { file, name: "thick", new_name: "bold" }],
    ["elm_move_function", { file, name: "thick", target: join(project, "src/Utils.elm") }],
    ["elm_edit", { action: "rename_file", params: { file, target: "Kinds.elm" } }],
  ]) {
    const answer = await client.callTool({ name, arguments: args });
    assert.equal(answer.isError, true, `${name}: ${answer.content[0].text}`);
    assert.equal(readFileSync(file, "utf-8"), text, name);
  }
});

const BACKEND_WITH_SHAPES = "module Types exposing (..)\n\nimport Shape\n\n\ntype alias BackendModel =\n    { shapes : List Shape.Shape }\n";
const SHAPES = "module Shape exposing (..)\n\n\ntype Shape\n    = Circle\n    | Square\n\n\ntype Tool\n    = Pen\n    | Brush\n";

// A Lamdera project whose BackendModel holds the shapes of SHAPES, and the path of these
function lamderaProject(t) {
  const project = tempDir(t);
  const elmJson = JSON.parse(readFileSync(join(REPO, "tests/fixture/elm.json"), "utf-8"));
  elmJson.dependencies.direct["lamdera/core"] = "1.0.0";
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));
  mkdirSync(join(project, "src"));
  writeFileSync(join(project, "src/Types.elm"), BACKEND_WITH_SHAPES);
  const shapes = join(project, "src/Shape.elm");
  writeFileSync(shapes, SHAPES);
  return { project, shapes };
}

test("a rename that gives a stored variant another place in the order of the names comes with a warning", async (t) => {
  const { project, shapes } = lamderaProject(t);
  const client = await connect(t, { cwd: project });
  const rename = async (type, name, new_name) => {
    const answer = await client.callTool({ name: "elm_rename", arguments: { file: shapes, type, name, new_name } });
    assert.equal(answer.isError ?? false, false, answer.content[0].text);
    return answer.content[0].text;
  };

  assert.match(
    await rename("Shape", "Circle", "Triangle"),
    /WARNING, stored data: in Shape\.Shape \(from BackendModel\), Circle was number 1 in the order of the names and Triangle is number 2\. .*lamdera check can miss/
  );
  // One that keeps its place, and a type that Lamdera does not keep
  assert.doesNotMatch(await rename("Shape", "Triangle", "Tile"), /WARNING/);
  assert.doesNotMatch(await rename("Tool", "Pen", "Airbrush"), /WARNING/);
  assert.equal(readFileSync(shapes, "utf-8"), SHAPES.replace("Circle", "Tile").replace("Pen", "Airbrush"));
});

test("with --no-migrations a change that affects stored values is refused, and any other is made", async (t) => {
  const { project, shapes } = lamderaProject(t);
  const careful = await connect(t, { cwd: project, args: ["--no-migrations", `/nowhere${delimiter}${project}`] });
  const call = async (name, args) => {
    const { isError = false, content } = await careful.callTool({ name, arguments: { file: shapes, ...args } });
    return { isError, text: content[0].text };
  };

  for (const [name, args, reason] of [
    ["elm_rename", { type: "Shape", name: "Circle", new_name: "Triangle" }, /Circle was number 1 .* A name that keeps the place is safe\. Once this is decided, make the change with node .*cli\.mjs$/],
    ["elm_add_variant", { type: "Shape", variant: "Line" }, /: Shape\.Shape \(from BackendModel\) needs a migration\. Once this is decided/],
    ["elm_remove_variant", { type: "Shape", name: "Square" }, /: Shape\.Shape \(from BackendModel\) needs a migration\. Once this is decided/],
  ]) {
    const refused = await call(name, args);
    assert.equal(refused.isError, true, name);
    assert.match(refused.text, /^No file was changed\. Lamdera keeps or sends the values of what this changes/);
    assert.match(refused.text, reason);
  }
  assert.equal(readFileSync(shapes, "utf-8"), SHAPES);

  for (const args of [
    { type: "Shape", name: "Circle", new_name: "Disc" },
    { type: "Tool", name: "Pen", new_name: "Airbrush" },
  ]) {
    const made = await call("elm_rename", args);
    assert.equal(made.isError, false, made.text);
  }
  assert.equal(readFileSync(shapes, "utf-8"), SHAPES.replace("Circle", "Disc").replace("Pen", "Airbrush"));

  // In any other project the server makes such a change
  const client = await connect(t, { cwd: project, args: ["--no-migrations", "/nowhere"] });
  const added = await client.callTool({ name: "elm_add_variant", arguments: { file: shapes, type: "Shape", variant: "Line" } });
  assert.equal(added.isError ?? false, false, added.content[0].text);
});

test("with --build-memory the compiler starts only while that much memory is available", async (t) => {
  const project = copyFixture(t);
  const file_path = join(project, "src/Main.elm");

  const short = await connect(t, { cwd: project, args: ["--build-memory", "1000000"] });
  const refused = await callTool(short, "elm_diagnostics", { file_path });
  assert.equal(refused.isError, true);
  assert.match(
    refused.text,
    /^Not compiled: this machine has [\d.]+ GB of memory available, and the server starts the compiler from 1000000 GB on\. This says nothing about the code\./
  );
  // What needs no compiler works as before
  assert.equal((await callTool(short, "elm_symbols", { file_path })).isError, false);

  const enough = await connect(t, { cwd: project, args: ["--build-memory", "0.001"] });
  assert.equal((await callTool(enough, "elm_diagnostics", { file_path })).isError, false);
});

// What elm prints about a file of its cache that it cannot read, before the report of the build
const corrupt = (file) =>
  ["+----------", `|  Corrupt File: ${file}`, "+----------", "", '{"type":"error","path":null,"title":"CORRUPT CACHE","message":["Try deleting elm-stuff/"]}'].join("\n");

test("a build whose compiler finds its own cache locked is run again, three times at most", async (t) => {
  const project = copyFixture(t);
  const file_path = join(project, "src/Main.elm");
  // The compiler leaves half of its cache behind, and every later one stumbles over that
  const cache = join(project, "elm-stuff/0.19.1");
  const locked = "elm: elm-stuff/0.19.1/d.dat: openBinaryFile: resource busy (file is locked)";
  const diagnosticsAfter = async (failures) => {
    const globalBin = tempDir(t);
    const runs = join(globalBin, "runs");
    installTool(
      globalBin,
      "elm",
      `echo run >> '${runs}'
[ ! -e '${cache}/d.dat' ] || { echo '${corrupt(join(cache, "i.dat"))}' >&2; exit 1; }
[ $(wc -l < '${runs}') -gt ${failures} ] || { mkdir -p '${cache}'; echo > '${cache}/d.dat'; echo '${locked}' >&2; exit 1; }`
    );
    const client = await connect(t, { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
    const answer = await callTool(client, "elm_diagnostics", { file_path });
    return { ...answer, runs: readFileSync(runs, "utf-8").trim().split("\n").length };
  };

  assert.deepEqual(await diagnosticsAfter(2), { text: "No errors or warnings", isError: false, runs: 3 });
  const { text, isError, runs } = await diagnosticsAfter(3);
  assert.equal(isError, true);
  assert.ok(text.includes(locked), text);
  assert.equal(runs, 3);
});

test("a build starts over where a compiler that was stopped left half of its cache", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const diagnostics = () => callTool(client, "elm_diagnostics", { file_path: join(project, "src/Main.elm") });
  const clean = { text: "No errors or warnings", isError: false };
  assert.deepEqual(await diagnostics(), clean);
  // What another compiler keeps next to it is none of this one's
  const lamdera = join(project, "elm-stuff/lamdera-1.5.1-0.19.3/d.dat");
  mkdirSync(dirname(lamdera));
  writeFileSync(lamdera, "");

  const interfaces = join(project, "elm-stuff/0.19.1/i.dat");
  truncateSync(interfaces, Math.floor(statSync(interfaces).size / 2));
  assert.deepEqual(await diagnostics(), clean);
  assert.ok(existsSync(lamdera));
});

test("a cache that stays corrupt is told in the words of the compiler", async (t) => {
  const project = copyFixture(t);
  const globalBin = tempDir(t);
  installTool(globalBin, "elm", `echo '${corrupt("i.dat")}' >&2; exit 1`);
  const client = await connect(t, { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` } });
  const { text } = await callTool(client, "elm_diagnostics", { file_path: join(project, "src/Main.elm") });
  assert.match(text, /CORRUPT CACHE: Try deleting elm-stuff\//);
});

test("a call the client cancelled does not keep the server once its input has closed", async (t) => {
  const project = copyFixture(t);
  const globalBin = tempDir(t);
  // A compiler that takes a second, so the call is still running when it is cancelled
  installTool(globalBin, "elm", "sleep 1");
  const messages = [
    {
      id: 1,
      method: "initialize",
      params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "pipe", version: "1" } },
    },
    { method: "notifications/initialized" },
    { id: 2, method: "tools/call", params: { name: "elm", arguments: { action: "diagnostics", params: { file: join(project, "src/Main.elm") } } } },
    { method: "notifications/cancelled", params: { requestId: 2, reason: "the user pressed escape" } },
  ];
  const input = messages.map((message) => JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n").join("");

  const started = Date.now();
  const { code } = await runNode(SERVER, [], { cwd: project, env: { PATH: `${globalBin}:/usr/bin:/bin` }, input });
  assert.equal(code, 0);
  // It gets no answer, so waiting for one would last the full minute of grace
  assert.ok(Date.now() - started < 20000, `the server stayed for ${Date.now() - started} ms`);
});

const isRunning = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};

// A harness that is gone without a word: its end of the output is closed, and a request is still on its way
function stopReading(server) {
  server.stdout.destroy();
  server.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 99, method: "tools/list" }) + "\n");
}

for (const [how, end] of [
  ["closes its input", (server) => server.stdin.end()],
  ["sends SIGTERM", (server) => server.kill("SIGTERM")],
  ["stops reading the answers", stopReading],
]) {
  test(`a language server is stopped when the harness ${how}, even one that would stay`, async (t) => {
    // A stand-in that stays alive after its input has closed, which the real one does not
    const { server, binary } = wrapperCopy(t);
    installLanguageServerStandIn(binary);
    const project = copyFixture(t);
    const client = await connect(t, { server, cwd: project });
    await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") });
    const languageServer = Number(readFileSync(`${binary}.pid`, "utf-8"));
    t.after(() => isRunning(languageServer) && process.kill(languageServer, "SIGKILL"));
    assert.ok(isRunning(languageServer));

    const wrapper = client.transport._process;
    const closed = once(wrapper, "close");
    end(wrapper);
    const [code, signal] = await closed;
    assert.deepEqual({ code, signal }, { code: 0, signal: null });

    // The signal is on its way when the wrapper exits. Give it a moment to land.
    for (let waited = 0; isRunning(languageServer) && waited < 2000; waited += 20) {
      await sleep(20);
    }
    assert.equal(isRunning(languageServer), false, "the language server outlived the wrapper");
  });
}

test("the HTTP server offers the same tools and honours --read-only", async (t) => {
  const project = copyFixture(t);
  const { client, server } = await connectOverHttp(t, { args: ["--read-only"] });

  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name), ["elm_query"]);
  assert.doesNotMatch(tools[0].description, /\bformat\b|\brename\b/);
  const symbols = await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") });
  assert.match(symbols.text, /Found 4 symbols/);
  assert.equal((await callTool(client, "elm_format", { file_path: join(project, "src/Types.elm") })).isError, true);

  // SIGTERM ends it although a language server is running
  const closed = once(server, "close");
  server.kill("SIGTERM");
  assert.deepEqual(await closed, [0, null]);
});

test("the HTTP server needs no crypto in the global scope, where Node.js 18 has none", async (t) => {
  const nodeArgs = ["--import", "data:text/javascript,delete globalThis.crypto"];
  const { client } = await connectOverHttp(t, { nodeArgs });
  assert.ok((await client.listTools()).tools.length > 1);
});

// The second is the same address in a spelling of its own
for (const host of ["127.0.0.1", "127.1"]) {
  test(`the HTTP server at ${host} answers only requests addressed to this machine`, async (t) => {
    const { port } = await connectOverHttp(t, { args: ["--host", host] });
    const body = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "page", version: "1" } },
    });
    // The status of an initialize request sent with the given headers on top of the usual ones
    const statusWith = (headers) =>
      new Promise((resolve, reject) => {
        const usual = { "Content-Type": "application/json", Accept: "application/json, text/event-stream" };
        const sent = request({ port, path: "/mcp", method: "POST", headers: { ...usual, ...headers } }, (response) => {
          response.resume();
          resolve(response.statusCode);
        });
        sent.on("error", reject);
        sent.end(body);
      });

    assert.equal(await statusWith({}), 200);
    // A page that pointed its own domain at 127.0.0.1 sends that domain as the host
    assert.equal(await statusWith({ Host: `evil.example:${port}` }), 403);
    assert.equal(await statusWith({ Origin: "http://evil.example" }), 403);
  });
}

// The arguments that have Node.js run a timer of `ms` milliseconds after a moment
function hurried(timer, ms) {
  const hurry = `const start = globalThis.${timer};
    globalThis.${timer} = (run, ms, ...rest) => start(run, ms === ${ms} ? 100 : ms, ...rest);`;
  return ["--import", `data:text/javascript,${encodeURIComponent(hurry)}`];
}

test("the HTTP server forgets the session of a client that is gone, and keeps that of one that listens", async (t) => {
  const { client, port } = await connectOverHttp(t, { nodeArgs: hurried("setTimeout", SESSION_IDLE_MS) });
  const post = (message, headers = {}) =>
    fetch(`http://127.0.0.1:${port}/mcp`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Accept: "application/json, text/event-stream", ...headers },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, ...message }),
    });
  const list = async (headers) => {
    const response = await post({ method: "tools/list" }, headers);
    await response.text();
    return response.status;
  };

  const opened = await post({
    method: "initialize",
    params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "gone", version: "1" } },
  });
  await opened.text();
  const session = { "Mcp-Session-Id": opened.headers.get("mcp-session-id") };
  assert.equal(await list(session), 200);
  await sleep(1000);
  // The status that tells a client to start a new session
  assert.equal(await list(session), 404);
  assert.equal(await list({}), 400);

  // The client that connected first has been listening all along
  assert.equal((await client.listTools()).tools.length, 7);
});

// Without them the test would wait for good
test("a stream of the HTTP server that has nothing to say gives signs of life", { timeout: 30_000 }, async (t) => {
  const project = copyFixture(t);
  const bin = tempDir(t);
  const done = join(bin, "done");
  installTool(bin, "elm", runsUntil(done));
  const env = { ...process.env, PATH: `${bin}:${process.env.PATH}` };
  const { port } = await connectOverHttp(t, { nodeArgs: hurried("setInterval", KEEP_ALIVE_MS), env });
  const send = async (method, headers, message) => {
    const response = await fetch(`http://127.0.0.1:${port}/mcp`, {
      method,
      headers: { "Content-Type": "application/json", Accept: "application/json, text/event-stream", ...headers },
      body: message && JSON.stringify({ jsonrpc: "2.0", ...message }),
    });
    assert.equal(response.status, 200);
    return response;
  };
  const opened = await send("POST", {}, {
    id: 1,
    method: "initialize",
    params: { protocolVersion: LATEST_PROTOCOL_VERSION, capabilities: {}, clientInfo: { name: "listener", version: "1" } },
  });
  await opened.text();
  const session = { "Mcp-Session-Id": opened.headers.get("mcp-session-id") };
  const nextOf = async (reader) => Buffer.from((await reader.read()).value ?? "").toString();

  // The stream on which a client listens for messages, and the one that answers a long call
  const listening = (await send("GET", session)).body.getReader();
  const params = { name: "elm_query", arguments: { action: "diagnostics", params: { file: join(project, "src/Main.elm") } } };
  const answering = (await send("POST", session, { id: 2, method: "tools/call", params })).body.getReader();
  for (const reader of [listening, answering, listening]) {
    assert.equal(await nextOf(reader), ": keep-alive\n\n");
  }

  writeFileSync(done, "");
  let rest = "";
  for (let part = await nextOf(answering); part; part = await nextOf(answering)) rest += part;
  assert.match(rest.replaceAll(": keep-alive\n\n", ""), /^event: message\ndata: .*No errors or warnings.*\n\n$/);
});

test("the HTTP server leaves it to a client to close a connection", async (t) => {
  const { port } = await connectOverHttp(t);
  const response = await fetch(`http://127.0.0.1:${port}/mcp`);
  await response.text();
  assert.equal(response.headers.get("keep-alive"), `timeout=${SESSION_IDLE_MS / 1000}`);
});

test("a port that is taken is reported in one line", async (t) => {
  const { port } = await connectOverHttp(t);
  assert.deepEqual(await runNode(SERVER, ["--http", "--port", String(port)]), {
    code: 1,
    stdout: "",
    stderr: `Cannot listen on 127.0.0.1:${port}: listen EADDRINUSE: address already in use 127.0.0.1:${port}\n`,
  });
});

// A package's elm.json lists no source directories. Its modules are in src.
const PACKAGE_ELM_JSON = {
  type: "package",
  name: "author/fixture",
  summary: "The fixture as a package",
  license: "BSD-3-Clause",
  version: "1.0.0",
  "exposed-modules": ["Utils"],
  "elm-version": "0.19.0 <= v < 0.20.0",
  dependencies: { "elm/browser": "1.0.0 <= v < 2.0.0", "elm/core": "1.0.0 <= v < 2.0.0", "elm/html": "1.0.0 <= v < 2.0.0" },
  "test-dependencies": {},
};

for (const kind of ["an application", "a package"]) {
  test(`in ${kind}, files the agent changed with its own tools are seen by the next call`, async (t) => {
    const project = copyFixture(t);
    if (kind === "a package") {
      writeFileSync(join(project, "elm.json"), JSON.stringify(PACKAGE_ELM_JSON));
    }
    const client = await connect(t, { cwd: project });
    const main = join(project, "src/Main.elm");
    const utils = join(project, "src/Utils.elm");
    // The first call starts the language server, which reads every file once
    await callTool(client, "elm_symbols", { file_path: utils });

    // Between calls: two lines added to one file, one file created, one deleted
    const shifted = readFileSync(main, "utf-8").replace("import Browser\n", "import Browser\n-- added\n-- by hand\n");
    writeFileSync(main, shifted);
    writeFileSync(join(project, "src/Extra.elm"), "module Extra exposing (loud)\n\nimport Utils\n\n\nloud =\n    Utils.formatName\n");
    rmSync(join(project, "src/FieldRename.elm"));

    const rename = await renameFormatName(client, project);
    assert.equal(rename.isError, false, rename.text);
    // Edits computed from the old text of Main.elm would land two lines too high
    assert.equal(readFileSync(main, "utf-8"), shifted.replaceAll("formatName", "shout"));
    assert.match(readFileSync(join(project, "src/Extra.elm"), "utf-8"), /Utils\.shout/);
    assert.match(rename.text, /Applied 7 edit\(s\) in 3 file\(s\)/);
  });
}

test("a module moved to another source directory is found in its new place", async (t) => {
  const project = copyFixture(t);
  addSourceDirectory(project, "lib");
  mkdirSync(join(project, "lib"));
  const client = await connect(t, { cwd: project });
  // Main.elm calls greet, which Utils.elm defines
  const definitionOfGreet = () =>
    callTool(client, "elm_definition", { file_path: join(project, "src/Main.elm"), line: 48, character: 16 });
  assert.equal((await definitionOfGreet()).text, `Definition at ${join(project, "src/Utils.elm")}:12:0`);

  renameSync(join(project, "src/Utils.elm"), join(project, "lib/Utils.elm"));

  assert.equal((await definitionOfGreet()).text, `Definition at ${join(project, "lib/Utils.elm")}:12:0`);
});

test("a source directory that appears after the server started is indexed", async (t) => {
  const project = copyFixture(t);
  addSourceDirectory(project, "generated");
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  await callTool(client, "elm_symbols", { file_path: utils });

  // A code generator writes its directory later. elm.json listed it all along.
  mkdirSync(join(project, "generated"));
  const consumer = join(project, "generated/Consumer.elm");
  const text = "module Consumer exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(consumer, text);

  const rename = await renameFormatName(client, project);
  assert.equal(rename.isError, false, rename.text);
  assert.equal(readFileSync(consumer, "utf-8"), text.replaceAll("formatName", "shout"));
});

test("a source directory added to elm.json is indexed", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const usesOfFormatName = () =>
    callTool(client, "elm_references", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0 });
  mkdirSync(join(project, "lib"));
  const extra = join(project, "lib/Extra.elm");
  writeFileSync(extra, "module Extra exposing (loud)\n\nimport Utils\n\n\nloud =\n    Utils.formatName\n");
  // lib is no source directory yet, so the new module is not part of the project
  assert.doesNotMatch((await usesOfFormatName()).text, /Extra\.elm/);

  addSourceDirectory(project, "lib");

  assert.match((await usesOfFormatName()).text, new RegExp(`${extra}:7:`));
});

test("a file outside the source directories is followed once a tool was called on it", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const rename = (from, to) => renameFormatName(client, project, from, to);
  mkdirSync(join(project, "examples"));
  const utilsTest = join(project, "examples/UtilsTest.elm");
  const text = "module UtilsTest exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(utilsTest, text);
  // An example is no source file. The language server learns of it here.
  await callTool(client, "elm_symbols", { file_path: utilsTest });

  const shifted = text.replace("import Utils", "-- added\n-- by hand\nimport Utils");
  writeFileSync(utilsTest, shifted);
  const renamed = await rename("formatName", "shout");
  assert.equal(renamed.isError, false, renamed.text);
  // Edits computed from the text the server was given would land two lines too high
  assert.equal(readFileSync(utilsTest, "utf-8"), shifted.replaceAll("formatName", "shout"));

  rmSync(utilsTest);
  const back = await rename("shout", "formatName");
  assert.match(back.text, /Applied 6 edit\(s\) in 2 file\(s\)/);
});

test("a file out of reach is not taken for a deleted one", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  const rename = (client, from, to) => renameFormatName(client, project, from, to);
  const consumer = (module) => `module ${module} exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n`;
  // An example, which the index knows from a tool call on it
  const examples = join(project, "examples");
  const utilsTest = join(examples, "UtilsTest.elm");
  mkdirSync(examples);
  writeFileSync(utilsTest, consumer("UtilsTest"));
  // A module that is a link to a file kept somewhere else
  const vault = join(tempDir(t), "vault");
  const linked = join(project, "src/Linked.elm");
  mkdirSync(vault);
  writeFileSync(join(vault, "Linked.elm"), consumer("Linked"));
  symlinkSync(join(vault, "Linked.elm"), linked);
  const client = await connect(t, { cwd: project });
  await callTool(client, "elm_symbols", { file_path: utilsTest });

  try {
    chmodSync(examples, 0o000);
    assert.deepEqual(await rename(client, "formatName", "shout"), {
      text: `Cannot read ${utilsTest}: Permission denied (os error 13).`,
      isError: true,
    });
    chmodSync(examples, 0o755);
    chmodSync(vault, 0o000);
    assert.deepEqual(await rename(client, "formatName", "shout"), {
      text: `Cannot read ${linked}: Permission denied (os error 13).`,
      isError: true,
    });
  } finally {
    chmodSync(examples, 0o755);
    chmodSync(vault, 0o755);
  }

  // Both in reach again, and neither was dropped from the index meanwhile
  const renamed = await rename(client, "formatName", "shout");
  assert.match(renamed.text, /Applied 10 edit\(s\) in 4 file\(s\)/);
  assert.equal(readFileSync(utilsTest, "utf-8"), consumer("UtilsTest").replaceAll("formatName", "shout"));
  assert.equal(readFileSync(linked, "utf-8"), consumer("Linked").replaceAll("formatName", "shout"));
});

// An agent copies a module, as a backup before a risky change or to start a new module from it.
// Until the copy has a name of its own, two files declare one module. The compiler reads the
// one whose path spells the name, and so does a refactoring, whatever becomes of the copy.
for (const [fate, settle] of [
  ["is still there", () => {}],
  ["is deleted", (copy) => rmSync(copy)],
  ["gets a name of its own", (copy) => writeFileSync(copy, readFileSync(copy, "utf-8").replace("module Utils ", "module UtilsBackup "))],
]) {
  test(`a module is refactored as itself when a copy of it ${fate}`, async (t) => {
    const project = copyFixture(t);
    const client = await connect(t, { cwd: project });
    const [main, utils, copy] = ["Main.elm", "Utils.elm", "UtilsBackup.elm"].map((name) => join(project, "src", name));
    await callTool(client, "elm_symbols", { file_path: utils });

    const text = readFileSync(utils, "utf-8");
    writeFileSync(copy, text);
    await callTool(client, "elm_symbols", { file_path: main });
    settle(copy);

    // Utils.elm imports Types, and did not change on disk in all this
    const renamed = await callTool(client, "elm_rename_file", { file_path: join(project, "src/Types.elm"), new_name: "Models.elm" });
    assert.equal(renamed.isError, false, renamed.text);
    assert.match(readFileSync(utils, "utf-8"), /^import Models exposing \(User\)$/m);
    // "greet" in Main.elm is the one of Utils.elm
    const lines = readFileSync(main, "utf-8").split("\n");
    const line = lines.findIndex((text) => text.includes("(greet model.user)"));
    const definition = await callTool(client, "elm_definition", { file_path: main, line, character: lines[line].indexOf("greet") });
    assert.match(definition.text, /src\/Utils\.elm:12:/);
    // A copy that still declares Utils is no module of the project, and nothing in it is rewritten
    if (fate === "is still there") assert.equal(readFileSync(copy, "utf-8"), text);
  });
}

test("a module is renamed on lines that hold letters outside ASCII", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // A use of the module behind such a letter, and then a module whose own name holds two
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("text (greet model.user)", 'text ("café " ++ Utils.helper (greet model.user))'));
  const client = await connect(t, { cwd: project });

  const there = await callTool(client, "elm_rename_file", { file_path: at("Utils.elm"), new_name: "Été.elm" });
  assert.equal(there.isError, false, there.text);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Été exposing \(formatName, greet\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /text \("café " \+\+ Été\.helper \(greet model\.user\)\)/);

  const back = await callTool(client, "elm_rename_file", { file_path: at("Été.elm"), new_name: "Helpers.elm" });
  assert.equal(back.isError, false, back.text);
  assert.match(readFileSync(at("Helpers.elm"), "utf-8"), /^module Helpers exposing \(formatName, greet, helper\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /text \("café " \+\+ Helpers\.helper \(greet model\.user\)\)/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a module is renamed and moved however its module line and its imports are laid out", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Two spaces, and the word "exposing" on a line of its own, as an old elm-format wrote it. The compiler takes both.
  // The comment above holds a line that reads like a declaration and is none.
  const utils = readFileSync(at("Utils.elm"), "utf-8");
  writeFileSync(at("Utils.elm"), utils.replace(/^module Utils exposing \(([^)]*)\)/, "{- Once this was\nmodule Notes exposing (..)\n-}\nmodule  Utils\n    exposing\n        ($1)"));
  writeFileSync(at("Types.elm"), readFileSync(at("Types.elm"), "utf-8").replace(/^module Types exposing/, "module   Types   exposing"));
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Utils exposing", "import  Utils\n    exposing"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_file", { file_path: at("Utils.elm"), new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at("Helpers.elm"), "utf-8"), /^\{- Once this was\nmodule Notes exposing \(\.\.\)\n-\}\nmodule  Helpers\n    exposing\n        \(formatName, greet, helper\)/);
  const moved = await callTool(client, "elm_move_file", { file_path: at("Types.elm"), target_path: "src/Data/Types.elm" });
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(at("Data/Types.elm"), "utf-8"), /^module   Data\.Types   exposing /);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Data\.Types exposing \(User, defaultUser\)\nimport  Helpers\n    exposing \(formatName, greet\)$/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a definition is found in the module that a name is qualified with", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Three modules with a function called helper, and Main.elm calls the one of Other
  for (const name of ["Aaa", "Other"]) {
    writeFileSync(at(`${name}.elm`), `module ${name} exposing (helper)\n\n\nhelper : String -> String\nhelper text =\n    text\n`);
  }
  const main = readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Other\n").replace("text (greet model.user)", "text (Other.helper (greet model.user))");
  writeFileSync(at("Main.elm"), main);
  const lines = main.split("\n");
  const line = lines.findIndex((text) => text.includes("Other.helper"));
  const client = await connect(t, { cwd: project });

  const found = await callTool(client, "elm_definition", { file_path: at("Main.elm"), line, character: lines[line].indexOf("Other.helper") + "Other.".length });
  assert.match(found.text, new RegExp(`${at("Other.elm")}:5:0`));
});

// Three refactorings write by the bare name as well. An application has a module for each page,
// and each of them a Model with a title and a Msg with a NoOp. Shell wraps the messages of Home
// and has a NoOp of its own. Until the three go by the module, these fail.
function pagesOf(t) {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const page = (name, field, variant) => [
    `module Page.${name} exposing (Model, Msg(..), update)`,
    ...["", "", "type alias Model =", "    { title : String", `    , ${field}`, "    }"],
    ...["", "", "type Msg", "    = NoOp", `    | ${variant}`],
    ...["", "", "update : Msg -> Model -> Model", "update msg model =", "    case msg of", "        NoOp ->", "            { model | title = model.title }"],
    ...["", `        ${variant} ->`, "            model", ""],
  ];
  const shell = [
    ...["module Shell exposing (Msg(..), step)", "", "import Page.Home", "", "", "type Msg", "    = NoOp", "    | Home Page.Home.Msg"],
    ...["", "", "step : Msg -> Int -> Int", "step msg count =", "    case msg of", "        NoOp ->", "            count"],
    ...["", "        Home Page.Home.NoOp ->", "            count", "", "        Home Page.Home.Bump ->", "            count + 1", ""],
  ];
  mkdirSync(at("Page"));
  writeFileSync(at("Page/Home.elm"), page("Home", "count : Int", "Bump").join("\n"));
  writeFileSync(at("Page/Settings.elm"), page("Settings", "dark : Bool", "Toggle").join("\n"));
  writeFileSync(at("Shell.elm"), shell.join("\n"));
  const text = (name) => readFileSync(at(name), "utf-8");
  return { project, home: at("Page/Home.elm"), text, settings: text("Page/Settings.elm"), shell: text("Shell.elm") };
}

test("a renamed variant leaves the variant of that name in another module alone", async (t) => {
  const { project, home, text, settings, shell } = pagesOf(t);
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_variant", { file_path: home, line: 10, character: 6, old_name: "NoOp", newName: "Idle" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(text("Page/Home.elm"), /^        Idle ->$/m);
  assert.equal(text("Page/Settings.elm"), settings);
  assert.equal(text("Shell.elm"), shell.replace("Page.Home.NoOp", "Page.Home.Idle"));
});

test("a variant added to a type is no branch by its bare name in a case over another type", async (t) => {
  const { project, home, text } = pagesOf(t);
  const client = await connect(t, { cwd: project });

  const added = await callTool(client, "elm_add_variant", { file_path: home, type_name: "Msg", new_variant_name: "Reset" });
  assert.equal(added.isError, false, added.text);
  assert.match(text("Page/Home.elm"), /^        Reset ->$/m);
  // Shell.step matches on the Msg of Shell, which has no Reset. What it lacks is a branch for Home Page.Home.Reset.
  assert.doesNotMatch(text("Shell.elm"), /^        Reset ->$/m);
});

test("an added variant comes with the branches that take it unasked", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Mood.elm");
  const branches = (...these) => these.map(([pattern, value]) => `        ${pattern} ->\n            ${value}\n`).join("\n");
  const code = [
    "module Mood exposing (..)",
    "type Mood\n    = Good\n    | Fine\n    | Bad",
    `word : Mood -> String\nword mood =\n    case mood of\n${branches(["Good", '"good"'], ["Fine", '"fine"'], ["Bad", '"bad"'])}`,
    `points : Mood -> Int -> Int\npoints mood n =\n    case ( mood, n ) of\n${branches(["( Good, _ )", "2"], ["_", "0"])}`,
  ];
  writeFileSync(file, code.join("\n\n\n"));
  const client = await connect(t, { cwd: project });

  const added = await callTool(client, "elm_add_variant", { file, type: "Mood", variant: "Awful" });
  assert.equal(added.isError, false, added.text);
  const lines = readFileSync(file, "utf-8").split("\n");
  assert.deepEqual(added.text.split("\n").slice(-3), [
    "The compiler takes these as they are, so see whether each is right for Awful:",
    `  src/Mood.elm:${lines.indexOf("        _ ->") + 1} \`_\` takes it`,
    "Skip git diff/grep; run the compiler once and stop if it passes.",
  ]);
});

test("a renamed field leaves the field of that name in another module's record alone", async (t) => {
  const { project, home, text, settings } = pagesOf(t);
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: home, line: 4, character: 6, old_name: "title", newName: "heading" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(text("Page/Home.elm"), /^            \{ model \| heading = model\.heading \}$/m);
  assert.equal(text("Page/Settings.elm"), settings);
});

// A field rename goes by the type of the record, and leaves the uses whose type it does not work
// out: in a chain, in a pattern that is no argument of a function, and on what such a pattern
// binds. Until it reads those types, this fails.
test("a renamed field is renamed wherever its record is taken apart", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Sizes.elm");
  const lines = [
    ...["module Sizes exposing (Box, Shape(..), Size, area, double, inside, twice, wide, wider)", "", ""],
    ...["type alias Size =", "    { width : Float", "    , height : Float", "    }", "", ""],
    ...["type alias Box =", "    { size : Size", "    }", "", ""],
    ...["type Shape", "    = Square Size", "    | Dot", "", ""],
    ...["area : Size -> Float", "area size =", "    size.width * size.height", "", ""],
    ...["inside : Box -> Float", "inside box =", "    box.size.width", "", ""],
    ...["wide : Shape -> Float", "wide shape =", "    case shape of", "        Square { width } ->", "            width * 2", "", "        Dot ->", "            0", "", ""],
    ...["wider : Shape -> Float", "wider shape =", "    case shape of", "        Square size ->", "            size.width", "", "        Dot ->", "            0", "", ""],
    ...["double : Size -> Float", "double size =", "    let", "        { width } =", "            size", "    in", "    width * 2", "", ""],
    ...["twice : List Size -> List Float", "twice sizes =", "    List.map (\\{ width } -> width * 2) sizes", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: file, line: 4, character: 6, old_name: "width", newName: "breadth" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.equal(readFileSync(file, "utf-8"), lines.join("\n").replaceAll("width", "breadth"));
});

// Removing a field takes more along in two layouts: an alias on one line goes whole, and the
// first field of a literal on several lines leaves its brace alone on a line. Until the tool
// edits the field and nothing else, this fails.
test("a removed field takes nothing else along", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Pets.elm");
  const person = "type alias Person = { name : String, age : Int }";
  const lines = [
    ...["module Pets exposing (Person, Pet, rex)", "", "", person, "", ""],
    ...["type alias Pet =", "    { kind : String", "    , legs : Int", "    }", "", ""],
    ...["rex : Pet", "rex =", '    { kind = "dog"', "    , legs = 4", "    }", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });
  const remove = (line, field) => callTool(client, "elm_remove_field", { file_path: file, line, character: lines[line].indexOf(field), field_name: field });

  // The lower one first, so that the line of the other stays where it is
  assert.equal((await remove(7, "kind")).isError, false);
  assert.equal((await remove(3, "age")).isError, false);
  const left = lines.join("\n").replace(person, "type alias Person = { name : String }").replace("    { kind : String\n    , legs", "    { legs").replace('    { kind = "dog"\n    , legs', "    { legs");
  assert.equal(readFileSync(file, "utf-8"), left);
});

test("a port module is renamed and moved like any other module", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Ports has a port module below it. Main.elm imports both.
  mkdirSync(at("Ports"));
  writeFileSync(at("Ports.elm"), "port module Ports exposing (send)\n\n\nport send : String -> Cmd msg\n");
  writeFileSync(at("Ports/Log.elm"), "port module Ports.Log exposing (log)\n\n\nport log : String -> Cmd msg\n");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Ports\nimport Ports.Log\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_file", { file_path: at("Ports.elm"), new_name: "Outbox.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at("Outbox.elm"), "utf-8"), /^port module Outbox exposing \(send\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Outbox\nimport Ports\.Log$/m);
  // The module line of the port module below is no use of the renamed module
  assert.match(readFileSync(at("Ports/Log.elm"), "utf-8"), /^port module Ports\.Log exposing \(log\)$/m);

  const moved = await callTool(client, "elm_move_file", { file_path: at("Outbox.elm"), target_path: at("Js/Outbox.elm") });
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(at("Js/Outbox.elm"), "utf-8"), /^port module Js\.Outbox exposing \(send\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Js\.Outbox\nimport Ports\.Log$/m);
});

test("a renamed module leaves the modules below it their names", async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  // Utils has a module below it, as Page has Page.Home. Main.elm names both by their full names.
  mkdirSync(join(project, "src/Utils"));
  writeFileSync(join(project, "src/Utils/Extra.elm"), 'module Utils.Extra exposing (pad)\n\n\npad : String -> String\npad text =\n    " " ++ text\n');
  const before = readFileSync(main, "utf-8");
  writeFileSync(
    main,
    before
      .replace("import Utils exposing (formatName, greet)", "import Utils exposing (formatName, greet)\nimport Utils.Extra")
      .replace("text (greet model.user)", "text (Utils.Extra.pad (Utils.helper (greet model.user)))")
  );
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_file", { file_path: join(project, "src/Utils.elm"), new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  const after = readFileSync(main, "utf-8");
  assert.match(after, /^import Helpers exposing \(formatName, greet\)\nimport Utils\.Extra$/m);
  assert.match(after, /text \(Utils\.Extra\.pad \(Helpers\.helper \(greet model\.user\)\)\)/);
});

test("a copy that is renamed takes a name of its own, and no importer of the module it was made from", async (t) => {
  const project = copyFixture(t);
  const [main, utils, copy, spare] = ["Main.elm", "Utils.elm", "UtilsBackup.elm", "Spare.elm"].map((name) => join(project, "src", name));
  writeFileSync(copy, readFileSync(utils, "utf-8"));
  const client = await connect(t, { cwd: project });
  const importer = readFileSync(main, "utf-8");

  // The copy declares Utils, and Main.elm imports Utils: the one in Utils.elm
  const renamed = await callTool(client, "elm_rename_file", { file_path: copy, new_name: "Spare.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(spare, "utf-8"), /^module Spare exposing /);
  assert.equal(readFileSync(main, "utf-8"), importer);
  // From here on it is a module of the project
  assert.match((await callTool(client, "elm_symbols", { file_path: spare })).text, /^Found 3 symbols/);
});

test("a tool called on a copy that still declares another file's module is refused, and says what to do", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // A function that only the copy has. Main.elm has a `view` of its own, which a search by name alone finds.
  writeFileSync(at("UtilsBackup.elm"), `${readFileSync(at("Utils.elm"), "utf-8")}\n\nview : String\nview =\n    ""\n`);
  writeFileSync(at("TypesBackup.elm"), readFileSync(at("Types.elm"), "utf-8"));
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);
  // Where `word` stands in a file, as the arguments of a tool
  const place = (name, word) => {
    const lines = readFileSync(at(name), "utf-8").split("\n");
    const line = lines.findIndex((text) => text.includes(word));
    return { file_path: at(name), line, character: lines[line].indexOf(word) };
  };
  const refused = (copy, original, module) =>
    `${at(copy)} declares module ${module}, which is the module of ${at(original)}. ` +
    `Give it a name of its own with elm_rename_file, or edit its module line, and repeat the call.`;

  // The index holds nothing of the copies, so each of these would be answered from other files
  const calls = [
    ["elm_rename_function", { ...place("UtilsBackup.elm", "view :"), old_name: "view", newName: "show" }, refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_rename_function", { ...place("UtilsBackup.elm", "helper :"), old_name: "helper", newName: "assist" }, refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_references", place("UtilsBackup.elm", "helper :"), refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_definition", place("UtilsBackup.elm", "formatName name"), refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_symbols", { file_path: at("UtilsBackup.elm") }, refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_move_function", { ...place("UtilsBackup.elm", "helper :"), function_name: "helper", target_module: at("Main.elm") }, refused("UtilsBackup.elm", "Utils.elm", "Utils")],
    ["elm_rename_type", { ...place("TypesBackup.elm", "Guest ="), old_name: "Guest", newName: "Visitor" }, refused("TypesBackup.elm", "Types.elm", "Types")],
    ["elm_remove_field", { ...place("TypesBackup.elm", "email :"), field_name: "email" }, refused("TypesBackup.elm", "Types.elm", "Types")],
    ["elm_prepare_add_variant", { file_path: at("TypesBackup.elm"), type_name: "Guest", new_variant_name: "Other" }, refused("TypesBackup.elm", "Types.elm", "Types")],
  ];
  for (const [tool, args, message] of calls) {
    const answer = await callTool(client, tool, args);
    assert.deepEqual({ tool, isError: answer.isError, text: answer.text }, { tool, isError: true, text: message });
  }
  assert.deepEqual(sourcesOf(project), before);

  // A file in no source directory can be a program of its own, which the compiler builds when it
  // is given the path. The index has room for one Main all the same, and says so in other words.
  mkdirSync(join(project, "examples/Demo"), { recursive: true });
  const demo = join(project, "examples/Demo/Main.elm");
  writeFileSync(demo, 'module Main exposing (main)\n\nimport Html\n\n\nmain =\n    Html.text "demo"\n');
  const outside = await callTool(client, "elm_symbols", { file_path: demo });
  assert.deepEqual([outside.isError, outside.text], [
    true,
    `${demo} declares module Main, and so does ${at("Main.elm")}, which lies where a source directory spells that name. ` +
      `The index keeps one file for each module name, so it keeps nothing of this file, which is in no source directory, and no tool can start from it. ` +
      `If it is a copy, give it a name of its own with elm_rename_file and repeat the call.`,
  ]);

  // The build takes any file, and has the compiler's own words for a module at the wrong place
  const built = await callTool(client, "elm_diagnostics", { file_path: at("UtilsBackup.elm") });
  assert.doesNotMatch(built.text, /which is the module of/);
  // The way out that the refusal names. Below a directory, the name is the one the new path spells.
  mkdirSync(at("Backup"));
  renameSync(at("TypesBackup.elm"), at("Backup/Types.elm"));
  const renamed = await callTool(client, "elm_rename_file", { file_path: at("Backup/Types.elm"), new_name: "Models.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at("Backup/Models.elm"), "utf-8"), /^module Backup\.Models exposing /);
  assert.match((await callTool(client, "elm_symbols", { file_path: at("Backup/Models.elm") })).text, /^Found 4 symbols/);
  // Moving the other copy leaves the importers of Utils with the module they import
  const moved = await callTool(client, "elm_move_file", { file_path: at("UtilsBackup.elm"), target_path: at("Backup/Helpers.elm") });
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(at("Backup/Helpers.elm"), "utf-8"), /^module Backup\.Helpers exposing /);
  assert.equal(readFileSync(at("Main.elm"), "utf-8"), before["Main.elm"]);

  // Below a source directory a path that spells no module name is refused, as a move there is.
  // In no source directory the file keeps the first parts of the name it declares.
  mkdirSync(at("pages"));
  writeFileSync(at("pages/Home.elm"), "module Home exposing (home)\n\n\nhome =\n    1\n");
  const misplaced = await callTool(client, "elm_rename_file", { file_path: at("pages/Home.elm"), new_name: "Start.elm" });
  assert.equal(misplaced.isError, true);
  assert.match(misplaced.text, /"pages" cannot be part of a module name/);
  assert.ok(existsSync(at("pages/Home.elm")));
  mkdirSync(join(project, "examples/Support"), { recursive: true });
  const support = join(project, "examples/Support/Fake.elm");
  writeFileSync(support, "module Support.Fake exposing (fake)\n\n\nfake =\n    1\n");
  const supported = await callTool(client, "elm_rename_file", { file_path: support, new_name: "Stub.elm" });
  assert.equal(supported.isError, false, supported.text);
  assert.match(readFileSync(join(project, "examples/Support/Stub.elm"), "utf-8"), /^module Support\.Stub exposing /);
});

test("a file is the same file however its name is spelled in upper and lower case", async (t) => {
  const project = copyFixture(t);
  const [main, utils, spelled] = ["Main.elm", "Utils.elm", "utils.elm"].map((name) => join(project, "src", name));
  // Where the file system tells the two apart, there is no file of that name
  if (!existsSync(spelled)) return t.skip("this file system tells upper case from lower case");
  const client = await connect(t, { cwd: project });

  // Taken for another file that declares Utils, it would count as a copy of the module
  assert.match((await callTool(client, "elm_symbols", { file_path: spelled })).text, /^Found 3 symbols/);
  const renamed = await callTool(client, "elm_rename_file", { file_path: spelled, new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /Updated 1 import\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(main, "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
  assert.equal(existsSync(utils), false);

  // Through a linked directory, where the real path differs from the given one in more than its case,
  // with the link and a directory behind it spelled wrongly as well
  const linked = join(tempDir(t), "linked");
  symlinkSync(copyFixture(t), linked);
  const misspelled = join(dirname(linked), "LINKED/SRC/utils.elm");
  assert.match((await callTool(client, "elm_symbols", { file_path: misspelled })).text, /^Found 3 symbols/);
  const again = await callTool(client, "elm_rename_file", { file_path: misspelled, new_name: "Helpers.elm" });
  assert.match(again.text, /Updated 1 import\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(join(linked, "src/Main.elm"), "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);

  // The module a function moves to is named by a path as well, here with the project's own directory in another case
  const other = copyFixture(t);
  const shouted = join(dirname(other), basename(other).toUpperCase(), "src/Types.elm");
  const moved = await callTool(client, "elm_move_function", { file_path: join(other, "src/Utils.elm"), line: 6, character: 0, function_name: "formatName", target_module: shouted });
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(join(other, "src/Types.elm"), "utf-8"), /^formatName name =$/m);
});

test("a link to a file keeps its own name, whatever the file it leads to is called", async (t) => {
  const project = copyFixture(t);
  const [main, utils] = ["Main.elm", "Utils.elm"].map((name) => join(project, "src", name));
  // Utils.elm is a link to a file whose name differs from its own in letter case alone
  mkdirSync(join(project, "vendor"));
  renameSync(utils, join(project, "vendor/utils.elm"));
  symlinkSync(join(project, "vendor/utils.elm"), utils);
  const client = await connect(t, { cwd: project });

  assert.match((await callTool(client, "elm_symbols", { file_path: utils })).text, /^Found 3 symbols/);
  const renamed = await callTool(client, "elm_rename_file", { file_path: utils, new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /Updated 1 import\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(main, "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
});

test("a source directory is the same directory however elm.json spells it", async (t) => {
  const project = copyFixture(t);
  const [main, utils] = ["Main.elm", "Utils.elm"].map((name) => join(project, "src", name));
  // Where the file system tells the two apart, elm.json would name a directory that is not there
  if (!existsSync(join(project, "SRC"))) return t.skip("this file system tells upper case from lower case");
  writeFileSync(join(project, "elm.json"), readFileSync(join(project, "elm.json"), "utf-8").replace('"src"', '"SRC"'));
  const client = await connect(t, { cwd: project });

  // Taken for a file outside the source directory SRC, it would be no module of the project
  assert.match((await callTool(client, "elm_symbols", { file_path: utils })).text, /^Found 3 symbols/);
  const renamed = await callTool(client, "elm_rename_file", { file_path: utils, new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /Updated 1 import\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(main, "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
  // A move names the module by its path below the source directory, which has to be the one the file lies in
  const moved = await callTool(client, "elm_move_file", { file_path: join(project, "src/Helpers.elm"), target_path: "src/Lib/Helpers.elm" });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /^Moved Helpers to Lib\.Helpers$/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
});

test("a project behind a link is reached by the link's own name", async (t) => {
  // Projects is a link to a directory called projects, in another place: the two names differ in letter case alone
  const [home, data] = ["home", "data"].map((name) => join(tempDir(t), name));
  mkdirSync(home);
  mkdirSync(join(data, "projects"), { recursive: true });
  cpSync(copyFixture(t), join(data, "projects/fixture"), { recursive: true });
  symlinkSync(join(data, "projects"), join(home, "Projects"));
  // Where the file system tells the two names apart, a directory of the target's name can lie beside the link
  const beside = join(home, "projects/fixture");
  const caseCounts = !existsSync(join(home, "projects"));
  if (caseCounts) cpSync(join(data, "projects/fixture"), beside, { recursive: true });
  const utils = join(home, "Projects/fixture/src/Utils.elm");
  const client = await connect(t, { cwd: tempDir(t) });

  assert.match((await callTool(client, "elm_symbols", { file_path: utils })).text, /^Found 3 symbols/);
  assert.ok((await callTool(client, "elm_references", { file_path: utils, line: 6, character: 0 })).text.includes(`${utils}:`));
  const renamed = await callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: "formatName", newName: "shout" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /src\/Utils\.elm: 4 edits/);
  assert.match(readFileSync(utils, "utf-8"), /^shout name =$/m);
  if (caseCounts) assert.match(readFileSync(join(beside, "src/Utils.elm"), "utf-8"), /^formatName name =$/m);
});

test("a file moved into a directory is named by the directory as the disk spells it", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  mkdirSync(at("Api"));
  if (!existsSync(at("API"))) return t.skip("this file system tells upper case from lower case");
  const client = await connect(t, { cwd: project });

  // Taken as it is written, the target would make a module API.Utils of a file that lies in src/Api
  const moved = await callTool(client, "elm_move_file", { file_path: at("Utils.elm"), target_path: "src/API/Utils.elm" });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /^Moved Utils to Api\.Utils$/m);
  assert.match(readFileSync(at("Api/Utils.elm"), "utf-8"), /^module Api\.Utils exposing /);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Api\.Utils exposing \(formatName, greet\)$/m);
  // And it is that module from here on, under either spelling
  assert.match((await callTool(client, "elm_symbols", { file_path: at("API/Utils.elm") })).text, /^Found 3 symbols/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a source directory is found in the form the disk keeps its accent in", async (t) => {
  const project = copyFixture(t);
  // The disk keeps the accent as a letter and a mark. elm.json and a caller write it as one letter.
  const [onDisk, asWritten] = ["co\u0301digo", "c\u00f3digo"].map((name) => join(project, name));
  renameSync(join(project, "src"), onDisk);
  if (!existsSync(asWritten)) return t.skip("this file system tells the two forms of an accent apart");
  writeFileSync(join(project, "elm.json"), readFileSync(join(project, "elm.json"), "utf-8").replace('"src"', '"c\u00f3digo"'));
  const client = await connect(t, { cwd: project });

  for (const directory of [onDisk, asWritten]) {
    assert.match((await callTool(client, "elm_symbols", { file_path: join(directory, "Utils.elm") })).text, /^Found 3 symbols/);
  }
  const renamed = await callTool(client, "elm_rename_file", { file_path: join(asWritten, "Utils.elm"), new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /Updated 1 import\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(join(onDisk, "Main.elm"), "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
});

test("a source directory beside a project behind a link is the one the compiler reads", async (t) => {
  // home/app is a link to data/app, and elm.json lists "../shared". Read from the real place of
  // the project, that is data/shared. Read from the text of the path, it would be home/shared.
  for (const sibling of [false, true]) {
    const [home, data] = ["home", "data"].map((name) => join(tempDir(t), name));
    mkdirSync(home);
    mkdirSync(join(data, "shared"), { recursive: true });
    cpSync(copyFixture(t), join(data, "app"), { recursive: true });
    symlinkSync(join(data, "app"), join(home, "app"));
    const project = join(home, "app");
    addSourceDirectory(project, "../shared");
    const consumer = "module Consumer exposing (shown)\n\nimport Utils exposing (formatName)\n\n\nshown : String\nshown =\n    formatName \"x\"\n";
    writeFileSync(join(data, "shared/Consumer.elm"), consumer);
    const main = join(project, "src/Main.elm");
    writeFileSync(main, readFileSync(main, "utf-8").replace("import Browser\n", "import Browser\nimport Consumer\n"));
    // A directory of the same name beside the link belongs to something else
    if (sibling) {
      mkdirSync(join(home, "shared"));
      writeFileSync(join(home, "shared/Consumer.elm"), consumer);
    }
    const client = await connect(t, { cwd: tempDir(t) });

    const renamed = await renameFormatName(client, project);
    assert.equal(renamed.isError, false, renamed.text);
    assert.match(readFileSync(join(data, "shared/Consumer.elm"), "utf-8"), /^import Utils exposing \(shout\)$/m);
    if (sibling) assert.equal(readFileSync(join(home, "shared/Consumer.elm"), "utf-8"), consumer);
    assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
  }
});

test("a source directory listed through a link to nothing is the one the language server reads", async (t) => {
  // "gone" leads nowhere, so the file system has no place for "gone/../../shared". The language server
  // reads ".." from the text there, and the wrapper has to arrive at the same directory to let a change in.
  const project = copyFixture(t, "app");
  const shared = join(dirname(project), "shared");
  mkdirSync(shared);
  symlinkSync("nowhere", join(project, "gone"));
  addSourceDirectory(project, "gone/../../shared");
  const consumer = join(shared, "Consumer.elm");
  writeFileSync(consumer, "module Consumer exposing (shown)\n\nimport Utils exposing (formatName)\n\n\nshown : String\nshown =\n    formatName \"x\"\n");
  const client = await connect(t, { cwd: project });

  const renamed = await renameFormatName(client, project);
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(consumer, "utf-8"), /^import Utils exposing \(shout\)$/m);
});

test("a source directory outside the project is the same directory however elm.json spells it", async (t) => {
  const project = join(tempDir(t), "app");
  cpSync(copyFixture(t), project, { recursive: true });
  const shared = join(dirname(project), "shared");
  mkdirSync(shared);
  if (!existsSync(join(dirname(project), "SHARED"))) return t.skip("this file system tells upper case from lower case");
  addSourceDirectory(project, "../SHARED");
  writeFileSync(join(shared, "Consumer.elm"), "module Consumer exposing (shown)\n\nimport Utils exposing (formatName)\n\n\nshown : String\nshown =\n    formatName \"x\"\n");
  const client = await connect(t, { cwd: project });

  // The language server and the wrapper have to agree on the directory, or the change to it is refused
  const renamed = await renameFormatName(client, project);
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(join(shared, "Consumer.elm"), "utf-8"), /^import Utils exposing \(shout\)$/m);
});

test("a module in a directory whose accent the disk keeps as a letter and a mark has its name with one letter", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Foo/Élan on disk in the decomposed form, and in the module line as the compiler wants it
  const [onDisk, composed] = ["Foo/E\u0301lan", "Foo/\u00c9lan"];
  mkdirSync(at(onDisk), { recursive: true });
  if (!existsSync(at(composed))) return t.skip("this file system tells the two forms of an accent apart");
  writeFileSync(at(`${onDisk}/Cafe.elm`), "module Foo.\u00c9lan.Cafe exposing (open)\n\n\nopen : Bool\nopen =\n    True\n");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Foo.\u00c9lan.Cafe\n"));
  const client = await connect(t, { cwd: project });

  assert.match((await callTool(client, "elm_symbols", { file_path: at(`${composed}/Cafe.elm`) })).text, /^Found 1 symbols/);
  const renamed = await callTool(client, "elm_rename_file", { file_path: at(`${composed}/Cafe.elm`), new_name: "Summer.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at(`${onDisk}/Summer.elm`), "utf-8"), /^module Foo\.\u00c9lan\.Summer exposing \(open\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Foo\.\u00c9lan\.Summer$/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a module below two source directories is itself when a copy of it is made", async (t) => {
  // "src" and "src/Sub" are both source directories, and Sub/Utils.elm is the module Sub.Utils of the first
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  addSourceDirectory(project, "src/Sub");
  mkdirSync(at("Sub"));
  writeFileSync(at("Sub/Utils.elm"), readFileSync(at("Utils.elm"), "utf-8").replace("module Utils exposing", "module Sub.Utils exposing"));
  rmSync(at("Utils.elm"));
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Utils exposing", "import Sub.Utils exposing"));
  const client = await connect(t, { cwd: project });
  assert.match((await callTool(client, "elm_symbols", { file_path: at("Sub/Utils.elm") })).text, /^Found 3 symbols/);

  // A backup of it, made while the server runs, still says "module Sub.Utils"
  const backup = readFileSync(at("Sub/Utils.elm"), "utf-8");
  writeFileSync(at("ZZBackup.elm"), backup);
  const renamed = await callTool(client, "elm_rename_file", { file_path: at("Types.elm"), new_name: "Models.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(at("Sub/Utils.elm"), "utf-8"), /^import Models exposing \(User\)$/m);
  assert.equal(readFileSync(at("ZZBackup.elm"), "utf-8"), backup);
  rmSync(at("ZZBackup.elm"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a copy that is there when the server starts takes no module's name either", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const text = readFileSync(utils, "utf-8");
  // One before Utils.elm in any order of names and one after it. The order of the walk is the file system's.
  const copies = ["Aaa.elm", "Zzz.elm"].map((name) => join(project, "src", name));
  for (const copy of copies) writeFileSync(copy, text);
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_file", { file_path: join(project, "src/Types.elm"), new_name: "Models.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(readFileSync(utils, "utf-8"), /^import Models exposing \(User\)$/m);
  assert.deepEqual(copies.map((copy) => readFileSync(copy, "utf-8")), [text, text]);
});

test("a file outside the source directories stays in an index that is built anew", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  mkdirSync(join(project, "examples"));
  const utilsTest = join(project, "examples/UtilsTest.elm");
  const text = "module UtilsTest exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(utilsTest, text);
  await callTool(client, "elm_symbols", { file_path: utilsTest });

  // "elm install" writes elm.json again, and the language server then builds its index anew.
  // In between the file is broken for a moment, and there is no index at all.
  const elmJson = readFileSync(join(project, "elm.json"), "utf-8");
  writeFileSync(join(project, "elm.json"), "{");
  const symbolsOfUtils = () => callTool(client, "elm_symbols", { file_path: join(project, "src/Utils.elm") });
  assert.equal((await symbolsOfUtils()).isError, true);

  // The next two indexes find the file itself unreadable. Each says so, and neither forgets the file.
  writeFileSync(utilsTest, Buffer.from([0xff, 0xfe]));
  for (const ending of ["\n", "\n\n"]) {
    writeFileSync(join(project, "elm.json"), `${elmJson}${ending}`);
    const unread = await symbolsOfUtils();
    assert.equal(unread.isError, true);
    assert.ok(unread.text.includes(utilsTest), unread.text);
  }
  writeFileSync(utilsTest, text);
  writeFileSync(join(project, "elm.json"), elmJson);

  const renamed = await renameFormatName(client, project);
  assert.match(renamed.text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.equal(readFileSync(utilsTest, "utf-8"), text.replaceAll("formatName", "shout"));
});

test("while elm.json cannot be read every tool says so, and the index is built once it can", async (t) => {
  const project = copyFixture(t);
  const elmJson = join(project, "elm.json");
  const sound = readFileSync(elmJson, "utf-8");
  const usesOfFormatName = (client) =>
    callTool(client, "elm_references", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0 });

  // Broken before the language server starts, so it starts without an index
  writeFileSync(elmJson, sound.replace(/\}\s*$/, ",}"));
  const client = await connect(t, { cwd: project });
  const refused = await usesOfFormatName(client);
  assert.equal(refused.isError, true);
  assert.ok(refused.text.startsWith(`Cannot read ${elmJson}: `), refused.text);

  writeFileSync(elmJson, sound);
  const found = await usesOfFormatName(client);
  assert.equal(found.isError, false, found.text);
  assert.match(found.text, /src\/Main\.elm/);

  // Broken again while the server is running
  writeFileSync(elmJson, "{");
  const unread = await usesOfFormatName(client);
  assert.ok(unread.text.startsWith(`Cannot read ${elmJson}: `), unread.text);
  // The compiler answers such an elm.json with an internal error
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: join(project, "src/Utils.elm") }), unread);
  // There and not readable as text is no missing elm.json, whose modules would be looked for in src
  writeFileSync(elmJson, Buffer.from([0xff, 0xfe]));
  assert.equal((await usesOfFormatName(client)).text, `Cannot read ${elmJson}: stream did not contain valid UTF-8.`);
  writeFileSync(elmJson, sound);
  assert.deepEqual(await usesOfFormatName(client), found);
});

test("while a source file cannot be read every tool that goes by the index says so, and the file is indexed once it can", async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  const utils = join(project, "src/Utils.elm");
  const text = readFileSync(main);
  const { atime, mtime } = statSync(main);
  // Not text, of the length and with the date the file had. A file without read permission fails the same way.
  const unreadable = () => {
    writeFileSync(main, Buffer.alloc(text.length, 0xff));
    utimesSync(main, atime, mtime);
  };
  const readable = () => {
    writeFileSync(main, text);
    utimesSync(main, atime, mtime);
  };
  const rename = (client, from, to) => renameFormatName(client, project, from, to);

  // Unreadable when the language server starts
  unreadable();
  const client = await connect(t, { cwd: project });
  assert.deepEqual(await rename(client, "formatName", "shout"), {
    text: `Cannot read ${main}: stream did not contain valid UTF-8.`,
    isError: true,
  });
  assert.match(readFileSync(utils, "utf-8"), /^formatName name =$/m);

  // Nothing about the file tells that it changed, except that it was never read
  readable();
  const renamed = await rename(client, "formatName", "shout");
  assert.match(renamed.text, /Applied 6 edit\(s\) in 2 file\(s\)/);
  assert.match(readFileSync(main, "utf-8"), /shout model\.user\.name/);

  // Unreadable later on
  writeFileSync(main, Buffer.from([0xff]));
  assert.equal((await rename(client, "shout", "formatName")).text, `Cannot read ${main}: stream did not contain valid UTF-8.`);
});

test("while a directory of sources cannot be listed every tool that goes by the index says so", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const hidden = join(project, "src/Hidden");
  const deep = join(hidden, "Deep.elm");
  mkdirSync(hidden);
  writeFileSync(deep, "module Hidden.Deep exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n");
  const rename = (client, from, to) => renameFormatName(client, project, from, to);
  const refused = { text: `Cannot read ${hidden}: Permission denied (os error 13).`, isError: true };

  try {
    // Closed when the language server starts
    chmodSync(hidden, 0o000);
    const client = await connect(t, { cwd: project });
    assert.deepEqual(await rename(client, "formatName", "shout"), refused);
    assert.match(readFileSync(utils, "utf-8"), /^formatName name =$/m);

    chmodSync(hidden, 0o755);
    assert.equal((await rename(client, "formatName", "shout")).isError, false);
    assert.match(readFileSync(deep, "utf-8"), /^    shout$/m);

    // Closed later on. A rename that left the module in it as it was would break the build.
    chmodSync(hidden, 0o000);
    assert.deepEqual(await rename(client, "shout", "formatName"), refused);
  } finally {
    // Open again, or the copy of the project cannot be removed
    chmodSync(hidden, 0o755);
  }
});

test("a function is moved into a port module whose name holds a digit", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Step2.elm"), "port module Step2 exposing (send)\n\n\nport send : String -> Cmd msg\n");
  writeFileSync(at("Bare.elm"), "one =\n    1\n");
  const client = await connect(t, { cwd: project });
  const move = (target) => moveFormatName(client, project, target);
  const before = sourcesOf(project);

  // A file without a module line has no name to import the function from
  assert.deepEqual(await move("Bare.elm"), { text: `Cannot move function: ${at("Bare.elm")} declares no module`, isError: true });
  assert.deepEqual(sourcesOf(project), before);

  const moved = await move("Step2.elm");
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(at("Step2.elm"), "utf-8"), /^port module Step2 exposing \(send, formatName\)$/m);
  // Utils.elm still calls the function, and Main.elm listed it in its import of Utils
  assert.match(readFileSync(at("Utils.elm"), "utf-8"), /^import Step2 exposing \(formatName\)$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Step2 exposing \(formatName\)$/m);
});

test("a module without an import gets its first one above its declarations, whatever a string below holds", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // A template in a string, with a line that reads like an import in the first column and one that is indented
  const page = ["page : String", "page =", '    """', "import Html exposing (text)", "    import Html.Attributes", '"""'];
  // heading calls title, so Templates imports title from where it goes
  const heading = ["", "", "heading : String", "heading =", "    title", ""];
  writeFileSync(at("Templates.elm"), ["module Templates exposing (page, title)", "", "", ...page, "", "", "title : String", "title =", '    "Title"', ...heading].join("\n"));
  writeFileSync(at("Told.elm"), "module Told exposing (told)\n\n\ntold : Int\ntold =\n    0\n");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Templates\nimport Told\n"));
  const client = await connect(t, { cwd: project });

  const moved = await callTool(client, "elm_move_function", { file_path: at("Templates.elm"), line: 12, character: 0, function_name: "title", target_module: at("Told.elm") });
  assert.equal(moved.isError, false, moved.text);
  const left = readFileSync(at("Templates.elm"), "utf-8");
  assert.equal(left, ["module Templates exposing (page)", "", "import Told exposing (title)", "", "", ...page, ...heading].join("\n"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a function moves between modules whatever their exposing lists look like", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const write = (name, lines) => writeFileSync(at(name), lines.join("\n") + "\n");
  const kind = (name) => ["", "", `type ${name}`, `    = ${name}`];
  const word = (name, body = "text") => ["", "", `${name} : String -> String`, `${name} text =`, `    ${body}`];
  // A list that elm-format does not get on one line, with an item that has parentheses of its own, and with
  // comments that hold what a list is made of. The comment on top reads like a module line and is none.
  // Words imports nothing, so its first import goes below the list, and not into the comment that reads like one.
  const once = ["{- Once this was", "module Notes exposing (shout)", "-}"];
  write("Words.elm", [
    ...once,
    "module Words exposing",
    "    ( shout -- loud, (very)",
    "    , Kind(..)",
    "    , whisper {- , quiet ( -}",
    "    )",
    "",
    "{- The words.",
    "import Later (one day)",
    "-}",
    ...kind("Kind"),
    ...word("shout"),
    ...word("whisper", "shout text"),
  ]);
  write("Text.elm", ["module Text exposing", "    ( Case(..) -- every case (for now), and more", "    , lower {- ) -}", "    )", ...kind("Case"), ...word("lower")]);
  write("Solo.elm", ["module Solo exposing (Flag(..), only {- ) -})", ...kind("Flag"), ...word("only")]);
  write("Note.elm", ["module Note exposing (keep {- ) -}) -- (", ...word("keep")]);
  write("One.elm", ["module One exposing (single)", ...word("single")]);
  // No import, and a doc comment that belongs to the first declaration and not to the module. Each module from
  // here on calls the function that moves, and imports it from where it goes.
  write("Doc.elm", ["module Doc exposing (said, told)", "", "", "{-| What was said.", "-}", "said : String -> String", "said text =", "    told text", ...word("told")]);
  // No import either, and the doc comment of the module below two other comments, each of which holds what opens one
  const legal = ["", "-- Licensed to no one {-| in particular", "{- All rights", "{-| reserved -}", "-}", "", "{-| The small print.", "-}"];
  write("Legal.elm", ["module Legal exposing (fine, print)", ...legal, "", "", "{-| What is fine.", "-}", "fine : String -> String", "fine text =", "    print text", ...word("print")]);
  // The module line opens a comment that goes on below it, and the first function is used by the second
  write("Stamp.elm", ["module Stamp exposing (ink, stamp) {- Licensed", "to no one", "-}", ...word("ink"), ...word("stamp", "ink text")]);
  // Two doc comments, the module's and the first declaration's, with two other comments between them
  const noted = ["-- A note.", "{- And another. -}", "{-| Documentation for kept. -}", "kept : String -> String"];
  write("Noted.elm", ["module Noted exposing (kept, sent)", "", "{-| Module documentation. -}", ...noted, "kept text =", "    sent text", ...word("sent")]);
  // A list in groups, as a package lays one out beside its docs: two names to a line
  write("Grouped.elm", ["module Grouped exposing", "    ( one, two", "    , three, four", "    )", ...word("one"), ...word("two"), ...word("three"), ...word("four")]);
  // A list with comments on lines of their own, a name that is commented out and the title of a group, and with
  // comments behind three of its names, one of which closes on the line below
  const shelved = ["    ( top -- on top", "    -- , gone", "    , middle -- in the middle", "    -- The rest", "    , bottom {- at the", "      bottom -}", "    , under", "    , floor", "    )"];
  write("Shelf.elm", ["module Shelf exposing", ...shelved, ...["top", "middle", "bottom", "under", "floor"].flatMap((name) => word(name))]);
  // A list with spaces inside its parentheses, one that closes on the line of its last name, and one with a
  // comment between a comma and the name behind it
  write("Wide.elm", ["module Wide exposing ( wide )", ...word("wide")]);
  write("Closed.elm", ["module Closed exposing", "    ( near", "    , far )", ...word("near"), ...word("far")]);
  write("Front.elm", ["module Front exposing (ahead, {- then -} behind)", ...word("ahead"), ...word("behind")]);
  // A list with its commas at the ends of the lines, a comment behind one of them and two names on one line
  const ends = ["alpha", "beta", "gamma", "delta", "epsilon", "omega"];
  write("Ends.elm", ["module Ends exposing (alpha,", "    beta, -- about beta", "    gamma,", "    delta, epsilon,", "    omega", "    )", ...ends.flatMap((name) => word(name))]);
  // A list whose commas end some lines and begin others, with a comment between a comma and the name behind it,
  // and an import that lists two of its names in the same way
  const seasons = ["spring", "summer", "autumn", "winter"];
  write("Seasons.elm", ["module Seasons exposing (spring,", "    summer", "    , -- the fall", "      autumn", "    , winter", "    )", ...seasons.flatMap((name) => word(name))]);
  write("Calendar.elm", ["module Calendar exposing (year)", "", "import Seasons exposing (spring,", "    summer", "    , winter", "    )", "", "", "year : String", "year =", '    summer (winter "x")']);
  // A string with a line that reads like an import of shout, in a file that imports nothing
  const page = ["module Gen exposing (page)", "", "", "page : String", "page =", '    """module Page exposing (view)', "import Words exposing (shout)", '"""'];
  write("Gen.elm", page);
  // Four files that take shout from Words. The first has an item with parentheses of its own in front of it,
  // and in its import of Text. The second has all of Text already, and names Words by itself as well. The third
  // gives Words another name, and the fourth imports it twice.
  write("Reader.elm", ["module Reader exposing (read)", "", "import Text exposing (Case(..), lower)", "import Words exposing (Kind(..), shout)", "", "", "read : String", "read =", '    shout (lower "x")']);
  write("Keeper.elm", ["module Keeper exposing (kept)", "", "import Text exposing (..)", "import Words exposing (shout)", "", "", "kept : ( String, Words.Kind )", "kept =", '    ( shout (lower "x"), Words.Kind )']);
  write("Aliased.elm", ["module Aliased exposing (loud)", "", "import Words as W exposing (shout)", "", "", "loud : String", "loud =", '    shout "x"']);
  write("Twice.elm", ["module Twice exposing (twice)", "", "import Words exposing (Kind(..))", "import Words exposing (shout)", "", "", "twice : ( String, Kind )", "twice =", '    ( shout "x", Kind )']);
  // A build of Main.elm compiles each module it imports
  const imports = ["Aliased", "Calendar", "Closed", "Doc", "Ends", "Front", "Keeper", "Legal", "Note", "Noted", "Reader", "Seasons", "Shelf", "Solo", "Stamp", "Text", "Twice", "Wide", "Words"].map((name) => `import ${name}\n`).join("");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", `import Browser\n${imports}`));
  const client = await connect(t, { cwd: project });
  const move = (from, name, target = "Text.elm") => {
    const line = readFileSync(at(from), "utf-8").split("\n").indexOf(`${name} text =`);
    return callTool(client, "elm_move_function", { file_path: at(from), line, character: 0, function_name: name, target_module: at(target) });
  };
  const text = (name) => readFileSync(at(name), "utf-8");
  const top = (name, lines) => assert.equal(text(name).split("\n").slice(0, lines.length).join("\n"), lines.join("\n"));
  const lists = ["- Updated source module's exposing list", "- Updated target module's exposing list"];

  // The first name of a list, then its last
  const first = await move("Words.elm", "shout");
  assert.deepEqual(first.text.split("\n").slice(3, -1), [...lists, "- Updated imports in 4 other file(s)."]);
  top("Words.elm", [...once, "module Words exposing", "    ( Kind(..)", "    , whisper {- , quiet ( -}", "    )", "", "import Text exposing (shout)", "", "{- The words."]);
  top("Text.elm", ["module Text exposing", "    ( Case(..) -- every case (for now), and more", "    , lower {- ) -}", "    , shout", "    )"]);
  // An import that exposed nothing else stays, since its file can name the module by itself
  top("Reader.elm", ["module Reader exposing (read)", "", "import Text exposing (Case(..), lower, shout)", "import Words exposing (Kind(..))", ""]);
  top("Keeper.elm", ["module Keeper exposing (kept)", "", "import Text exposing (..)", "import Words", ""]);
  top("Aliased.elm", ["module Aliased exposing (loud)", "", "import Text exposing (shout)", "import Words as W", ""]);
  top("Twice.elm", ["module Twice exposing (twice)", "", "import Text exposing (shout)", "import Words exposing (Kind(..))", "import Words", ""]);
  assert.equal(text("Gen.elm"), page.join("\n") + "\n");
  // Words calls whisper nowhere, so its import of Text stays as it is
  const last = await move("Words.elm", "whisper");
  assert.equal(last.isError, false, last.text);
  top("Words.elm", [...once, "module Words exposing", "    ( Kind(..)", "    )", "", "import Text exposing (shout)", "", "{- The words."]);
  top("Text.elm", ["module Text exposing", "    ( Case(..) -- every case (for now), and more", "    , lower {- ) -}", "    , shout", "    , whisper", "    )"]);

  // A list on one line, with the parentheses of another item in front of the name and one more in a comment.
  // The comment stays where it is in both lists: the name leaves the one in front of it, and joins the other
  // behind the last name
  const behind = await move("Solo.elm", "only", "Note.elm");
  assert.equal(behind.isError, false, behind.text);
  top("Solo.elm", ["module Solo exposing (Flag(..) {- ) -})", "", "", "type Flag"]);
  top("Note.elm", ["module Note exposing (keep, only {- ) -}) -- ("]);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });

  // A list cannot be empty, so the only name in one stays, and the answer says so
  const only = await move("One.elm", "single");
  assert.deepEqual(only.text.split("\n").slice(3, -1), [
    '- Left "single" in source module\'s exposing list, where it is the only name. A list cannot be empty, so change it yourself',
    lists[1],
    "- Updated imports in 0 other file(s).",
  ]);
  assert.equal(text("One.elm"), "module One exposing (single)\n");

  // A name that leaves a group leaves the lines of the list as they were
  const groups = (...list) => text("Grouped.elm").split("\n").slice(1, 1 + list.length);
  assert.equal((await move("Grouped.elm", "two")).isError, false);
  assert.deepEqual(groups("", "", ""), ["    ( one", "    , three, four", "    )"]);
  assert.equal((await move("Grouped.elm", "four")).isError, false);
  assert.deepEqual(groups("", "", ""), ["    ( one", "    , three", "    )"]);
  assert.equal((await move("Grouped.elm", "three")).isError, false);
  assert.deepEqual(groups("", ""), ["    ( one", "    )"]);

  // A name that has a line to itself takes the comment behind it along, and leaves the lines below as they were
  const shelf = (...list) => assert.deepEqual(text("Shelf.elm").split("\n").slice(1, 2 + list.length), ["    (" + list[0], ...list.slice(1), "    )"]);
  const rest = ["    -- , gone", "    -- The rest"];
  assert.equal((await move("Shelf.elm", "middle")).isError, false);
  shelf(" top -- on top", ...rest, "    , bottom {- at the", "      bottom -}", "    , under", "    , floor");
  // A comment that goes on below the name stays whole, and keeps the line
  assert.equal((await move("Shelf.elm", "bottom")).isError, false);
  shelf(" top -- on top", ...rest, "     {- at the", "      bottom -}", "    , under", "    , floor");
  // Behind the first name, the comments stay on their lines too, and the next name on its own
  assert.equal((await move("Shelf.elm", "top")).isError, false);
  shelf("", ...rest, "     {- at the", "      bottom -}", "      under", "    , floor");
  // A name joins a list behind its last name, and not behind the space in front of the parenthesis
  assert.equal((await move("Shelf.elm", "under", "Wide.elm")).isError, false);
  shelf("", ...rest, "     {- at the", "      bottom -}", "      floor");
  top("Wide.elm", ["module Wide exposing ( wide, under )"]);
  // The last name of a list leaves the parenthesis that closes the list on its line
  assert.equal((await move("Closed.elm", "far")).isError, false);
  top("Closed.elm", ["module Closed exposing", "    ( near", "     )", "", "", "near : String -> String"]);
  // And the first name leaves the comment in front of the next one
  assert.equal((await move("Front.elm", "ahead")).isError, false);
  top("Front.elm", ["module Front exposing ({- then -} behind)", "", "", "behind : String -> String"]);

  // Where the commas end the lines, a name takes the comma behind it along, and the comment of the name above stays
  assert.equal((await move("Ends.elm", "gamma")).isError, false);
  top("Ends.elm", ["module Ends exposing (alpha,", "    beta, -- about beta", "    delta, epsilon,", "    omega", "    )"]);
  // A name that shares its line leaves the other one on it
  assert.equal((await move("Ends.elm", "delta")).isError, false);
  top("Ends.elm", ["module Ends exposing (alpha,", "    beta, -- about beta", "    epsilon,", "    omega", "    )"]);
  // The last name has no comma behind it, so the one in front goes, from in front of a comment as well
  assert.equal((await move("Ends.elm", "omega")).isError, false);
  top("Ends.elm", ["module Ends exposing (alpha,", "    beta, -- about beta", "    epsilon", "    )"]);
  assert.equal((await move("Ends.elm", "epsilon")).isError, false);
  top("Ends.elm", ["module Ends exposing (alpha,", "    beta -- about beta", "    )"]);
  assert.equal((await move("Ends.elm", "beta")).isError, false);
  top("Ends.elm", ["module Ends exposing (alpha", "    )"]);
  // Where the comma behind begins the line below, the comma in front goes, in the module line and in an import
  assert.equal((await move("Seasons.elm", "summer")).isError, false);
  top("Seasons.elm", ["module Seasons exposing (spring", "    , -- the fall", "      autumn", "    , winter", "    )"]);
  top("Calendar.elm", ["module Calendar exposing (year)", "", "import Text exposing (summer)", "import Seasons exposing (spring", "    , winter", "    )", ""]);
  // A comment between a comma and the name behind it stays on its line, though the comma goes
  assert.equal((await move("Seasons.elm", "autumn")).isError, false);
  top("Seasons.elm", ["module Seasons exposing (spring", "     -- the fall", "    , winter", "    )"]);

  // The first import of a module goes above the doc comment of its first declaration
  assert.equal((await move("Doc.elm", "told")).isError, false);
  top("Doc.elm", ["module Doc exposing (said)", "", "import Text exposing (told)", "", "", "{-| What was said.", "-}", "said : String -> String"]);
  // And below the doc comment of the module, which is the first one that is no part of another comment
  assert.equal((await move("Legal.elm", "print")).isError, false);
  top("Legal.elm", ["module Legal exposing (fine)", ...legal, "", "import Text exposing (print)", "", "", "{-| What is fine.", "-}", "fine : String -> String"]);
  // Of two doc comments the first is the module's, whatever stands between the two
  assert.equal((await move("Noted.elm", "sent")).isError, false);
  top("Noted.elm", ["module Noted exposing (kept)", "", "{-| Module documentation. -}", "", "import Text exposing (sent)", ...noted]);
  // And below the comment that the module line opens, which an import inside it would be a part of
  assert.equal((await move("Stamp.elm", "ink")).isError, false);
  top("Stamp.elm", ["module Stamp exposing (stamp) {- Licensed", "to no one", "-}", "", "import Text exposing (ink)", ""]);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a function moves out of every import that lists it, in a file that imports its module twice", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const write = (name, lines) => writeFileSync(at(name), lines.join("\n") + "\n");
  const word = (name) => ["", "", `${name} : String -> String`, `${name} text =`, "    text"];
  const names = ["one", "two", "three", "other", "more"];
  write("Src.elm", [`module Src exposing (${names.join(", ")})`, ...names.flatMap(word)]);
  write("Dest.elm", ["module Dest exposing (kept)", ...word("kept")]);
  const user = (name, imports, body) => write(`${name}.elm`, [`module ${name} exposing (use)`, "", ...imports, "", "", "use : String", "use =", `    ${body}`]);
  // The same import twice, one of them under an alias, and two lists that hold other names as well
  user("Same", ["import Src exposing (one)", "import Src exposing (one)"], 'one "x"');
  user("Alias", ["import Src exposing (two)", "import Src as S exposing (two)"], 'two (S.other "x")');
  user("Mixed", ["import Src exposing (three, other)", "import Src exposing (more, three)"], 'three (other (more "x"))');
  const main = at("Main.elm");
  writeFileSync(main, readFileSync(main, "utf-8").replace("import Browser\n", "import Browser\nimport Same\nimport Alias\nimport Mixed\n"));
  const client = await connect(t, { cwd: project });
  const imports = (name) => readFileSync(at(`${name}.elm`), "utf-8").split("\n").slice(2, 5);
  const move = async (name) => {
    const line = readFileSync(at("Src.elm"), "utf-8").split("\n").indexOf(`${name} text =`);
    const moved = await callTool(client, "elm_move_function", { file_path: at("Src.elm"), line, character: 0, function_name: name, target_module: at("Dest.elm") });
    assert.equal(moved.isError, false, moved.text);
    assert.match(moved.text, /- Updated imports in 1 other file\(s\)\.$/m);
    assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: main }), { text: "No errors or warnings", isError: false });
  };

  await move("one");
  assert.deepEqual(imports("Same"), ["import Dest exposing (one)", "import Src", "import Src"]);
  await move("two");
  assert.deepEqual(imports("Alias"), ["import Dest exposing (two)", "import Src", "import Src as S"]);
  await move("three");
  assert.deepEqual(imports("Mixed"), ["import Dest exposing (three)", "import Src exposing (other)", "import Src exposing (more)"]);
});

test("a function moves whole, with its doc comment, and takes nothing else along", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // As elm-format lays a function out: a blank line between the bindings of a let, in front of an else and
  // between the branches of a case. The string in three quotes has a line that starts in the first column,
  // and so does a comment, which holds three quotes of its own. Two comments close the body: a branch
  // that is commented out, and a block whose second line starts in the first column.
  const describe = [
    "{-| Says how many.",
    "-}",
    "describe : Int -> String",
    "describe count =",
    "    let",
    "        one =",
    '            "one"',
    "",
    "        many =",
    '            "many"',
    "    in",
    "    if count > 1 then",
    "        many",
    '-- a note in the first column, with """ in it',
    "",
    "    else",
    "        case count of",
    "            1 ->",
    "                one",
    "",
    "            other ->",
    '                """',
    "none",
    '"""',
    "",
    "            -- 0 ->",
    '            --     "nothing" {- for now',
    "",
    "    {- Told apart from what follows",
    "by its first line alone",
    "    -}",
  ];
  // Its signature takes two lines, so the definition stands two lines below the start of the function. A block
  // comment opens behind its last token, a string that holds what opens one and a letter of two bytes. A blank
  // line and a note part its doc comment from it, as they part the one of apart.
  const keep = ["{-| Docs for keep.", "-}", "", "-- a note", "keep :", "    Int", "keep =", '    String.length "{-né"{- four letters,', "and a line in the first column", "    -}"];
  const apart = ["{-| Docs for apart.", "-}", "", "{- a note -}", "apart : Int", "apart =", "    3"];
  // What follows a function is no part of it: a comment between sections, a function with a doc comment of its
  // own, one whose name starts with a letter outside ASCII. Shapes has a doc comment and no import.
  const kinds = ["", "", "type Kind", "    = Kind", ""];
  // étés calls the three functions that move, so Shapes imports them from where they go
  const etes = ["étés : Int", "étés =", "    keep + apart + String.length (describe 2)"];
  const rest = ["", "", "-- SECTION", "", "", ...keep, "", "", ...etes, "", "", ...apart, ...kinds];
  writeFileSync(at("Shapes.elm"), ["module Shapes exposing (describe, keep, étés, apart)", "", "{-| Shapes.", "-}", "", "", ...describe, ...rest].join("\n"));
  writeFileSync(at("Told.elm"), "module Told exposing (told)\n\n\ntold : Int\ntold =\n    0\n");
  writeFileSync(at("Tail.elm"), "module Tail exposing (head, tail)\n\n\nhead : Int\nhead =\n    tail\n\n\ntail : Int\ntail =\n    2\n");
  // Neither has an import. The one doc comment of First stands right above its first function, and
  // the one of Lone apart from it, which makes it the module's. In each module second calls the
  // function that moves, which the module then imports from where it goes.
  const second = (calls) => ["", "", "second : Int", "second =", `    ${calls}`, ""];
  writeFileSync(at("First.elm"), ["module First exposing (first, second)", "", "", "{-| The first.", "-}", "first : Int", "first =", "    1", ...second("first")].join("\n"));
  writeFileSync(at("Lone.elm"), ["module Lone exposing (lone, second)", "", "{-| About Lone.", "-}", "", "", "lone : Int", "lone =", "    1", ...second("lone")].join("\n"));
  // The one doc comment of Listed stands right above its first function as well, and lists names with @docs
  const listed = ["module Listed exposing (listed, second)", "", "{-| What the module is for.", "", "@docs listed, second", "", "-}"];
  writeFileSync(at("Listed.elm"), [...listed, "listed : Int", "listed =", "    1", ...second("listed")].join("\n"));
  // The compiler reads @docs anywhere in a comment: in the middle of a line in Spoken, on the one line of
  // Brief's, indented in Indented's. Worded's names @docstrings, a word of its own.
  const spoken = ["{-| What Spoken is for. See @docs spoken, second", "-}"];
  writeFileSync(at("Spoken.elm"), ["module Spoken exposing (spoken, second)", "", "", ...spoken, "spoken : Int", "spoken =", "    1", ...second("spoken")].join("\n"));
  writeFileSync(at("Brief.elm"), ["module Brief exposing (brief, second)", "", "{-| @docs brief, second -}", "brief : Int", "brief =", "    1", ...second("brief")].join("\n"));
  const indented = ["{-| What Indented is for.", "", "    @docs indented, second", "", "-}"];
  writeFileSync(at("Indented.elm"), ["module Indented exposing (indented, second)", "", ...indented, "indented : Int", "indented =", "    1", ...second("indented")].join("\n"));
  const worded = ["{-| Its @docstrings are elsewhere.", "-}", "worded : Int", "worded =", "    1"];
  writeFileSync(at("Worded.elm"), ["module Worded exposing (worded, second)", "", ...worded, ...second("worded")].join("\n"));
  // The doc comment of beta stands apart from it, and alpha is the first thing in a module without imports
  const beta = ["", "", "{-| Doc of beta.", "-}", "", "beta : Int", "beta =", "    alpha", ""];
  writeFileSync(at("Apart.elm"), ["module Apart exposing (alpha, beta)", "", "", "alpha : Int", "alpha =", "    1", ...beta].join("\n"));
  // A comment that the last import opens, and one that the last token of a function opens. Each holds
  // a line that reads like a doc comment, above a function that has none.
  const noted = ["import Tail {- a note behind the last import", "{-| that reads like a doc comment -}", "-}"];
  const trail = ["trail : Int", "trail =", "    5 {- and one behind the last token", "{-| that reads like one too -}", "    -}"];
  const plain = ["plain : Int", "plain =", "    4"];
  const kept = ["", "", "kept : Int", "kept =", "    plain + trail", ""];
  writeFileSync(at("Trail.elm"), ["module Trail exposing (kept, plain, trail)", "", ...noted, "", "", ...trail, "", "", ...plain, ...kept].join("\n"));
  const imports = ["Apart", "Brief", "First", "Indented", "Listed", "Lone", "Shapes", "Spoken", "Tail", "Told", "Trail", "Worded"].map((name) => `import ${name}\n`).join("");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", `import Browser\n${imports}`));
  const client = await connect(t, { cwd: project });
  const move = (name, definition, from = "Shapes.elm") => {
    const line = readFileSync(at(from), "utf-8").split("\n").indexOf(definition);
    return callTool(client, "elm_move_function", { file_path: at(from), line, character: 0, function_name: name, target_module: at("Told.elm") });
  };
  const text = (name) => readFileSync(at(name), "utf-8");

  // Only a function of the file's top level moves: no type, and no binding of a let
  const untouched = sourcesOf(project);
  assert.deepEqual(await move("Kind", "type Kind"), { text: `No function found at line ${text("Shapes.elm").split("\n").indexOf("type Kind") + 1}. Expected: Kind`, isError: true });
  assert.match((await move("one", "        one =")).text, /^Safety check failed: Expected function 'one' but found 'describe' at line 12\./);
  assert.deepEqual(sourcesOf(project), untouched);

  // Each file is compared whole: two blank lines stand between what is declared, and one line end closes a file
  const told = ["module Told exposing (told, describe)", "", "", "told : Int", "told =", "    0", "", "", ...describe];
  assert.equal((await move("describe", "describe count =")).isError, false);
  assert.equal(text("Told.elm"), [...told, ""].join("\n"));
  // The import stands below the doc comment of the module, which an import above it would hand to keep
  assert.equal(text("Shapes.elm"), ["module Shapes exposing (keep, étés, apart)", "", "{-| Shapes.", "-}", "", "import Told exposing (describe)", ...rest].join("\n"));

  // The doc comment of a function is the last one above it, also behind a blank line and a note. With the
  // imports above keep, and with a function above apart.
  const section = ["", "", "-- SECTION", "", "", ...etes];
  assert.equal((await move("keep", "keep =")).isError, false);
  assert.equal(text("Told.elm"), [...told, "", "", ...keep, ""].join("\n").replace("(told, describe)", "(told, describe, keep)"));
  assert.equal(text("Shapes.elm"), ["module Shapes exposing (étés, apart)", "", "{-| Shapes.", "-}", "", "import Told exposing (describe, keep)", ...section, "", "", ...apart, ...kinds].join("\n"));
  assert.equal((await move("apart", "apart =")).isError, false);
  assert.equal(text("Told.elm"), [...told, "", "", ...keep, "", "", ...apart, ""].join("\n").replace("(told, describe)", "(told, describe, keep, apart)"));
  assert.equal(text("Shapes.elm"), ["module Shapes exposing (étés)", "", "{-| Shapes.", "-}", "", "import Told exposing (describe, keep, apart)", ...section, ...kinds].join("\n"));

  // The last function of a file leaves the blank lines above it to no one
  assert.equal((await move("tail", "tail =", "Tail.elm")).isError, false);
  assert.equal(text("Tail.elm"), "module Tail exposing (head)\n\nimport Told exposing (tail)\n\n\nhead : Int\nhead =\n    tail\n");

  // The first function of a module takes the doc comment right above it along, and leaves the module its own
  assert.equal((await move("first", "first =", "First.elm")).isError, false);
  assert.equal(text("First.elm"), ["module First exposing (second)", "", "import Told exposing (first)", ...second("first")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n\n\n{-| The first.\n-}\nfirst : Int\nfirst =\n    1\n"), text("Told.elm"));
  assert.equal((await move("lone", "lone =", "Lone.elm")).isError, false);
  assert.equal(text("Lone.elm"), ["module Lone exposing (second)", "", "{-| About Lone.", "-}", "", "import Told exposing (lone)", ...second("lone")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n    1\n\n\nlone : Int\nlone =\n    1\n"), text("Told.elm"));
  // A doc comment with @docs is the module's, wherever the first function starts
  assert.equal((await move("listed", "listed =", "Listed.elm")).isError, false);
  assert.equal(text("Listed.elm"), [...listed.with(0, "module Listed exposing (second)"), "", "import Told exposing (listed)", ...second("listed")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n    1\n\n\nlisted : Int\nlisted =\n    1\n"), text("Told.elm"));
  assert.equal((await move("spoken", "spoken =", "Spoken.elm")).isError, false);
  assert.equal(text("Spoken.elm"), ["module Spoken exposing (second)", "", "", ...spoken, "", "import Told exposing (spoken)", ...second("spoken")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n    1\n\n\nspoken : Int\nspoken =\n    1\n"), text("Told.elm"));
  assert.equal((await move("brief", "brief =", "Brief.elm")).isError, false);
  assert.equal(text("Brief.elm"), ["module Brief exposing (second)", "", "{-| @docs brief, second -}", "", "import Told exposing (brief)", ...second("brief")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n    1\n\n\nbrief : Int\nbrief =\n    1\n"), text("Told.elm"));
  assert.equal((await move("indented", "indented =", "Indented.elm")).isError, false);
  assert.equal(text("Indented.elm"), ["module Indented exposing (second)", "", ...indented, "", "import Told exposing (indented)", ...second("indented")].join("\n"));
  assert.ok(text("Told.elm").endsWith("\n    1\n\n\nindented : Int\nindented =\n    1\n"), text("Told.elm"));
  // One without it is the function's where it stands right above it
  assert.equal((await move("worded", "worded =", "Worded.elm")).isError, false);
  assert.equal(text("Worded.elm"), ["module Worded exposing (second)", "", "import Told exposing (worded)", ...second("worded")].join("\n"));
  assert.ok(text("Told.elm").endsWith(`\n    1\n\n\n${worded.join("\n")}\n`), text("Told.elm"));

  // Without its first function, the doc comment of the next one is the first thing below the module
  // line. It is no doc comment of the module for that, and the import does not part it from beta.
  assert.equal((await move("alpha", "alpha =", "Apart.elm")).isError, false);
  assert.equal(text("Apart.elm"), ["module Apart exposing (beta)", "", "import Told exposing (alpha)", ...beta].join("\n"));

  // A line that reads like a doc comment is none inside another comment, wherever that one opens
  assert.equal((await move("plain", "plain =", "Trail.elm")).isError, false);
  assert.equal(text("Trail.elm"), ["module Trail exposing (kept, trail)", "", "import Told exposing (plain)", ...noted, "", "", ...trail, ...kept].join("\n"));
  assert.ok(text("Told.elm").endsWith(`\n    1\n\n\n${plain.join("\n")}\n`), text("Told.elm"));
  // The column says nothing about which function is meant, and is left out here
  const line = text("Trail.elm").split("\n").indexOf("trail =");
  assert.equal((await callTool(client, "elm_move_function", { file_path: at("Trail.elm"), line, function_name: "trail", target_module: at("Told.elm") })).isError, false);
  assert.equal(text("Trail.elm"), ["module Trail exposing (kept)", "", "import Told exposing (plain, trail)", ...noted, ...kept].join("\n"));
  assert.ok(text("Told.elm").endsWith(`\n    4\n\n\n${trail.join("\n")}\n`), text("Told.elm"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a function stays in its file where the parser could not read the lines around it", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const write = (name, lines) => writeFileSync(at(name), lines.join("\n") + "\n");
  const number = (name, value) => ["", "", `{-| The number ${name}.`, "-}", `${name} : Int`, `${name} =`, `    ${value}`];
  // The compiler takes a case in brackets that close on the line of its last branch, as code that is laid
  // out by hand has it. The parser does not. For it the function with that case goes on to the end of the
  // file, and the two below it are none of the symbols.
  const rounded = ["", "", "rounded : Int -> List Int", "rounded number =", "    [ case number of", "       1 ->", "        2", "       _ ->", "        number]"];
  write("Laid.elm", ["module Laid exposing (one, rounded, three, two)", ...number("one", 1), ...rounded, ...number("two", 2), ...number("three", 3)]);
  // A file in the middle of an edit, with a string that is left open. The parser ends that declaration on the
  // type signature of the next one, which stays without it and without its doc comment.
  const open = ["", "", "open : String", "open =", '    "left open'];
  write("Edited.elm", ["module Edited exposing (..)", ...number("one", 1), ...open, ...number("two", 2), ...number("three", 3)]);
  // Two declarations that the symbols lack, above the first function and between two. Only a module of the
  // core library declares an operator.
  write("Kernel.elm", ["module Kernel exposing (..)", "", "", "infix right 5 (::) = one", ...number("one", 1), "", "", "infix left  6 (+)  = two", ...number("two", 2)]);
  // A type signature that has lost its definition. The parser reads it, and the symbols have no function for it.
  write("Bare.elm", ["module Bare exposing (..)", "", "", "lost : Int", ...number("one", 1)]);
  // A branch that is missing, and a module line that never closes its list. Each leaves its file without a symbol.
  write("Iffy.elm", ["module Iffy exposing (..)", "", "", "one : Int -> Int", "one number =", "    if number > 0 then", "        1", ...number("two", 2)]);
  write("Listed.elm", ["module Listed exposing (one, two", ...number("one", 1), ...number("two", 2)]);
  // One bracket that is left open, and the parser gives the file up: it has no symbol at all
  write("Half.elm", ["module Half exposing (..)", "", "", "one : Maybe Int -> Int", "one maybe =", "    case maybe of", "        Nothing -> (", ...number("two", 2)]);
  // A line of a body that starts in the first column. The function ends above it, for the parser and for the compiler.
  const cut = ["", "", "cut : Int -> Int", "cut number =", "    case number of", "        1 ->", "            2"];
  const rest = ['"left behind', "        _ ->", "            3"];
  write("Cut.elm", ["module Cut exposing (..)", ...cut, ...rest, ...number("two", 2)]);
  write("Told.elm", ["module Told exposing (told)", "", "", "told : Int", "told =", "    0"]);
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Laid\nimport Told\n"));
  const client = await connect(t, { cwd: project });
  const move = (from, name, line = `${name} =`) =>
    callTool(client, "elm_move_function", { file_path: at(from), line: text(from).split("\n").indexOf(line), function_name: name, target_module: at("Told.elm") });
  const text = (name) => readFileSync(at(name), "utf-8");
  const unread = (lines, from, name) =>
    new RegExp(`^Cannot move function: the language server could not read ${lines} of \\S*${from}\\.elm, so it cannot tell where "${name}" begins and ends\\. No file was changed\\.`);
  const unlisted = (lines, from, name) =>
    new RegExp(`^Cannot move function: the language server finds no declaration in ${lines} of \\S*${from}\\.elm, above "${name}", so it cannot tell where the function begins\\. No file was changed\\.`);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });

  // The function that the parser could not read, by its signature and by its body, and the two that it took for
  // a part of that one
  const untouched = sourcesOf(project);
  assert.match((await move("Laid.elm", "rounded", "rounded : Int -> List Int")).text, unread("lines 12 to 31", "Laid", "rounded"));
  assert.match((await move("Laid.elm", "rounded", "       1 ->")).text, unread("lines 12 to 31", "Laid", "rounded"));
  assert.match((await move("Laid.elm", "two")).text, unread("lines 12 to 31", "Laid", "two"));
  assert.match((await move("Laid.elm", "three", "three : Int")).text, unread("lines 12 to 31", "Laid", "three"));
  // The function below a declaration that the parser could not read, which can end anywhere
  assert.match((await move("Edited.elm", "two")).text, unread("lines 12 to 18", "Edited", "two"));
  // And the one below a declaration that is none of the symbols
  assert.match((await move("Kernel.elm", "one")).text, unlisted("line 4", "Kernel", "one"));
  assert.match((await move("Kernel.elm", "two")).text, unlisted("line 14", "Kernel", "two"));
  assert.match((await move("Bare.elm", "one")).text, unlisted("line 4", "Bare", "one"));
  // A file without a symbol, by a line that the parser could not read and by one above those
  assert.match((await move("Half.elm", "two")).text, unread("lines 5 to 14", "Half", "two"));
  assert.match((await move("Half.elm", "one", "one : Maybe Int -> Int")).text, unread("lines 5 to 14", "Half", "one"));
  assert.match((await move("Iffy.elm", "two")).text, unread("lines 5 to 14", "Iffy", "two"));
  assert.match((await move("Listed.elm", "two")).text, unread("lines 1 to 15", "Listed", "two"));
  assert.deepEqual(sourcesOf(project), untouched);

  // What stands above those lines moves as ever, and so does what stands below the next declaration
  const moved = (name, value) => `\n\n${number(name, value).slice(2).join("\n")}\n`;
  assert.equal((await move("Laid.elm", "one")).isError, false);
  assert.ok(text("Told.elm").endsWith(moved("one", 1)), text("Told.elm"));
  assert.equal((await move("Edited.elm", "three")).isError, false);
  assert.ok(text("Told.elm").endsWith(moved("three", 3)), text("Told.elm"));
  // Edited calls three nowhere, so it gets no import of it
  assert.equal(text("Edited.elm"), ["module Edited exposing (..)", ...number("one", 1), ...open, ...number("two", 2), ""].join("\n"));
  // A function above such lines goes as far as the parser read it, and the rest of its body stays behind
  assert.equal((await move("Cut.elm", "cut", "cut number =")).isError, false);
  assert.ok(text("Told.elm").endsWith(`\n\n${cut.slice(2).join("\n")}\n`), text("Told.elm"));
  assert.equal(text("Cut.elm"), ["module Cut exposing (..)", "", "", ...rest, ...number("two", 2), ""].join("\n"));

  // elm-format lays the case out as the parser knows it
  assert.equal((await callTool(client, "elm_format", { file_path: at("Laid.elm") })).isError, false);
  assert.equal((await move("Laid.elm", "two")).isError, false);
  assert.ok(text("Told.elm").endsWith(moved("two", 2)), text("Told.elm"));
  assert.equal((await move("Laid.elm", "rounded", "rounded number =")).isError, false);
  assert.match(text("Laid.elm"), /^module Laid exposing \(three\)\n\n\n\{-\| The number three\.\n/);
});

test("a function stays in its file where its lines hold another declaration", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const write = (name, lines) => writeFileSync(at(name), lines.join("\n") + "\n");
  const number = (name, value) => ["", "", `${name} : Int`, `${name} =`, `    ${value}`];
  // A function that is defined twice, as a copy leaves it before it has a name of its own. The language server
  // begins the second definition at the type signature of the first, over the two functions between them.
  write("Twice.elm", ["module Twice exposing (bar, baz, foo)", ...number("foo", 1), ...number("bar", 1), ...number("baz", 1), "", "", "foo =", "    2"]);
  // A type signature that an edit parted from its definition, with a function and its doc comment in between
  const helper = ["", "", "{-| Helps.", "-}", "helper : Int", "helper =", "    1"];
  write("Parted.elm", ["module Parted exposing (helper, view)", "", "", "view : Int -> Int", ...helper, "", "", "view n =", "    n + helper"]);
  // The same with a declaration of one line in between
  write("Lone.elm", ["module Lone exposing (helper, view)", "", "", "view : Int -> Int", "", "", "helper = 1", "", "", "view n =", "    n + helper"]);
  // A type signature that an edit left below its definition, and a function laid out the ordinary way
  write("Flipped.elm", ["module Flipped exposing (flipped, plain)", "", "", "flipped =", "    1", "", "", "flipped : Int", "", "", "plain : Int", "plain =", "    2"]);
  write("Told.elm", ["module Told exposing (told)", "", "", "told : Int", "told =", "    0"]);
  const client = await connect(t, { cwd: project });
  const move = (from, name, line) =>
    callTool(client, "elm_move_function", { file_path: at(from), line: readFileSync(at(from), "utf-8").split("\n").lastIndexOf(line), function_name: name, target_module: at("Told.elm") });
  const shared = (from, name, other, lines) =>
    new RegExp(
      `^Cannot move function: "${name}" shares lines of \\S*${from}\\.elm with "${other}", which the language server reads as ${lines}\\. ` +
        `A type signature there stands apart from its definition, or a name is defined twice, so it cannot tell where "${name}" begins and ends\\. No file was changed\\.`
    );

  // The second definition and the first, and a function between the two
  const untouched = sourcesOf(project);
  assert.match((await move("Twice.elm", "foo", "    2")).text, shared("Twice", "foo", "foo", "lines 4 to 6"));
  assert.match((await move("Twice.elm", "foo", "foo : Int")).text, shared("Twice", "foo", "foo", "lines 4 to 20"));
  assert.match((await move("Twice.elm", "baz", "baz =")).text, shared("Twice", "baz", "foo", "lines 4 to 20"));
  // The function whose signature stands apart, by either of its two parts, and the one in between
  assert.match((await move("Parted.elm", "view", "view : Int -> Int")).text, shared("Parted", "view", "helper", "lines 9 to 11"));
  assert.match((await move("Parted.elm", "view", "view n =")).text, shared("Parted", "view", "helper", "lines 9 to 11"));
  assert.match((await move("Parted.elm", "helper", "helper =")).text, shared("Parted", "helper", "view", "lines 4 to 15"));
  assert.match((await move("Lone.elm", "view", "view n =")).text, shared("Lone", "view", "helper", "line 7"));
  // The function whose signature stands below its definition, by either of its two parts
  const below = /^Cannot move function: the type signature of "flipped" stands below its definition, at line 8 of \S*Flipped\.elm, so the language server cannot tell where "flipped" begins and ends\. No file was changed\./;
  assert.match((await move("Flipped.elm", "flipped", "flipped =")).text, below);
  assert.match((await move("Flipped.elm", "flipped", "flipped : Int")).text, below);
  // A function laid out the ordinary way, called for on the blank line above its type signature, is not there
  const blank = { file_path: at("Flipped.elm"), line: 9, function_name: "plain", target_module: at("Told.elm") };
  assert.deepEqual(await callTool(client, "elm_move_function", blank), { text: "No function found at line 10. Expected: plain", isError: true });
  assert.deepEqual(sourcesOf(project), untouched);
});

test("a function is moved in a project that holds a link to nothing and a dot-file", async (t) => {
  const project = copyFixture(t);
  symlinkSync("someone@host.1234", join(project, "src/.#Main.elm"));
  // What macOS keeps beside Main.elm on some volumes. No module has such a name, whatever the file holds.
  const main = readFileSync(join(project, "src/Main.elm"), "utf-8");
  writeFileSync(join(project, "src/._Main.elm"), main);
  const client = await connect(t, { cwd: project });

  const moved = await moveFormatName(client, project, "Types.elm");
  assert.equal(moved.isError, false, moved.text);
  // Main.elm exposed the function from Utils and now takes it from Types
  assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /^import Types exposing \(User, defaultUser, formatName\)$/m);
  assert.match(readFileSync(join(project, "src/Types.elm"), "utf-8"), /^formatName name =$/m);
  assert.equal(readFileSync(join(project, "src/._Main.elm"), "utf-8"), main);
});

test("a function is moved in a project where a source file is a link to the real one", async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  const real = join(tempDir(t), "Main.elm");
  renameSync(main, real);
  symlinkSync(real, main);
  const client = await connect(t, { cwd: project });

  const moved = await moveFormatName(client, project, "Types.elm");
  assert.equal(moved.isError, false, moved.text);
  // The importing module is reached through its link, like any other
  assert.match(readFileSync(real, "utf-8"), /^import Types exposing \(User, defaultUser, formatName\)$/m);
});

// A file has two names when a link leads to it, and when a directory lists it a second time
for (const [name, alsoAt] of [
  ["a link to it", symlinkSync],
  ["a second name", linkSync],
]) {
  test(`a file that has ${name} is one file when a function moves`, async (t) => {
    const client = await connect(t, { cwd: tempDir(t) });
    // Main.elm lists formatName in its import of Utils, which the move writes anew in another file
    const move = async (twice, target) => {
      const project = copyFixture(t);
      alsoAt(join(project, "src", twice), join(project, "src/Second.elm"));
      const before = sourcesOf(project);
      const moved = await moveFormatName(client, project, target);
      return { moved, before, after: sourcesOf(project) };
    };
    const body = /^formatName name =\n    String\.toUpper name$/m;

    // The target under its other name is the target. Written as another file, it was put back
    // as it had been, and the function was in no file.
    const intoIt = await move("Types.elm", "Types.elm");
    assert.equal(intoIt.moved.isError, false, intoIt.moved.text);
    assert.match(intoIt.moved.text, /Updated imports in 1 other file\(s\)/);
    assert.match(intoIt.after["Types.elm"], body);
    assert.equal(intoIt.after["Second.elm"], intoIt.after["Types.elm"]);
    assert.doesNotMatch(intoIt.after["Utils.elm"], body);

    // A file that imports the function is written once
    const pastIt = await move("Main.elm", "Types.elm");
    assert.match(pastIt.moved.text, /Updated imports in 1 other file\(s\)/);
    assert.match(pastIt.after["Main.elm"], /^import Types exposing \(User, defaultUser, formatName\)$/m);
    assert.match(pastIt.after["Types.elm"], body);

    // The source under its other name is no place to move to
    const intoItself = await move("Utils.elm", "Second.elm");
    assert.equal(intoItself.moved.isError, true);
    assert.deepEqual(intoItself.after, intoItself.before);
  });
}

test("a function is moved to all of its files or to none", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  // Outside the source directories, where the language server does not look and the move does
  mkdirSync(join(project, "examples"));
  const locked = join(project, "examples/Locked.elm");
  writeFileSync(locked, "module Locked exposing (..)\n");
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);
  const move = () => moveFormatName(client, project, "Types.elm");

  chmodSync(locked, 0o000);
  const unread = await move();
  assert.equal(unread.isError, true);
  assert.ok(unread.text.startsWith(`Cannot read ${locked}, so no file was changed. `), unread.text);
  assert.deepEqual(sourcesOf(project), before);
  chmodSync(locked, 0o644);

  // Main.elm imports the function, so the move has to write it
  chmodSync(main, 0o444);
  const unwritten = await move();
  assert.equal(unwritten.isError, true);
  assert.ok(unwritten.text.startsWith(`Cannot write ${main}, so no file was changed. `), unwritten.text);
  assert.deepEqual(sourcesOf(project), before);
  chmodSync(main, 0o644);

  assert.equal((await move()).isError, false);
  assert.match(readFileSync(main, "utf-8"), /^import Types exposing \(User, defaultUser, formatName\)$/m);
});

for (const readOnly of ["src/Main.elm", "src/Utils.elm"]) {
  test(`a rename changes no file while ${readOnly} cannot be written`, { skip: asRoot }, async (t) => {
    const project = copyFixture(t);
    const client = await connect(t, { cwd: project });
    const before = sourcesOf(project);
    const rename = () => renameFormatName(client, project);

    // The rename edits both files. Whichever it would write first, the other must not be left changed.
    chmodSync(join(project, readOnly), 0o444);
    const refused = await rename();
    assert.equal(refused.isError, true);
    assert.ok(refused.text.startsWith(`Cannot write ${join(project, readOnly)}, so no file was changed. `), refused.text);
    assert.deepEqual(sourcesOf(project), before);

    chmodSync(join(project, readOnly), 0o644);
    assert.match((await rename()).text, /Applied 6 edit\(s\) in 2 file\(s\)/);
  });
}

test("a function is not moved while a file that may import it is out of reach", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  // The move looks at every Elm file under the project root, also outside the source directories.
  // This one is a link to a file in a directory that cannot be entered.
  const vault = join(tempDir(t), "vault");
  const linked = join(project, "examples/Linked.elm");
  mkdirSync(vault);
  mkdirSync(join(project, "examples"));
  writeFileSync(join(vault, "Linked.elm"), "module Linked exposing (..)\n\nimport Utils exposing (formatName)\n");
  symlinkSync(join(vault, "Linked.elm"), linked);
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);

  chmodSync(vault, 0o000);
  try {
    const moved = await moveFormatName(client, project, "Types.elm");
    assert.equal(moved.isError, true);
    assert.ok(moved.text.startsWith(`Cannot read ${linked}, so no file was changed. `), moved.text);
  } finally {
    chmodSync(vault, 0o755);
  }
  assert.deepEqual(sourcesOf(project), before);
});

test("a file is moved together with its edits or not at all", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const src = join(project, "src");
  const before = sourcesOf(project);

  // The Elm files can be written. The directory takes no new entry and gives none up.
  chmodSync(src, 0o555);
  try {
    const renamed = await callTool(client, "elm_rename_file", { file_path: join(src, "Utils.elm"), new_name: "Helpers.elm" });
    assert.equal(renamed.isError, true);
    assert.ok(renamed.text.startsWith(`Cannot rename file: nothing can be changed in ${src}, so no file was changed. `), renamed.text);
    const moved = await callTool(client, "elm_move_file", { file_path: join(src, "Utils.elm"), target_path: "src/Deep/Down/Utils.elm" });
    assert.ok(moved.text.startsWith(`Cannot move file: nothing can be changed in ${src}, so no file was changed. `), moved.text);
  } finally {
    chmodSync(src, 0o755);
  }
  assert.deepEqual(sourcesOf(project), before);
});

test("a refactoring reaches a source directory outside the project root", async (t) => {
  // A repository of several applications, which share a directory of modules
  const project = copyFixture(t, "app");
  const shared = join(dirname(project), "shared");
  addSourceDirectory(project, "../shared");
  mkdirSync(shared);
  const consumer = join(shared, "Consumer.elm");
  const text = "module Consumer exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(consumer, text);
  const client = await connect(t, { cwd: project });
  const rename = (from, to) => renameFormatName(client, project, from, to);

  const renamed = await rename("formatName", "shout");
  assert.match(renamed.text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.equal(readFileSync(consumer, "utf-8"), text.replaceAll("formatName", "shout"));
  // The file has one name in the index, so a second rename finds each use once
  assert.match((await rename("shout", "formatName")).text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.equal(readFileSync(consumer, "utf-8"), text);

  // A function that moves to another module is imported from there in the shared directory too
  const moved = await moveFormatName(client, project, "Types.elm");
  assert.match(moved.text, /Updated imports in 2 other file\(s\)\./);
  assert.match(readFileSync(consumer, "utf-8"), /^import Types exposing \(formatName\)$/m);
});

test("a link to nothing and a dot-file among the source files are passed over", async (t) => {
  const project = copyFixture(t);
  const types = join(project, "src/Types.elm");
  const client = await connect(t, { cwd: project });
  assert.match((await callTool(client, "elm_symbols", { file_path: types })).text, /^Found 4 symbols/);

  // Emacs keeps such a link beside every buffer with unsaved changes
  symlinkSync("someone@host.1234", join(project, "src/.#Types.elm"));
  // A link to a module that is still to be generated
  symlinkSync("../generated/Later.elm", join(project, "src/Later.elm"));
  // macOS keeps such a file beside Types.elm on a volume without extended attributes. It is no
  // text, and no module either: a module's name starts with a letter.
  writeFileSync(join(project, "src/._Types.elm"), Buffer.from([0x00, 0x05, 0x16, 0x07, 0xff, 0xfe]));
  // The same goes for what lies in a directory of such a name
  mkdirSync(join(project, "src/.cache"));
  writeFileSync(join(project, "src/.cache/Old.elm"), Buffer.from([0xff, 0xfe]));

  assert.match((await callTool(client, "elm_symbols", { file_path: types })).text, /^Found 4 symbols/);
  // A server that starts with the link in place gets by as well
  const second = await connect(t, { cwd: project });
  assert.match((await callTool(second, "elm_symbols", { file_path: types })).text, /^Found 4 symbols/);
});

test("--elm-projects-only exits quietly outside an Elm project", async (t) => {
  const { code, stdout } = await runNode(SERVER, ["--elm-projects-only"], { cwd: tempDir(t) });
  assert.equal(code, 0);
  assert.equal(stdout, "");
});

test("--elm-projects-only with --http says why no server started", async (t) => {
  // Nobody is listening afterwards, and whoever typed the command needs to know
  const cwd = tempDir(t);
  assert.deepEqual(await runNode(SERVER, ["--elm-projects-only", "--http"], { cwd }), {
    code: 1,
    stdout: "",
    stderr: `No server started: --elm-projects-only was given, and neither ${cwd} nor a direct child of it holds an elm.json.\n`,
  });
});

test("--elm-projects-only serves a project and a monorepo that holds one", async (t) => {
  const project = copyFixture(t);
  const inProject = await connect(t, { args: ["--elm-projects-only"], cwd: project });
  assert.equal((await inProject.listTools()).tools.length, 7);

  // elm.json one level down, as in repo/client/elm.json
  const monorepo = dirname(copyFixture(t, "client"));
  const inMonorepo = await connect(t, { args: ["--elm-projects-only"], cwd: monorepo });
  assert.equal((await inMonorepo.listTools()).tools.length, 7);
});

test("every tool names the file whose project its call belongs to", () => {
  // A call waits its turn among the calls for its project, which is found from one of these arguments
  for (const tool of tools) {
    assert.ok(PATH_ARGUMENTS.some((name) => name in tool.input), `${tool.name} takes none of ${PATH_ARGUMENTS.join(", ")}`);
  }
});

test("exposes 7 minimal tools within context budget, enforces read-only elm_query, supports auto-locate, and handles help", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const listed = await client.listTools();
  const json = JSON.stringify(listed);

  assert.deepEqual(
    listed.tools.map((tool) => tool.name),
    ["elm_rename", "elm_move_function", "elm_add_variant", "elm_remove_variant", "elm_remove_field", "elm_query", "elm_edit"]
  );
  const instructions = client.getInstructions() || "";
  const totalBytes = Buffer.byteLength(json, "utf-8") + Buffer.byteLength(instructions, "utf-8");
  assert.ok(totalBytes <= 2900, `tools/list + instructions too large: ${totalBytes} bytes`);
  assert.doesNotMatch(json, /\$schema|additionalProperties|taskSupport/);
  assert.equal(listed.tools[0].annotations, undefined);
  assert.deepEqual(listed.tools[5].annotations, { readOnlyHint: true, destructiveHint: false, openWorldHint: true });
  assert.doesNotMatch(listed.tools[5].description, /dry_run/);
  assert.deepEqual(listed.tools[6].annotations, { destructiveHint: false });

  // Read-only elm_query refuses write actions and directs callers to elm_edit
  const writeOnQuery = await callTool(client, "elm_query", { action: "format", file: join(project, "src/Types.elm") });
  assert.equal(writeOnQuery.isError, true);
  assert.match(writeOnQuery.text, /call elm_edit/);
  const erdOnEdit = await callTool(client, "elm_edit", { action: "erd", file: join(project, "src/Types.elm"), type: "User" });
  assert.equal(erdOnEdit.isError, false, erdOnEdit.text);

  const helpAll = await callTool(client, "elm_query", { action: "help" });
  assert.equal(helpAll.isError, false);
  assert.match(helpAll.text, /AddCodeWithImports/);
  const helpOne = await callTool(client, "elm_query", { action: "help", params: { action: "add_variant" } });
  assert.equal(helpOne.isError, false);
  assert.ok(helpOne.text.length < helpAll.text.length);

  // Canonical short params and flat arguments both work on elm_query
  const types = join(project, "src/Types.elm");
  const syms = await callTool(client, "elm_query", { action: "symbols", params: { file: types } });
  assert.equal(syms.isError, false);
  assert.match(syms.text, /Found 4 symbols/);
  const flat = await callTool(client, "elm_query", { action: "symbols", file: types });
  assert.deepEqual(flat, syms);

  // Direct elm_rename auto-finds declaration without line or char and reports leftover receipt
  const utils = join(project, "src/Utils.elm");
  const renamed = await callTool(client, "elm_rename", { file: utils, old_name: "helper", new_name: "assist" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(renamed.text, /All Elm references updated/);
  assert.match(renamed.text, /Remaining "helper" in Elm files: 0\./);
  assert.match(readFileSync(utils, "utf-8"), /^assist name =$/m);

  // Direct elm_rename disambiguates duplicate record fields using `type` without line/char
  const recs = join(project, "src/TwoRecords.elm");
  writeFileSync(
    recs,
    "module TwoRecords exposing (..)\n\ntype alias First =\n    { count : Int }\n\ntype alias Second =\n    { count : String }\n\n-- count in comment\nreadFirst : First -> Int\nreadFirst f =\n    f.count\n"
  );
  const ambigField = await callTool(client, "elm_rename", { file: recs, old_name: "count", new_name: "total", kind: "field" });
  assert.equal(ambigField.isError, true);
  assert.match(ambigField.text, /Pass type \("First" or "Second"\)/);
  const disambigField = await callTool(client, "elm_rename", {
    file: recs,
    old_name: "count",
    new_name: "total",
    kind: "field",
    type: "First",
  });
  assert.equal(disambigField.isError, false, disambigField.text);
  assert.match(disambigField.text, /Untouched "count" in Elm files: \d+ unrelated symbol\(s\) in other scopes \(intentionally kept\); 1 comment\(s\) \(intentionally kept\)/);
  assert.doesNotMatch(disambigField.text, /src\/TwoRecords\.elm:7/);
  assert.match(readFileSync(recs, "utf-8"), /\{ total : Int \}/);
  assert.match(readFileSync(recs, "utf-8"), /\{ count : String \}/);

  // Direct elm_rename without kind auto-detects type, variant, field, and function via Rust elm.rename
  const autoAll = join(project, "src/AutoAll.elm");
  writeFileSync(autoAll, "module AutoAll exposing (..)\n\ntype Color = Red | Blue\n\ntype alias Boxed = { weight : Int }\n");
  assert.equal((await callTool(client, "elm_rename", { file: autoAll, old_name: "Color", new_name: "Hue" })).isError, false);
  assert.equal((await callTool(client, "elm_rename", { file: autoAll, old_name: "Red", new_name: "Crimson" })).isError, false);
  assert.equal((await callTool(client, "elm_rename", { file: autoAll, old_name: "weight", new_name: "mass" })).isError, false);
  assert.match(readFileSync(autoAll, "utf-8"), /type Hue = Crimson \| Blue/);
  assert.match(readFileSync(autoAll, "utf-8"), /\{ mass : Int \}/);

  // Direct elm_rename auto-finds type even when line: 0, char: 7 points at `module SameName`
  const same = join(project, "src/SameName.elm");
  writeFileSync(same, 'module SameName exposing (SameName)\n\n-- type SameName = Fake\n\ntype alias SameName =\n    { count : Int }\n');
  const renamedType = await callTool(client, "elm_rename", {
    file: same,
    line: 0,
    char: 7,
    old_name: "SameName",
    new_name: "SameNameNew",
    kind: "type",
  });
  assert.equal(renamedType.isError, false, renamedType.text);
  assert.match(readFileSync(same, "utf-8"), /^type alias SameNameNew =$/m);

  // Direct elm_add_variant treats empty branches: [] as default Debug.todo branches
  const statusFile = join(project, "src/TestRemoveVariant.elm");
  const added = await callTool(client, "elm_add_variant", { file: statusFile, type: "Status", variant: "Archived", branches: [] });
  assert.equal(added.isError, false, added.text);
  assert.match(readFileSync(statusFile, "utf-8"), /Archived/);

  // Direct elm_rename reports ambiguity cleanly when a name declares both a type and a variant
  const ambig = join(project, "src/Ambig.elm");
  writeFileSync(ambig, "module Ambig exposing (Box(..))\n\ntype Box = Box Int\n");
  const ambigErr = await callTool(client, "elm_rename", { file: ambig, old_name: "Box", new_name: "Crate" });
  assert.equal(ambigErr.isError, true);
  assert.match(ambigErr.text, /Multiple declarations of 'Box'/);
  // Passing kind disambiguates without needing line/char
  const disambig = await callTool(client, "elm_rename", { file: ambig, old_name: "Box", new_name: "Crate", kind: "type" });
  assert.equal(disambig.isError, false, disambig.text);
  assert.match(readFileSync(ambig, "utf-8"), /^type Crate = Box Int$/m);

  // Direct elm_remove_variant handles multi-line `type\n    Name` declarations
  const multiline = join(project, "src/MultilineType.elm");
  writeFileSync(multiline, "module MultilineType exposing (Kind(..))\n\ntype\n    Kind\n    = Alpha\n    | Beta\n");
  const removedMulti = await callTool(client, "elm_remove_variant", { file: multiline, name: "Alpha" });
  assert.equal(removedMulti.isError, false, removedMulti.text);
  assert.doesNotMatch(readFileSync(multiline, "utf-8"), /Alpha/);

  // Direct elm_remove_variant and elm_move_function auto-find without line/char
  const removed = await callTool(client, "elm_remove_variant", { file: statusFile, name: "Active" });
  assert.equal(removed.isError, false, removed.text);
  assert.match(removed.text, /Variant and matching\/redundant branches removed/);

  const target = join(project, "src/MovedTarget.elm");
  writeFileSync(target, "module MovedTarget exposing (..)\n");
  const moved = await callTool(client, "elm_move_function", { file: utils, name: "greet", target });
  assert.equal(moved.isError, false, moved.text);
  assert.match(readFileSync(target, "utf-8"), /^greet user =$/m);
});

test("--read-only exposes only read-only elm_query and blocks write tools", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { args: ["--read-only"], cwd: project });

  const { tools: listed } = await client.listTools();
  assert.equal(listed.length, 1);
  assert.equal(listed[0].name, "elm_query");
  assert.deepEqual(listed[0].annotations, { readOnlyHint: true, destructiveHint: false, openWorldHint: true });
  assert.match(listed[0].description, /dry_run:true/);

  const directRename = await callTool(client, "elm_rename", {
    file: join(project, "src/Utils.elm"),
    old_name: "helper",
    new_name: "assist",
  });
  assert.equal(directRename.isError, true);
  assert.match(directRename.text, /disabled in --read-only mode/);

  const editInReadOnly = await callTool(client, "elm_edit", {
    action: "format",
    file: join(project, "src/Utils.elm"),
  });
  assert.equal(editInReadOnly.isError, true);
  assert.match(editInReadOnly.text, /disabled in --read-only mode/);

  // A write action is refused before its arguments are checked
  const shortRename = await callTool(client, "elm_query", { action: "rename_function", params: { file: join(project, "src/Utils.elm") } });
  assert.equal(shortRename.isError, true);
  assert.match(shortRename.text, /disabled in --read-only mode/);

  // Read-only dry_run still works
  const preview = await callTool(client, "elm_query", {
    action: "add_variant",
    params: { file: join(project, "src/TestRemoveVariant.elm"), type: "Status", variant: "Pending", dry_run: true },
  });
  assert.equal(preview.isError, false, preview.text);

  // Direct legacy tool names: read-only tools still work, write tools stay blocked
  const directSymbols = await client.callTool({ name: "elm_symbols", arguments: { file_path: join(project, "src/Types.elm") } });
  assert.equal(directSymbols.isError ?? false, false);
  assert.match(directSymbols.content[0].text, /Found 4 symbols/);

  const directPrepRemoveField = await client.callTool({
    name: "elm_prepare_remove_field",
    arguments: { file_path: join(project, "src/Types.elm"), field_name: "name", type_name: "User" },
  });
  assert.equal(directPrepRemoveField.isError ?? false, false, directPrepRemoveField.content[0].text);
  assert.match(directPrepRemoveField.content[0].text, /\*\*Field:\*\* name/);

  for (const writeTool of ["elm_format", "elm_rename_field", "elm_rename_function", "elm_apply_code_action", "elm_rename_file", "elm_generate_erd"]) {
    const blocked = await client.callTool({ name: writeTool, arguments: { file_path: join(project, "src/Types.elm") } });
    assert.equal(blocked.isError, true, `${writeTool} should be blocked in --read-only`);
    assert.match(blocked.content[0].text, /disabled in --read-only mode/);
  }
});

test("all 22 legacy elm_* tools remain callable by name without expanding tools/list", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const types = join(project, "src/Types.elm");
  const utils = join(project, "src/Utils.elm");
  const main = join(project, "src/Main.elm");
  const variants = join(project, "src/TestRemoveVariant.elm");

  // tools/list stays at the 7 minimal tools
  const { tools: listed } = await client.listTools();
  assert.equal(listed.length, 7);

  const raw = async (name, args) => {
    const res = await client.callTool({ name, arguments: args });
    return { text: res.content?.[0]?.text ?? "", isError: res.isError === true };
  };

  // Read-only legacy tools called directly by name
  assert.equal((await raw("elm_symbols", { file_path: types })).isError, false);
  assert.match((await raw("elm_definition", { file_path: main, line: 30, character: 13 })).text, /Types\.elm:12:0/);
  assert.match((await raw("elm_references", { file_path: utils, line: 6, character: 0 })).text, /Found \d+ references/);
  assert.equal((await raw("elm_diagnostics", { file_path: main })).isError, false);
  assert.equal(
    (await raw("elm_code_actions", { file_path: main, start_line: 0, start_char: 0, end_line: 0, end_char: 0 })).isError,
    false
  );
  assert.equal((await raw("elm_prepare_add_variant", { file_path: variants, type_name: "Status", new_variant_name: "Paused" })).isError, false);
  assert.equal((await raw("elm_prepare_remove_variant", { file_path: variants, variant_name: "Active" })).isError, false);
  assert.equal((await raw("elm_prepare_remove_field", { file_path: types, field_name: "name", type_name: "User" })).isError, false);
  assert.equal((await raw("elm_notify_file_changed", { old_path: utils, new_path: utils })).isError, false);

  // Write legacy tools called directly by name (including 0.3.69 canonical params like type_name & omitted line/char)
  const renamedField = await raw("elm_rename_field", {
    file_path: types,
    old_name: "name",
    newName: "fullName",
    type_name: "User",
  });
  assert.equal(renamedField.isError, false, renamedField.text);
  assert.match(renamedField.text, /Renamed field "name" to "fullName"/);

  const renamedFn = await raw("elm_rename_function", { file_path: utils, old_name: "helper", newName: "assist" });
  assert.equal(renamedFn.isError, false, renamedFn.text);

  const renamedType = await raw("elm_rename_type", { file_path: types, old_name: "Guest", newName: "Visitor" });
  assert.equal(renamedType.isError, false, renamedType.text);

  const renamedVariant = await raw("elm_rename_variant", { file_path: variants, old_name: "Inactive", newName: "Disabled" });
  assert.equal(renamedVariant.isError, false, renamedVariant.text);

  assert.equal((await raw("elm_format", { file_path: types })).isError, false);
  assert.equal((await raw("elm_generate_erd", { file_path: types, type_name: "User" })).isError, false);

  // apply_code_action, rename_file, and move_file are routed directly by name (not rejected as "not found")
  const applyRes = await raw("elm_apply_code_action", {
    file_path: main,
    start_line: 0,
    start_char: 0,
    end_line: 0,
    end_char: 0,
    action_title: "NoSuchAction",
  });
  assert.doesNotMatch(applyRes.text, /Tool elm_apply_code_action not found/);

  const renamedFile = await raw("elm_rename_file", { file_path: utils, new_name: "Helpers.elm" });
  assert.equal(renamedFile.isError, false, renamedFile.text);

  const movedFile = await raw("elm_move_file", { file_path: join(project, "src/Helpers.elm"), target_path: "src/Sub/Helpers.elm" });
  assert.equal(movedFile.isError, false, movedFile.text);
});

test("a request that cannot be carried out is a tool error", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });

  const stray = join(tempDir(t), "Stray.elm");
  writeFileSync(stray, "module Stray exposing (x)\n");
  const outsideAnyProject = await callTool(client, "elm_definition", { file_path: stray, line: 0, character: 0 });
  assert.deepEqual(outsideAnyProject, { text: `No elm.json found in the parent directories of ${stray}`, isError: true });

  const missing = join(project, "src/Missing.elm");
  for (const tool of ["elm_symbols", "elm_diagnostics"]) {
    assert.deepEqual(await callTool(client, tool, { file_path: missing }), {
      text: `Cannot read ${missing}: it does not exist`,
      isError: true,
    });
  }
  assert.deepEqual(await callTool(client, "elm_symbols", { file_path: join(project, "src") }), {
    text: `Cannot read ${join(project, "src")}: it is not a file`,
    isError: true,
  });

  // Utils.elm line 16 defines `helper`, so the expected name does not match
  const staleName = await callTool(client, "elm_rename_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 16,
    character: 0,
    old_name: "greet",
    newName: "welcome",
  });
  assert.equal(staleName.isError, true);
  assert.match(staleName.text, /Safety check failed: Expected function 'greet' but found 'helper'/);

  // The language server is told of a move to a place where no file is
  const nowhere = await callTool(client, "elm_notify_file_changed", { old_path: stray, new_path: join(project, "src/Nowhere.elm") });
  assert.equal(nowhere.isError, true);
  assert.match(nowhere.text, /^Error: No such file or directory/);
});

test("invalid arguments, unknown actions, and unknown tool names return tool errors", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const types = join(project, "src/Types.elm");

  const missingNew = await callTool(client, "elm", { action: "rename", params: { file: types, line: 0, char: 0, old_name: "x", kind: "function" } });
  assert.equal(missingNew.isError, true);
  assert.match(missingNew.text, /Invalid arguments for elm_rename_function/);

  const badLine = await callTool(client, "elm", { action: "definition", params: { file: types, line: 1.5, char: 0 } });
  assert.equal(badLine.isError, true);
  assert.match(badLine.text, /Invalid input: expected int, received number/);

  const noArgs = await callTool(client, "elm", undefined);
  assert.equal(noArgs.isError, true);
  assert.match(noArgs.text, /Arguments must be an object/);

  const badAction = await callTool(client, "elm", { action: "nope", params: { file: types } });
  assert.equal(badAction.isError, true);
  assert.match(badAction.text, /Unknown action "nope"/);

  const badTool = await client.callTool({ name: "elm_nope", arguments: {} });
  assert.equal(badTool.isError, true);
  assert.match(badTool.content[0].text, /Tool elm_nope not found/);

  // Extra params are ignored cleanly
  const symbols = await callTool(client, "elm", { action: "symbols", params: { file: types, extra: 1 } });
  assert.deepEqual(symbols, await callTool(client, "elm", { action: "symbols", params: { file: types } }));
});

test("a module stays in the index while its file is there, whatever the server is told about a move", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const main = join(project, "src/Main.elm");
  const rename = (from, to) => renameFormatName(client, project, from, to);
  await callTool(client, "elm_symbols", { file_path: main });

  // A copy under another module name, announced as a move. Main.elm is where it was, and as old as
  // it was, so nothing but the index itself can tell the language server that it still counts.
  const copy = join(project, "src/Copy.elm");
  writeFileSync(copy, readFileSync(main, "utf-8").replace("module Main exposing", "module Copy exposing"));
  assert.equal((await callTool(client, "elm_notify_file_changed", { old_path: main, new_path: copy })).isError, false);
  assert.match((await rename("formatName", "shout")).text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.match(readFileSync(main, "utf-8"), /^import Utils exposing \(shout, greet\)$/m);
  assert.match(readFileSync(copy, "utf-8"), /^import Utils exposing \(shout, greet\)$/m);

  // A move that did not happen is an error, and takes nothing out of the index either
  const types = join(project, "src/Types.elm");
  const nowhere = await callTool(client, "elm_notify_file_changed", { old_path: types, new_path: join(project, "src/Nowhere.elm") });
  assert.equal(nowhere.isError, true);
  const users = await callTool(client, "elm_references", { file_path: types, line: 3, character: 11 });
  assert.match(users.text, /src\/Types\.elm/);
});

test("a rename away from any symbol reports the server's reason", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });

  // Line 3 of Utils.elm is blank
  const blankLine = await callTool(client, "elm_rename_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 3,
    character: 0,
    old_name: "helper",
    newName: "assist",
  });
  assert.equal(blankLine.isError, true);
  assert.match(blankLine.text, /Position is not on a function/);
});

test("an empty answer is a result, not an error", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });

  // Line 1 of Main.elm is blank
  const nothingThere = await callTool(client, "elm_definition", {
    file_path: join(project, "src/Main.elm"),
    line: 1,
    character: 0,
  });
  assert.deepEqual(nothingThere, { text: "No definition found", isError: false });
});

test("local bindings support definition, references, and guarded rename", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Locals.elm");
  writeFileSync(
    file,
    [
      "module Locals exposing (compute)",
      "",
      "import Utils exposing (helper)",
      "",
      "compute : { by : Int } -> Int -> Int",
      "compute { by } helper =",
      "    let",
      "        step : Int -> Int",
      "        step n =",
      "            n + helper + by",
      "    in",
      "    step helper",
      "",
    ].join("\n")
  );
  const client = await connect(t, { cwd: project });

  // Definition on local `helper` at line 9 jumps to parameter at line 5 (1-indexed line 6), not Utils.helper
  const def = await callTool(client, "elm_definition", { file_path: file, line: 9, character: 16 });
  assert.equal(def.isError, false, def.text);
  assert.match(def.text, /Locals\.elm:6:/);

  // References from use of `helper` returns binder + 2 uses
  const refs = await callTool(client, "elm_references", { file_path: file, line: 9, character: 16 });
  assert.equal(refs.isError, false, refs.text);
  assert.match(refs.text, /Found 3 references/);

  // Direct elm_rename with line/char renames `step` (including type annotation)
  const renamed = await callTool(client, "elm_rename", { file, line: 11, char: 5, old_name: "step", new_name: "advance" });
  assert.equal(renamed.isError, false, renamed.text);
  const after = readFileSync(file, "utf-8");
  assert.match(after, /advance : Int -> Int/);
  assert.match(after, /advance n =/);
  assert.match(after, /advance helper/);

  // Record pattern field `{ by }` is refused
  const recErr = await callTool(client, "elm_rename", { file, line: 5, char: 10, old_name: "by", new_name: "factor" });
  assert.equal(recErr.isError, true);
  assert.match(recErr.text, /field of a record pattern/);

  // Shadowing an in-scope name is refused
  const shadowErr = await callTool(client, "elm_rename", { file, line: 11, char: 5, old_name: "advance", new_name: "helper" });
  assert.equal(shadowErr.isError, true);
  assert.match(shadowErr.text, /bound already/);
});

test("code_actions only offer missing imports and working Expose edits", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Actions.elm");
  writeFileSync(
    file,
    [
      "module Actions exposing (main)",
      "",
      "import Types exposing (User)",
      "",
      "main : User -> String",
      "main user =",
      "    greet user ++ String.fromInt (identity 1)",
      "",
      "hidden : Int",
      "hidden =",
      "    1",
      "",
    ].join("\n")
  );
  const client = await connect(t, { cwd: project });

  // Missing `greet` offers Import from Utils
  const missing = await callTool(client, "elm_code_actions", { file_path: file, start_line: 6, start_char: 5, end_line: 6, end_char: 5 });
  assert.equal(missing.isError, false, missing.text);
  assert.match(missing.text, /Import greet from Utils/);

  // Core default `identity` and local param `user` offer no import actions
  const core = await callTool(client, "elm_code_actions", { file_path: file, start_line: 6, start_char: 35, end_line: 6, end_char: 35 });
  assert.match(core.text, /No code actions available/);
  const param = await callTool(client, "elm_code_actions", { file_path: file, start_line: 6, start_char: 11, end_line: 6, end_char: 11 });
  assert.match(param.text, /No code actions available/);

  // Unexposed `hidden` offers `Expose hidden` and applying it edits the module exposing list
  const expose = await callTool(client, "elm_apply_code_action", {
    file_path: file,
    start_line: 9,
    start_char: 1,
    end_line: 9,
    end_char: 1,
    action_title: "Expose hidden",
  });
  assert.equal(expose.isError, false, expose.text);
  assert.match(readFileSync(file, "utf-8"), /^module Actions exposing \(main, hidden\)$/m);
});
