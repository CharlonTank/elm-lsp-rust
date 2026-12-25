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
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from "fs";
import { basename, dirname, join } from "path";
import { once } from "node:events";
import { request } from "node:http";
import { setTimeout as sleep } from "node:timers/promises";
import { LATEST_PROTOCOL_VERSION } from "@modelcontextprotocol/sdk/types.js";
import { LISTED, PATH_ARGUMENTS, dispatchers, tools } from "../mcp-wrapper/tools.mjs";
import {
  callTool,
  connect,
  connectOverHttp,
  copyFixture,
  installLanguageServerStandIn,
  installLocalTool,
  installTool,
  runNode,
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

test("the server works from a directory that is not an Elm project", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: tempDir(t) });

  const symbols = await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") });
  assert.equal(symbols.isError, false);
  assert.match(symbols.text, /defaultUser \(Function\) at line 11/);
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
    const rename = await callTool(client, "elm_rename_function", {
      file_path: utils,
      line: 6,
      character: 0,
      old_name: "formatName",
      newName: "shout",
    });
    assert.equal(rename.isError, false, rename.text);
    assert.match(rename.text, /Applied 6 edit\(s\) in 2 file\(s\)/);
    assert.match(readFileSync(utils, "utf-8"), /^shout name =$/m);
    assert.match(readFileSync(join(project, "src/Main.elm"), "utf-8"), /shout model\.user\.name/);
    // A second refactoring works on what the first one wrote
    const back = await callTool(client, "elm_rename_function", {
      file_path: utils,
      line: 6,
      character: 0,
      old_name: "shout",
      newName: "formatName",
    });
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
    { id: 2, method: "tools/call", params: { name: "elm_rename_function", arguments: rename } },
    { id: 3, method: "tools/call", params: { name: "elm_symbols", arguments: { file_path: utils } } },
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
      { jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "elm_rename_function", arguments: rename } },
      { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "elm_symbols", arguments: { file_path: utils } } },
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
  // A compiler that records each run and finds nothing wrong
  const recordingCompiler = `echo run >> "${runs}"`;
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

  const renamed = await callTool(client, "elm_rename_function", { file_path: at("Utils.elm"), line: 6, character: 0, old_name: "formatName", newName: "shout" });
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
  const client = await connect(t, { cwd: project });

  // greet : User -> String, and User comes from an import of Utils
  const moved = await callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 11,
    character: 0,
    function_name: "greet",
    target_module: target,
  });
  assert.equal(moved.isError, false, moved.text);
  // greet calls helper, which stays in Utils. Utils calls greet no more and imports nothing that
  // leads to Target, so Target imports helper from there and Utils does not import Target.
  assert.match(readFileSync(target, "utf-8"), /^import Types exposing \(User\)\nimport Utils exposing \(helper\)$/m);
  assert.doesNotMatch(readFileSync(join(project, "src/Utils.elm"), "utf-8"), /^import Target/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: join(project, "src/Main.elm") }), { text: "No errors or warnings", isError: false });
});

test("a moved function's uses by a qualified name and through exposing everything follow it", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Uses names greet after Utils and after an alias of it, Everything takes all of Utils, and
  // Target calls greet both ways
  writeFileSync(at("Uses.elm"), ["module Uses exposing (both)", "", "import Types", "import Utils", "import Utils as U", "", "", "both : String", "both =", "    Utils.greet Types.defaultUser ++ U.greet Types.defaultUser", ""].join("\n"));
  writeFileSync(at("Everything.elm"), ["module Everything exposing (bare)", "", "import Types exposing (defaultUser)", "import Utils exposing (..)", "", "", "bare : String", "bare =", "    greet defaultUser", ""].join("\n"));
  writeFileSync(at("Target.elm"), ["module Target exposing (..)", "", "import Types exposing (defaultUser)", "import Utils exposing (greet)", "", "", "shout : String", "shout =", "    String.toUpper (Utils.greet defaultUser) ++ greet defaultUser", ""].join("\n"));
  const client = await connect(t, { cwd: project });

  const moved = await callTool(client, "elm_move_function", { file_path: at("Utils.elm"), line: 11, function_name: "greet", target_module: at("Target.elm") });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /^- Updated imports in 3 other file\(s\)\.$/m);
  const text = (name) => readFileSync(at(name), "utf-8");
  assert.match(text("Uses.elm"), /^import Target\nimport Types\nimport Utils\nimport Utils as U$/m);
  assert.match(text("Uses.elm"), /^    Target\.greet Types\.defaultUser \+\+ Target\.greet Types\.defaultUser$/m);
  assert.match(text("Everything.elm"), /^import Target exposing \(greet\)$/m);
  assert.match(text("Main.elm"), /^import Target exposing \(greet\)$/m);
  // The target's own uses go without a qualifier, and its import of Utils takes what greet needs instead
  assert.match(text("Target.elm"), /^    String\.toUpper \(greet defaultUser\) \+\+ greet defaultUser$/m);
  assert.match(text("Target.elm"), /^import Utils exposing \(helper\)$/m);
  for (const name of ["Uses.elm", "Everything.elm", "Target.elm", "Main.elm"]) {
    assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at(name) }), { text: "No errors or warnings", isError: false }, name);
  }
});

test("a moved function's imports keep their aliases and get the names it takes from them", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const shapes = ["module Shapes exposing (Shape(..), area)", "", "", "type Shape", "    = Circle Float", "    | Square Float", "", "", "area : Shape -> Float", "area shape =", "    case shape of", "        Circle r ->", "            r * r", "", "        Square s ->", "            s * s", ""];
  writeFileSync(at("Shapes.elm"), shapes.join("\n"));
  // Of the imports, Html gives names by a list, Html.Attributes by an alias and Shapes all it has.
  // Size and label are the source's own, text_ and name are bound in the function, and String and
  // Debug are imported by every module.
  const source = [
    "module Source exposing (describe)",
    "",
    "import Html exposing (Html, div, text)",
    "import Html.Attributes as Attr",
    "import Shapes exposing (..)",
    "import Types exposing (User)",
    "",
    "",
    "type Size",
    "    = Small",
    "    | Big",
    "",
    "",
    "label : String -> String",
    "label s =",
    "    s",
    "",
    "",
    "describe : User -> Shape -> Size -> Html msg",
    "describe user shape size =",
    "    let",
    "        text_ =",
    "            label user.name",
    "",
    "        { name } =",
    "            user",
    "    in",
    "    case ( shape, size ) of",
    "        ( Circle _, Small ) ->",
    '            div [ Attr.class "c" ] [ Html.text text_, text name ]',
    "",
    "        ( Square side, _ ) ->",
    '            div [] [ text (String.fromFloat (area (Square side))), Html.text (Debug.toString (User "a" "b" 1)) ]',
    "",
    "        _ ->",
    '            text ""',
    "",
  ];
  writeFileSync(at("Source.elm"), source.join("\n"));
  // The target imports Html with a list, and Shapes with the type alone
  writeFileSync(at("Target.elm"), ["module Target exposing (other)", "", "import Html exposing (Html)", "import Shapes exposing (Shape)", "", "", "other : Shape -> Html msg", "other _ =", '    Html.text ""', ""].join("\n"));
  const client = await connect(t, { cwd: project });

  const moved = await callTool(client, "elm_move_function", { file_path: at("Source.elm"), line: 19, function_name: "describe", target_module: at("Target.elm") });
  assert.equal(moved.isError, false, moved.text);
  assert.match(moved.text, /^- Imported into target module what the function uses of Html, Html\.Attributes, Shapes, Types, Source$/m);
  const imports = [
    "module Target exposing (other, describe)",
    "",
    "import Html exposing (Html, div, text)",
    "import Html.Attributes as Attr",
    "import Shapes exposing (Shape(..), area)",
    "import Source exposing (Size(..), label)",
    "import Types exposing (User)",
    "",
    "",
  ];
  assert.ok(readFileSync(at("Target.elm"), "utf-8").startsWith(imports.join("\n")), readFileSync(at("Target.elm"), "utf-8"));
  assert.match(readFileSync(at("Source.elm"), "utf-8"), /^module Source exposing \(Size\(\.\.\), label\)\n\nimport Html exposing/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Target.elm") }), { text: "No errors or warnings", isError: false });
});

test("a moved function's names of its old module stay unimported where an import would close a cycle", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Target.elm"), "module Target exposing (..)\n\n\nshout : String -> String\nshout =\n    String.toUpper\n");
  const client = await connect(t, { cwd: project });
  const move = (line, name) => callTool(client, "elm_move_function", { file_path: at("Utils.elm"), line, function_name: name, target_module: at("Target.elm") });

  // greet calls helper, which still calls formatName, so Utils imports helper from Target
  const fromCaller = await move(16, "helper");
  assert.equal(fromCaller.isError, false, fromCaller.text);
  assert.match(fromCaller.text, /^- The function uses formatName of Utils, which stays there\. Utils still calls the function, so importing it into Target would close an import cycle: move it as well$/m);
  assert.match(readFileSync(at("Utils.elm"), "utf-8"), /^import Target exposing \(helper\)$/m);
  assert.doesNotMatch(readFileSync(at("Target.elm"), "utf-8"), /^import Utils/m);

  // Loud imports Target, and its function calls quiet of Loud and shout of Target, behind a letter of two bytes
  writeFileSync(at("Loud.elm"), ["module Loud exposing (loud)", "", "import Target", "", "", "loud : String -> String", "loud text =", '    "é" ++ Target.shout (quiet text)', "", "", "quiet : String -> String", "quiet text =", "    text", ""].join("\n"));
  const loud = await callTool(client, "elm_move_function", { file_path: at("Loud.elm"), line: 6, function_name: "loud", target_module: at("Target.elm") });
  assert.equal(loud.isError, false, loud.text);
  assert.match(loud.text, /^- The function uses quiet of Loud, which stays there\. Loud reaches Target through its imports, so importing it into Target would close an import cycle: move it as well$/m);
  assert.match(loud.text, /^- Wrote the function's names of Target without their qualifier, as they are its own now$/m);
  assert.match(readFileSync(at("Target.elm"), "utf-8"), /^loud text =\n    "é" \+\+ shout \(quiet text\)$/m);
  assert.doesNotMatch(readFileSync(at("Target.elm"), "utf-8"), /^import Loud/m);
});

test("a function that its old module still calls is not moved into a module that imports the old one", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  const target = "module Target exposing (..)\n\nimport Utils\n\n\nshout : String -> String\nshout =\n    Utils.formatName\n";
  writeFileSync(at("Target.elm"), target);
  const utils = readFileSync(at("Utils.elm"), "utf-8");
  const client = await connect(t, { cwd: project });
  const move = (line, name) => callTool(client, "elm_move_function", { file_path: at("Utils.elm"), line, function_name: name, target_module: at("Target.elm") });

  // greet still calls helper, and Utils would import it from Target, which imports Utils
  const refused = await move(16, "helper");
  assert.equal(refused.isError, true, refused.text);
  assert.match(refused.text, /^Cannot move function: Utils still calls "helper", and Target imports Utils, directly or through other modules, so importing the function into Utils would close an import cycle\. Move the functions of Utils that call it first, or move it into a module that does not import Utils$/m);
  assert.equal(readFileSync(at("Utils.elm"), "utf-8"), utils);
  assert.equal(readFileSync(at("Target.elm"), "utf-8"), target);

  // Nothing in Utils calls greet, which Target can import helper of Utils for
  const moved = await move(11, "greet");
  assert.equal(moved.isError, false, moved.text);
  assert.doesNotMatch(readFileSync(at("Utils.elm"), "utf-8"), /^import Target/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Target.elm") }), { text: "No errors or warnings", isError: false });
});

// A module that declares names, and one that binds the same names itself
const namesModule = ["module Names exposing (by, count, item, label, step)", "", "", "label : String", "label =", '    ", "', "", "", "by : Int", "by =", "    1", "", "", "item : Int", "item =", "    2", "", "", "step : Int -> Int", "step n =", "    n", "", "", "count : Int", "count =", "    3", ""];
const localNames = ["module Local exposing (describe)", "", "import Names", "", "", "describe : String -> { by : Int } -> List Int -> String", "describe label { by } items =", "    let", "        step n =", "            n + by", "    in", "    items", "        |> List.map (\\item -> step item)", "        |> List.map", "            (\\n ->", "                case Just n of", "                    Just count ->", "                        String.fromInt count", "", "                    Nothing ->", "                        label", "            )", "        |> String.join Names.label", ""];

test("the definition of a name that the file binds itself is its binding, whatever another module declares", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Names.elm"), namesModule.join("\n"));
  const file = at("Local.elm");
  writeFileSync(file, localNames.join("\n"));
  const client = await connect(t, { cwd: project });

  // Each place is a use and the binding it stands for, a line and a column from 0
  const uses = [
    ["a parameter", [20, 24], [6, 9]],
    ["a parameter where it is bound", [6, 9], [6, 9]],
    ["a field of a record pattern", [9, 16], [6, 17]],
    ["a function of a let", [12, 30], [8, 8]],
    ["a parameter of a lambda", [12, 35], [12, 22]],
    ["a name of a case pattern", [17, 39], [16, 25]],
  ];
  for (const [what, [line, character], [boundLine, boundColumn]] of uses) {
    const found = await callTool(client, "elm_definition", { file_path: file, line, character });
    assert.equal(found.text, `Definition at ${file}:${boundLine + 1}:${boundColumn}`, what);
  }
  const qualified = await callTool(client, "elm_definition", { file_path: file, line: 22, character: 29 });
  assert.equal(qualified.text, `Definition at ${at("Names.elm")}:5:0`);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("the references of a name that the file binds itself are the uses of that binding", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Names.elm"), namesModule.join("\n"));
  const file = at("Local.elm");
  writeFileSync(file, localNames.join("\n"));
  const client = await connect(t, { cwd: project });

  // Each place is a use, and the places of its binding and of the uses of it, a line and a column from 0
  const uses = [
    ["a parameter", [20, 24], [[6, 9], [20, 24]]],
    ["a field of a record pattern", [9, 16], [[6, 17], [9, 16]]],
    ["a function of a let", [12, 30], [[8, 8], [12, 30]]],
    ["a parameter of a lambda", [12, 35], [[12, 22], [12, 35]]],
    ["a name of a case pattern", [17, 39], [[16, 25], [17, 39]]],
    ["the parameter of a lambda, not of the function of a let that has the same name", [15, 26], [[14, 14], [15, 26]]],
    ["the parameter of a function of a let, where it is bound", [8, 13], [[8, 13], [9, 12]]],
    ["a parameter used after the let", [11, 4], [[6, 22], [11, 4]]],
  ];
  for (const [what, [line, character], places] of uses) {
    const found = await callTool(client, "elm_references", { file_path: file, line, character });
    const expected = [`Found ${places.length} references:`, ...places.map(([l, c]) => `${file}:${l + 1}:${c}`)].join("\n");
    assert.equal(found.text, expected, what);
  }
});

test("a name that the file binds itself is renamed within the declaration that binds it, where the new name is free", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Names.elm"), namesModule.join("\n"));
  writeFileSync(at("Local.elm"), localNames.join("\n"));
  const file = at("Renames.elm");
  writeFileSync(file, ["module Renames exposing (total)", "", "import List exposing (length)", "", "", "total : List Int -> Int", "total values =", "    let", "        double : Int -> Int", "        double n =", "            n * 2", "", "        bump n =", "            n + 1", "    in", "    List.sum (List.map (\\v -> bump (double v)) values) + length values", ""].join("\n"));
  const client = await connect(t, { cwd: project });
  const rename = (path, line, character, old_name, newName) => callTool(client, "elm_rename_function", { file_path: path, line, character, old_name, newName });

  // A function of a let, with its annotation, from a use of it
  const twice = await rename(file, 15, 36, "double", "twice");
  assert.equal(twice.isError, false, twice.text);
  assert.match(twice.text, /^Renamed local name "double" to "twice"/);
  assert.match(readFileSync(file, "utf-8"), /\n        twice : Int -> Int\n        twice n =\n            n \* 2\n/);
  assert.match(readFileSync(file, "utf-8"), /bump \(twice v\)/);

  const refused = [
    ["a name of the same let", [12, 8, "bump", "twice"], /`twice` is bound already at line 10/],
    ["a parameter of the function around it", [15, 25, "v", "values"], /`values` is bound already at line 7/],
    ["a name that an import brings, used where the parameter is seen", [6, 6, "values", "length"], /`length` is used at line 16/],
  ];
  for (const [what, [line, character, oldName, newName], reason] of refused) {
    const result = await rename(file, line, character, oldName, newName);
    assert.equal(result.isError, true, what);
    assert.match(result.text, reason, what);
  }
  const field = await rename(at("Local.elm"), 9, 16, "by", "amount");
  assert.equal(field.isError, true, field.text);
  assert.match(field.text, /a field of a record pattern/);
  assert.equal(readFileSync(at("Local.elm"), "utf-8"), localNames.join("\n"));

  const numbers = await rename(file, 6, 6, "values", "numbers");
  assert.equal(numbers.isError, false, numbers.text);
  assert.match(readFileSync(file, "utf-8"), /\ntotal numbers =\n[^]*\) numbers\) \+ length numbers\n/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a bare name that every module imports means the core's, not that of a module the file does not import", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Numbers.elm"), ["module Numbers exposing (identity, toFloat)", "", "", "identity : Int -> Int", "identity n =", "    n", "", "", "toFloat : Int -> Float", "toFloat _ =", "    0", ""].join("\n"));
  // Of two modules that the file imports with all they expose, the one that exposes `step`
  writeFileSync(at("Inner.elm"), ["module Inner exposing (shown)", "", "", "shown : Int", "shown =", "    step", "", "", "step : Int", "step =", "    1", ""].join("\n"));
  writeFileSync(at("Outer.elm"), ["module Outer exposing (step)", "", "", "step : Int", "step =", "    2", ""].join("\n"));
  const file = at("Core.elm");
  writeFileSync(file, ["module Core exposing (half, none, stepped)", "", "import Inner exposing (..)", "import Outer exposing (..)", "", "", "half : Int -> Float", "half n =", "    toFloat (identity n) / 2", "", "", "none : Cmd msg", "none =", "    Cmd.none", "", "", "stepped : Int", "stepped =", "    step + shown", ""].join("\n"));
  const client = await connect(t, { cwd: project });

  // Each place, a line and a column from 0, with the end of the path of the module that declares the name
  const places = [
    ["toFloat", [8, 4], /\/elm\/core\/[\d.]+\/src\/Basics\.elm:\d+:0$/],
    ["identity", [8, 13], /\/elm\/core\/[\d.]+\/src\/Basics\.elm:\d+:0$/],
    ["Cmd.none", [13, 8], /\/elm\/core\/[\d.]+\/src\/Platform\/Cmd\.elm:\d+:0$/],
    ["step", [18, 4], /\/src\/Outer\.elm:5:0$/],
  ];
  for (const [what, [line, character], module] of places) {
    const found = await callTool(client, "elm_definition", { file_path: file, line, character });
    assert.match(found.text, module, what);
  }
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("the entities of an ERD are the types that the imports of each module bring", async (t) => {
  const project = copyFixture(t);
  const write = (path, lines) => {
    mkdirSync(dirname(join(project, "src", path)), { recursive: true });
    writeFileSync(join(project, "src", path), lines.join("\n"));
  };
  write("Model.elm", ["module Model exposing (BackendModel)", "", "import Dict exposing (Dict)", "import Id exposing (AccountId, Id)", "import Profile exposing (Profile)", "", "", "type alias BackendModel =", "    { profiles : Dict String Profile", "    , admin : Id AccountId", "    }", ""]);
  // A field of a custom type, which another module's record of the same name must not stand for
  write("Profile.elm", ["module Profile exposing (Profile)", "", "", "type alias Profile =", "    { nickname : String", "    , status : Status", "    }", "", "", "type Status", "    = Open", "    | Closed", ""]);
  // A module whose name ends like that of the model, which declares a type of the same name
  write("Old/Model.elm", ["module Old.Model exposing (Profile)", "", "", "type alias Profile =", "    { legacyName : String", "    }", ""]);
  write("Id.elm", ["module Id exposing (AccountId, Id)", "", "", "type Id a", "    = Id String", "", "", "type AccountId", "    = AccountId", ""]);
  // The entity of an `Id AccountId`, which the model does not import
  write("Account.elm", ["module Account exposing (Account)", "", "", "type alias Account =", "    { email : String", "    , status : Status", "    }", "", "", "type alias Status =", "    { since : Int", "    }", ""]);
  const client = await connect(t, { cwd: project });

  const result = await callTool(client, "elm_generate_erd", { file_path: join(project, "src", "Model.elm"), type_name: "BackendModel" });
  assert.equal(result.isError, false, result.text);
  const erd = readFileSync(join(project, "erd.mmd"), "utf-8");
  assert.match(erd, /\n    Profile \{\n        String nickname\n        Status status\n    \}\n/);
  assert.match(erd, /\n    Account \{\n        String email\n        Status status\n    \}\n/);
  assert.match(erd, /\n    Account \|\|--\|\| Status : "1:1 status"\n/);
  assert.doesNotMatch(erd, /Profile \|\|--\|\| Status/);
  assert.doesNotMatch(erd, /legacyName/);
});

// A module that declares a field of one name in two type aliases
const placesModule = [
  "module Places exposing (City, Size(..), Town, size)",
  "",
  "",
  "type alias City =",
  "    { name : String",
  "    }",
  "",
  "",
  "type alias Town =",
  "    { name : String",
  "    }",
  "",
  "",
  "type Size",
  "    = Small",
  "    | Large",
  "",
  "",
  "size : City -> Size",
  "size city =",
  "    if String.length city.name > 10 then",
  "        Large",
  "",
  "    else",
  "        Small",
  "",
];

test("the server lists a few tools, whose definitions take little context, and every other tool stays callable", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  // The definitions of the 22 tools that it listed before took 22,569 bytes
  const listed = JSON.stringify(await client.listTools());
  assert.ok(listed.length < 7500, `${listed.length} bytes`);
  assert.ok(client.getInstructions().length < 800, client.getInstructions());
  assert.match((await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") })).text, /Found 4 symbols/);
});

test("a refactoring finds the declaration of the name it is given", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Places.elm");
  writeFileSync(file, placesModule.join("\n"));
  const utils = join(project, "src/Utils.elm");
  const client = await connect(t, { cwd: project });
  const call = (tool, args) => callTool(client, tool, { file_path: file, ...args });
  const text = () => readFileSync(file, "utf-8");

  const assist = await callTool(client, "elm_rename", { file_path: utils, old_name: "helper", newName: "assist" });
  assert.equal(assist.isError, false, assist.text);
  assert.match(readFileSync(utils, "utf-8"), /\+\+ assist user\.name[^]*\nassist : String -> String\nassist name =\n/);

  const twice = await call("elm_rename", { old_name: "name", newName: "title" });
  assert.equal(twice.isError, true);
  assert.match(twice.text, /declares 'name' 2 times \(0-indexed\): line 4, character 6: field of City; line 9, character 6: field of Town\. Pass type_name$/);
  const title = await call("elm_rename", { old_name: "name", newName: "title", type_name: "Town" });
  assert.equal(title.isError, false, title.text);
  assert.match(text(), /type alias City =\n    \{ name : String\n[^]*type alias Town =\n    \{ title : String\n/);

  const tiny = await call("elm_rename", { old_name: "Small", newName: "Tiny" });
  assert.equal(tiny.isError, false, tiny.text);
  assert.match(text(), /    = Tiny\n[^]*    else\n        Tiny\n/);

  // A local name, by its line alone
  const place = await call("elm_rename", { old_name: "city", newName: "place", line: 19 });
  assert.match(place.text, /^Renamed local name "city" to "place"/);
  assert.match(text(), /\nsize place =\n    if String\.length place\.name > 10 then\n/);

  const nothing = await call("elm_rename", { old_name: "nothing", newName: "something" });
  assert.match(nothing.text, /declares no function or field 'nothing'\. /);

  const large = await call("elm_remove_variant", { variant_name: "Large" });
  assert.equal(large.isError, false, large.text);
  assert.match(text(), /\n    = Tiny\n\n\n[^]*\(Debug\.todo "FIXME: Variant Removal: Large"\)/);
  assert.deepEqual(await call("elm_query", { action: "diagnostics", params: { file_path: file } }), { text: "No errors or warnings", isError: false });
});

test("elm_query and elm_edit run the other tools as their actions", async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const client = await connect(t, { cwd: project });
  const query = (action, params) => callTool(client, "elm_query", { action, params });

  assert.match((await query("definition", { file_path: utils, line: 12, character: 17 })).text, /\/src\/Utils\.elm:17:0$/);
  const help = await query("help", { action: "references" });
  assert.match(help.text, /^references: /);
  assert.match(help.text, /\n  character \(number\): /);

  const refused = [
    ["format", { file_path: utils }, /^"format" is no action of elm_query\. It is an action of elm_edit\. Its actions: /],
    ["rename", {}, /^"rename" is no action of elm_query\. Call the tool elm_rename\. /],
    ["references", { file_path: utils, line: 12 }, /^Invalid params for references: character: Invalid input: expected number, received undefined\n\nreferences: /],
    ["symbols", { file: utils }, /^Invalid params for symbols: .*Unrecognized key/],
  ];
  for (const [action, params, reason] of refused) {
    const result = await query(action, params);
    assert.equal(result.isError, true, action);
    assert.match(result.text, reason, action);
  }

  const messy = join(project, "src/Messy.elm");
  writeFileSync(messy, "module Messy exposing (x)\nx = 1\n");
  const formatted = await callTool(client, "elm_edit", { action: "format", params: { file_path: messy } });
  assert.equal(formatted.isError, false, formatted.text);
  assert.equal(readFileSync(messy, "utf-8"), "module Messy exposing (x)\n\n\nx =\n    1\n");
});

// The code actions at a place of a file, and the result of applying one
async function codeActions(client, file, line, character) {
  const { text } = await callTool(client, "elm_code_actions", { file_path: file, start_line: line, start_char: character, end_line: line, end_char: character });
  return text === "No code actions available" ? [] : text.split("\n").slice(1).map((title) => title.slice(2));
}

async function applyCodeAction(client, file, line, character, title) {
  return callTool(client, "elm_apply_code_action", { file_path: file, start_line: line, start_char: character, end_line: line, end_char: character, action_title: title });
}

const shapes = ["module Shapes exposing (Shape(..), area, radius)", "", "", "type Shape", "    = Circle Float", "    | Square Float", "", "", "area : Shape -> Float", "area shape =", "    case shape of", "        Circle r ->", "            3 * r * r", "", "        Square side ->", "            side * side", "", "", "radius : Shape -> Float", "radius shape =", "    case shape of", "        Circle r ->", "            r", "", "        Square side ->", "            side / 2", "", "", "unlisted : Float", "unlisted =", "    0", ""];

test("a code action imports a name that nothing in the file brings, after the module's header", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Shapes.elm"), shapes.join("\n"));
  const file = at("Use.elm");
  writeFileSync(file, ["module Use exposing", "    ( total", "    , twice", "    )", "", "{-| Sums of shapes", "-}", "", "", "total : Float", "total =", "    area (Circle 1)", "", "", "twice : Float -> Float", "twice radius =", "    radius * 2", "", "", "half : Float -> Float", "half size =", "    size / 2", "", "", "type Mode", "    = Fast", "    | Slow", ""].join("\n"));
  const hiding = at("Hiding.elm");
  writeFileSync(hiding, ["module Hiding exposing (zero)", "", "", "zero : Float", "zero =", "    unlisted", ""].join("\n"));
  const client = await connect(t, { cwd: project });

  // Nothing brings a name that its module does not expose
  assert.deepEqual(await codeActions(client, hiding, 5, 4), []);
  assert.deepEqual(await codeActions(client, file, 11, 4), ["Import area from Shapes"]);
  const area = await applyCodeAction(client, file, 11, 4, "Import area from Shapes");
  assert.equal(area.isError, false, area.text);
  assert.match(readFileSync(file, "utf-8"), /\n-}\n\nimport Shapes exposing \(area\)\n\n\ntotal : Float\n/);

  // A variant comes with its type, by the import that the file has already
  assert.deepEqual(await codeActions(client, file, 13, 10), ["Import Shape(..) from Shapes"]);
  const circle = await applyCodeAction(client, file, 13, 10, "Import Shape(..) from Shapes");
  assert.equal(circle.isError, false, circle.text);
  assert.match(readFileSync(file, "utf-8"), /\nimport Shapes exposing \(area, Shape\(\.\.\)\)\n/);

  // A parameter is no name to import, and a declaration of the module that it exposes is no name to expose
  assert.deepEqual(await codeActions(client, file, 18, 4), []);
  assert.deepEqual(await codeActions(client, file, 17, 0), []);
  assert.deepEqual(await codeActions(client, file, 26, 5), ["Expose Mode", "Expose Mode(..)"]);
  assert.deepEqual(await codeActions(client, file, 22, 0), ["Expose half"]);
  const half = await applyCodeAction(client, file, 22, 0, "Expose half");
  assert.equal(half.isError, false, half.text);
  assert.match(readFileSync(file, "utf-8"), /^module Use exposing\n    \( total\n    , twice, half\n    \)\n/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a code action imports the module of a qualified name, under the alias that the name is written with", async (t) => {
  const project = copyFixture(t);
  const at = (...names) => join(project, "src", ...names);
  writeFileSync(at("Shapes.elm"), shapes.join("\n"));
  mkdirSync(at("Lib"));
  writeFileSync(at("Lib", "Geo.elm"), ["module Lib.Geo exposing (double)", "", "", "double : Float -> Float", "double x =", "    x * 2", ""].join("\n"));
  const file = at("Qualified.elm");
  writeFileSync(file, ["module Qualified exposing (total)", "", "", "total : Float", "total =", "    Geo.double (Shapes.area (Shapes.Circle 1))", ""].join("\n"));
  const client = await connect(t, { cwd: project });

  assert.deepEqual(await codeActions(client, file, 5, 23), ["Import Shapes"]);
  const shapesImport = await applyCodeAction(client, file, 5, 23, "Import Shapes");
  assert.equal(shapesImport.isError, false, shapesImport.text);
  assert.deepEqual(await codeActions(client, file, 7, 4), ["Import Lib.Geo as Geo"]);
  const geo = await applyCodeAction(client, file, 7, 4, "Import Lib.Geo as Geo");
  assert.equal(geo.isError, false, geo.text);
  assert.match(readFileSync(file, "utf-8"), /^module Qualified exposing \(total\)\n\nimport Shapes\nimport Lib.Geo as Geo\n\n\ntotal : Float\n/);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a variant is not added nor renamed to a constructor that its module declares already", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src", "Routine.elm");
  const routine = ["module Routine exposing (..)", "", "", "{-| A pause = a stop", "-}", "type alias Pause =", "    { since : Int }", "", "", "type alias Named a =", "    { a | name : String }", "", "", "type Mode", "    = Manual", "    | Automatic", "", "", "type Status", "    = Active", "    | Stopped", ""];
  writeFileSync(file, routine.join("\n"));
  const client = await connect(t, { cwd: project });

  const refused = [
    ["elm_add_variant", { file_path: file, type_name: "Status", new_variant_name: "Manual" }, /declares the variant Manual of Mode already/],
    ["elm_add_variant", { file_path: file, type_name: "Status", new_variant_name: "Pause" }, /declares the record alias Pause already/],
    ["elm_rename_variant", { file_path: file, line: 19, character: 6, old_name: "Active", newName: "Automatic" }, /declares the variant Automatic of Mode already/],
    ["elm_rename_variant", { file_path: file, line: 19, character: 6, old_name: "Active", newName: "Pause" }, /declares the record alias Pause already/],
  ];
  for (const [tool, args, reason] of refused) {
    const result = await callTool(client, tool, args);
    assert.equal(result.isError, true, `${tool} ${JSON.stringify(args)}: ${result.text}`);
    assert.match(result.text, reason);
  }
  assert.equal(readFileSync(file, "utf-8"), routine.join("\n"));

  // An extensible record has no constructor, and a variant keeps its own name
  const added = await callTool(client, "elm_add_variant", { file_path: file, type_name: "Status", new_variant_name: "Named" });
  assert.equal(added.isError, false, added.text);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a variant removal leaves the variants of that name of other modules", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  writeFileSync(at("Routine.elm"), ["module Routine exposing (..)", "", "", "type Status", "    = Active", "    | Stopped", "", "", "isLive : Status -> Bool", "isLive status =", "    case status of", "        Active ->", "            True", "", "        Stopped ->", "            False", ""].join("\n"));
  writeFileSync(at("Grant.elm"), ["module Grant exposing (State(..))", "", "", "type State", "    = Active", "    | Revoked", ""].join("\n"));
  // Uses takes the Active of Grant, and declares none of its own
  const uses = ["module Uses exposing (label)", "", "import Grant exposing (State(..))", "", "", "label : State -> String", "label state =", "    case state of", "        Active ->", '            "active"', "", "        Revoked ->", '            "revoked"', ""];
  writeFileSync(at("Uses.elm"), uses.join("\n"));
  const client = await connect(t, { cwd: project });

  const removed = await callTool(client, "elm_remove_variant", { file_path: at("Routine.elm"), line: 4, character: 6, variant_name: "Active" });
  assert.equal(removed.isError, false, removed.text);
  assert.equal(readFileSync(at("Uses.elm"), "utf-8"), uses.join("\n"));
  assert.doesNotMatch(readFileSync(at("Routine.elm"), "utf-8"), /Active/);
  for (const name of ["Routine.elm", "Uses.elm"]) {
    assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at(name) }), { text: "No errors or warnings", isError: false }, name);
  }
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
  assert.equal(readFileSync(file, "utf-8"), [...lines.slice(0, 4), "    = Hiver", ...lines.slice(6, 12), ...lines.slice(14)].join("\n"));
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
  assert.deepEqual(await rename("function", 9, 0, "saison", "étés"), { text: "Error: Rename not possible for this function", isError: true });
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

test("the server tells the client how to address files", async (t) => {
  const client = await connect(t, { cwd: tempDir(t) });
  assert.match(client.getInstructions(), /Pass absolute paths/);
  assert.match(client.getInstructions(), /Lines and characters in arguments count from 0, columns in UTF-8 bytes; lines in results count from 1/);
  assert.match(client.getInstructions(), /Compiler messages count lines and columns from 1, by characters/);
});

test("an option the server does not know stops it with the usage text", async () => {
  const cases = [
    // A typo of --read-only must not start a server that offers every tool
    [["--readonly"], /^Unknown option "--readonly"\n\nUsage: node index\.mjs \[options\]/],
    [["--http", "--stdio"], /^Choose either --http or --stdio/],
    [["--http", "--port"], /^--port needs a value/],
    [["--http", "--port", "seventy"], /^Invalid port: seventy/],
    [["--http", "--port", "3333abc"], /^Invalid port: 3333abc/],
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
    { id: 2, method: "tools/call", params: { name: "elm_rename_function", arguments: rename } },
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
    { id: 2, method: "tools/call", params: { name: "elm_diagnostics", arguments: { file_path: join(project, "src/Main.elm") } } },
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
  assert.deepEqual(tools.map((tool) => tool.name).sort(), READ_ONLY_TOOLS);
  const symbols = await callTool(client, "elm_symbols", { file_path: join(project, "src/Types.elm") });
  assert.match(symbols.text, /Found 4 symbols/);
  assert.equal((await callTool(client, "elm_format", { file_path: join(project, "src/Types.elm") })).isError, true);

  // SIGTERM ends it although a language server is running
  const closed = once(server, "close");
  server.kill("SIGTERM");
  assert.deepEqual(await closed, [0, null]);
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

    const rename = await callTool(client, "elm_rename_function", {
      file_path: utils,
      line: 6,
      character: 0,
      old_name: "formatName",
      newName: "shout",
    });
    assert.equal(rename.isError, false, rename.text);
    // Edits computed from the old text of Main.elm would land two lines too high
    assert.equal(readFileSync(main, "utf-8"), shifted.replaceAll("formatName", "shout"));
    assert.match(readFileSync(join(project, "src/Extra.elm"), "utf-8"), /Utils\.shout/);
    assert.match(rename.text, /Applied 7 edit\(s\) in 3 file\(s\)/);
  });
}

test("a module moved to another source directory is found in its new place", async (t) => {
  const project = copyFixture(t);
  const elmJson = JSON.parse(readFileSync(join(project, "elm.json"), "utf-8"));
  elmJson["source-directories"].push("lib");
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));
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
  const elmJson = JSON.parse(readFileSync(join(project, "elm.json"), "utf-8"));
  elmJson["source-directories"].push("generated");
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  await callTool(client, "elm_symbols", { file_path: utils });

  // A code generator writes its directory later. elm.json listed it all along.
  mkdirSync(join(project, "generated"));
  const consumer = join(project, "generated/Consumer.elm");
  const text = "module Consumer exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(consumer, text);

  const rename = await callTool(client, "elm_rename_function", {
    file_path: utils,
    line: 6,
    character: 0,
    old_name: "formatName",
    newName: "shout",
  });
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

  const elmJson = JSON.parse(readFileSync(join(project, "elm.json"), "utf-8"));
  elmJson["source-directories"].push("lib");
  writeFileSync(join(project, "elm.json"), JSON.stringify(elmJson));

  assert.match((await usesOfFormatName()).text, new RegExp(`${extra}:7:`));
});

test("a file outside the source directories is followed once a tool was called on it", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const utils = join(project, "src/Utils.elm");
  const rename = (from, to) =>
    callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: from, newName: to });
  mkdirSync(join(project, "tests"));
  const utilsTest = join(project, "tests/UtilsTest.elm");
  const text = "module UtilsTest exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n";
  writeFileSync(utilsTest, text);
  // A test is no source file. The language server learns of it here.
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
  const utils = join(project, "src/Utils.elm");
  const rename = (client, from, to) =>
    callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: from, newName: to });
  const consumer = (module) => `module ${module} exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n`;
  // A test, which the index knows from a tool call on it
  const tests = join(project, "tests");
  const utilsTest = join(tests, "UtilsTest.elm");
  mkdirSync(tests);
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
    chmodSync(tests, 0o000);
    assert.deepEqual(await rename(client, "formatName", "shout"), {
      text: `Cannot read ${utilsTest}: Permission denied (os error 13).`,
      isError: true,
    });
    chmodSync(tests, 0o755);
    chmodSync(vault, 0o000);
    assert.deepEqual(await rename(client, "formatName", "shout"), {
      text: `Cannot read ${linked}: Permission denied (os error 13).`,
      isError: true,
    });
  } finally {
    chmodSync(tests, 0o755);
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

test("a renamed module leaves alone a file that calls another module by its name", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Card.elm does not import Utils. It gives that name to Types. Label.elm imports Utils as U.
  const card = 'module Card exposing (owner)\n\nimport Types as Utils\n\n\nowner : Utils.User\nowner =\n    Utils.defaultUser\n';
  writeFileSync(at("Card.elm"), card);
  writeFileSync(at("Label.elm"), 'module Label exposing (label)\n\nimport Utils as U\n\n\nlabel : String\nlabel =\n    U.helper "x"\n');
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_file", { file_path: at("Utils.elm"), new_name: "Helpers.elm" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.equal(readFileSync(at("Card.elm"), "utf-8"), card);
  assert.match(readFileSync(at("Label.elm"), "utf-8"), /^import Helpers as U\n\n\nlabel : String\nlabel =\n    U\.helper "x"$/m);
  assert.match(readFileSync(at("Main.elm"), "utf-8"), /^import Helpers exposing \(formatName, greet\)$/m);
});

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

test("the references of a function are those of its own module's function", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Utils, Aaa and Other each have a helper. Main and Exposed use the one of Other, Bare uses the one of Aaa.
  const helper = ["", "", "helper : String -> String", "helper text =", "    text", ""];
  const files = {
    "Aaa.elm": ["module Aaa exposing (helper)", ...helper],
    "Other.elm": ["module Other exposing (helper)", ...helper],
    "Exposed.elm": ["module Exposed exposing (y)", "", "import Other exposing (helper)", "", "", "y : String", "y =", '    helper "y"', ""],
    "Bare.elm": ["module Bare exposing (z)", "", "import Aaa exposing (..)", "", "", "z : String", "z =", '    helper "z"', ""],
  };
  for (const [name, lines] of Object.entries(files)) writeFileSync(at(name), lines.join("\n"));
  const main = readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Other\n").replace("text (greet model.user)", "text (Other.helper (greet model.user))");
  writeFileSync(at("Main.elm"), main);
  const client = await connect(t, { cwd: project });

  const files_of = (text) => [...new Set([...text.matchAll(/src\/(\w+)\.elm/g)].map((m) => m[1]))].sort();
  const atDefinition = await callTool(client, "elm_references", { file_path: at("Other.elm"), line: 4, character: 0 });
  assert.deepEqual(files_of(atDefinition.text), ["Exposed", "Main", "Other"], atDefinition.text);
  const lines = main.split("\n");
  const line = lines.findIndex((text) => text.includes("Other.helper"));
  const atUse = await callTool(client, "elm_references", { file_path: at("Main.elm"), line, character: lines[line].indexOf("Other.helper") + "Other.".length });
  assert.deepEqual(files_of(atUse.text), ["Exposed", "Main", "Other"], atUse.text);
});

test("a definition is found through an alias, an exposing list and the file's own module", async (t) => {
  const project = copyFixture(t);
  const at = (name) => join(project, "src", name);
  // Utils has a helper too, and comes first or last among them by chance
  const helper = ["", "", "helper : String -> String", "helper text =", "    text", ""];
  const files = {
    "Aaa.elm": ["module Aaa exposing (helper)", ...helper],
    "Other.elm": ["module Other exposing (helper)", ...helper],
    "Aliased.elm": ["module Aliased exposing (x)", "", "import Aaa as A", "", "", "x : String", "x =", '    A.helper "x"', ""],
    "Exposed.elm": ["module Exposed exposing (y)", "", "import Aaa", "import Other exposing (helper)", "", "", "y : String", "y =", '    helper "y"', ""],
    "Own.elm": ["module Own exposing (z)", "", "import Aaa", "", "", "z : String", "z =", '    helper "z"', ...helper],
  };
  for (const [name, lines] of Object.entries(files)) writeFileSync(at(name), lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const definitionOf = async (name, written) => {
    const line = files[name].findIndex((text) => text.includes(written));
    const character = files[name][line].indexOf(written) + written.length - "helper".length;
    return (await callTool(client, "elm_definition", { file_path: at(name), line, character })).text;
  };
  assert.match(await definitionOf("Aliased.elm", "A.helper"), new RegExp(`${at("Aaa.elm")}:5:0`));
  assert.match(await definitionOf("Exposed.elm", "helper"), new RegExp(`${at("Other.elm")}:5:0`));
  assert.match(await definitionOf("Own.elm", "helper \""), new RegExp(`${at("Own.elm")}:12:0`));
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

test("a renamed variant follows its type through an exposing list, exposing (..) and an alias", async (t) => {
  const { project, home, text, settings } = pagesOf(t);
  const users = {
    "Exposed.elm": ["module Exposed exposing (isIdle)", "", "import Page.Home exposing (Msg(..))", "", "", "isIdle : Msg -> Bool", "isIdle msg =", "    msg == NoOp", ""],
    "Everything.elm": ["module Everything exposing (idle)", "", "import Page.Home exposing (..)", "", "", "idle : Msg", "idle =", "    NoOp", ""],
    "Aliased.elm": ["module Aliased exposing (idle)", "", "import Page.Home as Home", "", "", "idle : Home.Msg", "idle =", "    Home.NoOp", ""],
    "Elsewhere.elm": ["module Elsewhere exposing (idle)", "", "import Page.Home", "import Page.Settings exposing (Msg(..))", "", "", "idle : Msg", "idle =", "    NoOp", ""],
  };
  for (const [name, lines] of Object.entries(users)) writeFileSync(join(project, "src", name), lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_variant", { file_path: home, line: 10, character: 6, old_name: "NoOp", newName: "Idle" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(text("Exposed.elm"), /^    msg == Idle$/m);
  assert.match(text("Everything.elm"), /^    Idle$/m);
  assert.match(text("Aliased.elm"), /^    Home\.Idle$/m);
  // Page.Home is imported there, but the bare NoOp is the one of Page.Settings
  assert.match(text("Elsewhere.elm"), /^    NoOp$/m);
  assert.equal(text("Page/Settings.elm"), settings);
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

test("a branch for a variant that holds values takes each of them apart with _", async (t) => {
  const { project, home, text } = pagesOf(t);
  const client = await connect(t, { cwd: project });

  const added = await callTool(client, "elm_add_variant", {
    file_path: home,
    type_name: "Msg",
    new_variant_name: "Grow",
    variant_args: "Int (List String) { by : Float }",
  });
  assert.equal(added.isError, false, added.text);
  assert.match(text("Page/Home.elm"), /^    \| Grow Int \(List String\) \{ by : Float \}$/m);
  assert.match(text("Page/Home.elm"), /^        Grow _ _ _ ->$/m);
});

test("a variant added to a type gets a branch where a case takes the type apart, through as, and not in a tuple", async (t) => {
  const { project, home, text } = pagesOf(t);
  const users = {
    "Named.elm": ["module Named exposing (label)", "", "import Page.Home", "", "", "label : Page.Home.Msg -> String", "label msg =", "    case msg of", "        (Page.Home.NoOp as idle) ->", '            "idle"', "", "        Page.Home.Bump ->", '            "bump"', ""],
    "Paired.elm": ["module Paired exposing (both)", "", "import Page.Home exposing (Msg(..))", "", "", "both : Msg -> Msg -> Bool", "both a b =", "    case ( a, b ) of", "        ( NoOp, NoOp ) ->", "            True", "", "        _ ->", "            False", ""],
  };
  for (const [name, lines] of Object.entries(users)) writeFileSync(join(project, "src", name), lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const added = await callTool(client, "elm_add_variant", { file_path: home, type_name: "Msg", new_variant_name: "Reset" });
  assert.equal(added.isError, false, added.text);
  assert.match(text("Named.elm"), /^        Page\.Home\.Reset ->$/m);
  // A tuple of two Msg is no Msg: a bare Reset there would not compile
  assert.doesNotMatch(text("Paired.elm"), /Reset/);
});

test("a renamed field leaves the field of that name in another module's record alone", async (t) => {
  const { project, home, text, settings } = pagesOf(t);
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: home, line: 4, character: 6, old_name: "title", newName: "heading" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.match(text("Page/Home.elm"), /^            \{ model \| heading = model\.heading \}$/m);
  assert.equal(text("Page/Settings.elm"), settings);
});

test("a renamed field follows its record's type through an alias, an exposing list and exposing (..)", async (t) => {
  const { project, home, text, settings } = pagesOf(t);
  const users = {
    "Aliased.elm": ["module Aliased exposing (heading)", "", "import Page.Home as Home", "", "", "heading : Home.Model -> String", "heading model =", "    model.title", ""],
    "Exposed.elm": ["module Exposed exposing (heading)", "", "import Page.Home exposing (Model)", "", "", "heading : Model -> String", "heading model =", "    model.title", ""],
    "Everything.elm": ["module Everything exposing (heading)", "", "import Page.Home exposing (..)", "import Page.Settings", "", "", "heading : Model -> String", "heading model =", "    model.title", ""],
    "Elsewhere.elm": ["module Elsewhere exposing (heading)", "", "import Page.Home", "import Page.Settings exposing (Model)", "", "", "heading : Model -> String", "heading model =", "    model.title", ""],
  };
  for (const [name, lines] of Object.entries(users)) writeFileSync(join(project, "src", name), lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: home, line: 4, character: 6, old_name: "title", newName: "heading" });
  assert.equal(renamed.isError, false, renamed.text);
  for (const name of ["Aliased.elm", "Exposed.elm", "Everything.elm"]) assert.match(text(name), /^    model\.heading$/m, name);
  // Page.Home is imported there, but the Model is the one of Page.Settings
  assert.match(text("Elsewhere.elm"), /^    model\.title$/m);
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

test("a renamed field is followed through the patterns, lambdas and lets of another module", async (t) => {
  const project = copyFixture(t);
  const shapes = join(project, "src/Shapes.elm");
  const uses = join(project, "src/Uses.elm");
  const shapeLines = [
    ...["module Shapes exposing (Box, Shape(..), Size)", "", ""],
    ...["type alias Size =", "    { width : Float", "    , height : Float", "    }", "", ""],
    ...["type alias Box =", "    { size : Size", "    , label : String", "    }", "", ""],
    ...["type Shape", "    = Square Size", "    | Framed Box", "    | Dot", ""],
  ];
  const useLines = [
    ...["module Uses exposing (area, fold, framed, grown, head)", "", "import Dict exposing (Dict)", "import Shapes exposing (..)", "", ""],
    ...["head : List ( String, Maybe Size ) -> Float", "head pairs =", "    case pairs of", "        ( _, Just { width } ) :: _ ->", "            width", "", "        _ ->", "            0", "", ""],
    ...["framed : Shape -> Float", "framed shape =", "    case shape of", "        Framed { size } ->", "            size.width", ""],
    ...["        (Square inner) as whole ->", "            inner.width", "", "        Dot ->", "            0", "", ""],
    ...["fold : Dict String Size -> List Float", "fold sizes =", "    sizes", "        |> Dict.foldl (\\_ size total -> size.width :: total) []", "", ""],
    ...["grown : List Box -> List Box", "grown boxes =", "    List.map (\\box -> { box | size = { width = box.size.width * 2, height = box.size.height } }) boxes", "", ""],
    ...["area : Box -> Float", "area box =", "    let", "        size =", "            box.size", "    in", "    size.width * size.height", ""],
  ];
  writeFileSync(shapes, shapeLines.join("\n"));
  writeFileSync(uses, useLines.join("\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: shapes, line: 4, character: 6, old_name: "width", newName: "breadth" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.equal(readFileSync(shapes, "utf-8"), shapeLines.join("\n").replace("width", "breadth"));
  assert.equal(readFileSync(uses, "utf-8"), useLines.join("\n").replaceAll("width", "breadth"));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: uses }), { text: "No errors or warnings", isError: false });
});

// Two aliases that share fields, and functions of extensible records that fit both: `isAdmin` is
// given a Person, `isOwner` a Person and a Guest, and `label` nothing
function rolesOf(t) {
  const project = copyFixture(t);
  const people = join(project, "src/People.elm");
  const roles = join(project, "src/Roles.elm");
  const peopleLines = [
    ...["module People exposing (Guest, Person)", "", ""],
    ...["type alias Person =", "    { name : String", "    , role : Int", "    , age : Int", "    }", "", ""],
    ...["type alias Guest =", "    { name : String", "    , role : Int", "    }", ""],
  ];
  const roleLines = [
    ...["module Roles exposing (isAdmin, isOwner, label)", "", "import People exposing (Guest, Person)", "", ""],
    ...["isAdmin : { a | name : String, role : Int } -> Bool", "isAdmin someone =", "    someone.role == 1", "", ""],
    ...["isOwner : { a | name : String, role : Int } -> Bool", "isOwner anyone =", "    anyone.role == 2", "", ""],
    ...["label : { a | name : String, role : Int } -> String", "label tagged =", "    tagged.name ++ String.fromInt tagged.role", "", ""],
    ...["checked : Person -> Guest -> Bool", "checked person guest =", "    isAdmin person && isOwner person && isOwner guest", ""],
  ];
  writeFileSync(people, peopleLines.join("\n"));
  writeFileSync(roles, roleLines.join("\n"));
  return { project, people, roles };
}

// An extensible record that two aliases fit stands for the alias that every use of its function
// gives. Where the uses give both, the rename leaves it as it was and names it.
test("a field rename names the extensible records that it leaves as they were", async (t) => {
  const { project, people, roles } = rolesOf(t);
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: people, line: 5, character: 6, old_name: "role", newName: "rank" });
  assert.equal(renamed.isError, false, renamed.text);
  const text = readFileSync(roles, "utf-8");
  assert.match(text, /^isAdmin : \{ a \| name : String, rank : Int \} -> Bool$/m);
  assert.match(text, /^    someone\.rank == 1$/m);
  assert.match(text, /^isOwner : \{ a \| name : String, role : Int \} -> Bool$/m);
  assert.match(renamed.text, /Left as they were: .* gives them a Person/);
  assert.match(renamed.text, /Roles\.elm:11 \(isOwner\)$/m);
  // A record that no use gives a Person cannot keep one from compiling
  assert.doesNotMatch(renamed.text, /isAdmin|label/);
});

test("a field removal names the extensible records that it leaves as they were", async (t) => {
  const { project, people, roles } = rolesOf(t);
  const client = await connect(t, { cwd: project });

  const removed = await callTool(client, "elm_remove_field", { file_path: people, line: 5, character: 6, field_name: "role" });
  assert.equal(removed.isError, false, removed.text);
  const text = readFileSync(roles, "utf-8");
  assert.match(text, /^isAdmin : \{ a \| name : String \} -> Bool$/m);
  assert.match(text, /^isOwner : \{ a \| name : String, role : Int \} -> Bool$/m);
  assert.match(removed.text, /Left as they were: .* gives them a Person/);
  assert.match(removed.text, /Roles\.elm:11 \(isOwner\)$/m);
  assert.doesNotMatch(removed.text, /isAdmin|label/);
});

test("a field rename leaves all as it was where a pattern's variable would take a name in use", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Scales.elm");
  const lines = [
    ...["module Scales exposing (Size, scale, wide)", "", ""],
    ...["type alias Size =", "    { width : Float", "    , height : Float", "    }", "", ""],
    ...["wide : Maybe Size -> Float", "wide maybe =", "    case maybe of", "        Just { width } ->", "            width * scale", "", "        Nothing ->", "            0", "", ""],
    ...["scale : Float", "scale =", "    2", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const renamed = await callTool(client, "elm_rename_field", { file_path: file, line: 4, character: 6, old_name: "width", newName: "scale" });
  assert.deepEqual(renamed, {
    text: `Cannot rename field width to scale: these record patterns would bind a variable scale, a name that is taken where they bind it: ${file}:13. Rename that name first, or take the record apart otherwise there`,
    isError: true,
  });
  assert.equal(readFileSync(file, "utf-8"), lines.join("\n"));

  const onto = await callTool(client, "elm_rename_field", { file_path: file, line: 4, character: 6, old_name: "width", newName: "height" });
  assert.deepEqual(onto, { text: "Cannot rename field width to height: Size has a field height already", isError: true });
  assert.equal(readFileSync(file, "utf-8"), lines.join("\n"));
});

test("a removed field's variable becomes Debug.todo where a record pattern bound it", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Sizes.elm");
  const lines = [
    ...["module Sizes exposing (Size, grow, wide)", "", ""],
    ...["type alias Size =", "    { width : Float", "    , height : Float", "    }", "", ""],
    ...["wide : Maybe Size -> Float", "wide maybe =", "    case maybe of", "        Just { width, height } ->", "            width * height", "", "        Nothing ->", "            0", "", ""],
    // A literal of a value with a pipe in it is no update
    ...["grow : Size -> Size", "grow ({ width } as size) =", "    { size | height = width |> (*) 2 }", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const removed = await callTool(client, "elm_remove_field", { file_path: file, line: 4, character: 6, field_name: "width" });
  assert.equal(removed.isError, false, removed.text);
  const todo = '(Debug.todo "FIXME: Field Removal: width")';
  assert.equal(
    readFileSync(file, "utf-8"),
    lines
      .join("\n")
      .replace("    { width : Float\n    , height : Float", "    { height : Float")
      .replace("Just { width, height } ->\n            width *", `Just { height } ->\n            ${todo} *`)
      .replace("grow ({ width } as size)", "grow (_ as size)")
      .replace("height = width |>", `height = ${todo} |>`),
  );
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a field removal takes a field out of an update with the uses of the field in its value", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Drafts.elm");
  const lines = [
    ...["module Drafts exposing (Draft, retitled)", "", ""],
    ...["type alias Draft =", "    { title : String", "    , size : Int", "    }", "", ""],
    ...["retitled : Draft -> Draft", "retitled draft =", '    { draft | title = draft.title ++ "!", size = draft.size + String.length draft.title }', ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const removed = await callTool(client, "elm_remove_field", { file_path: file, line: 4, character: 6, field_name: "title" });
  assert.equal(removed.isError, false, removed.text);
  const todo = '(Debug.todo "FIXME: Field Removal: title")';
  assert.equal(
    readFileSync(file, "utf-8"),
    lines
      .join("\n")
      .replace("    { title : String\n    , size : Int", "    { size : Int")
      .replace('title = draft.title ++ "!", size = draft.size + String.length draft.title', `size = draft.size + String.length ${todo}`),
  );
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a field removal takes the field's argument out of the uses of the record's constructor", async (t) => {
  const project = copyFixture(t);
  const [sketches, drafts] = ["Sketches.elm", "Drafts.elm"].map((name) => join(project, "src", name));
  writeFileSync(
    sketches,
    [
      ...["module Sketches exposing (Sketch, fromMaybes, full, partial)", "", ""],
      ...["type alias Sketch =", "    { document : Int", "    , revision : String", "    , size : Int", "    }", "", ""],
      ...["full : Sketch", "full =", '    Sketch 1 "a" 2', "", ""],
      ...["partial : String -> Int -> Sketch", "partial =", "    Sketch 1", "", ""],
      ...["fromMaybes : Maybe Int -> Maybe String -> Maybe Int -> Maybe Sketch", "fromMaybes =", "    Maybe.map3 Sketch", ""],
    ].join("\n"),
  );
  // The constructor through an alias of its module, with an argument on each line, and given as a value
  writeFileSync(
    drafts,
    [
      ...["module Drafts exposing (draft, later)", "", "import Sketches as S", "", ""],
      ...["draft : S.Sketch", "draft =", "    S.Sketch (.document S.full)", '        "b"', "        4", "", ""],
      ...["later : Maybe S.Sketch", "later =", '    Maybe.map3 S.Sketch (Just 1) (Just "c") (Just 5)', ""],
    ].join("\n"),
  );
  const client = await connect(t, { cwd: project });
  const remove = (line, field_name) => callTool(client, "elm_remove_field", { file_path: sketches, line, character: 6, field_name });
  const text = (file) => readFileSync(file, "utf-8");

  // A call that gives the argument loses it, and elsewhere the constructor leaves it. Sketches has
  // the name document already, in its record type.
  const revision = await remove(5, "revision");
  assert.equal(revision.isError, false, revision.text);
  assert.match(revision.text, /took the field's argument out of 5 use\(s\) of the Sketch constructor/);
  assert.match(text(sketches), /^full =\n    Sketch 1 2$/m);
  assert.match(text(sketches), /^partial =\n    \(\\document2 _ -> Sketch document2\) 1$/m);
  assert.match(text(sketches), /^fromMaybes =\n    Maybe\.map3 \(\\document2 _ -> Sketch document2\)$/m);
  assert.match(text(drafts), /^draft =\n    S\.Sketch \(\.document S\.full\)\n        4$/m);
  assert.match(text(drafts), /^later =\n    Maybe\.map3 \(\\document _ -> S\.Sketch document\) \(Just 1\)/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: drafts }), { text: "No errors or warnings", isError: false });

  // The first field's argument, and an access of the field in an argument that goes with it
  const document = await remove(4, "document");
  assert.equal(document.isError, false, document.text);
  assert.match(text(sketches), /^full =\n    Sketch 2$/m);
  assert.match(text(sketches), /^partial =\n    \(\\document2 _ -> Sketch\) 1$/m);
  assert.match(text(drafts), /^draft =\n    S\.Sketch\n        4$/m);
  assert.match(text(drafts), /^later =\n    Maybe\.map3 \(\\document _ -> S\.Sketch\) \(Just 1\)/m);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: drafts }), { text: "No errors or warnings", isError: false });
});

test("an extensible record of the alias's fields follows a rename, and becomes its variable without its only field", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Stamps.elm");
  const lines = [
    ...["module Stamps exposing (Stamp, stamp)", "", ""],
    ...["type alias Stamp =", "    { bornAt : Int", "    , label : String", "    }", "", ""],
    // age has no annotation, and stamp alone calls it
    ...["age : { a | bornAt : Int } -> Int", "age record =", "    record.bornAt", "", ""],
    ...["older value =", "    value.bornAt + 1", "", ""],
    ...["stamp : Stamp -> Int", "stamp value =", "    age value + older value", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });
  const text = () => readFileSync(file, "utf-8");

  const renamed = await callTool(client, "elm_rename_field", { file_path: file, line: 4, character: 6, old_name: "bornAt", newName: "createdAt" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.equal(text(), lines.join("\n").replaceAll("bornAt", "createdAt"));

  const removed = await callTool(client, "elm_remove_field", { file_path: file, line: 4, character: 6, field_name: "createdAt" });
  assert.equal(removed.isError, false, removed.text);
  const todo = '(Debug.todo "FIXME: Field Removal: createdAt")';
  assert.equal(
    text(),
    lines
      .join("\n")
      .replace("    { bornAt : Int\n    , label : String", "    { label : String")
      .replace("age : { a | bornAt : Int } -> Int", "age : a -> Int")
      .replace("record.bornAt", todo)
      .replace("value.bornAt", todo),
  );
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a field is not taken for one of another alias where the record's type is unknown", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Stamps.elm");
  // Session and Handoff both have a createdAt. stamp has no type signature, so what its lambda
  // updates is unknown, and it is a Handoff where it is called.
  const lines = [
    ...["module Stamps exposing (Handoff, Session, mint, stamp, stamped)", "", ""],
    ...["type alias Session =", "    { email : String", "    , createdAt : Int", "    , lastUsedAt : Int", "    }", "", ""],
    ...["type alias Handoff =", "    { email : String", "    , createdAt : Maybe Int", "    }", "", ""],
    ...["mint : String -> Int -> Session", "mint email now =", "    { email = email, createdAt = now, lastUsedAt = now }", "", ""],
    ...["stamp now handoffs =", "    List.map (\\handoff -> { handoff | createdAt = Just now }) handoffs", "", ""],
    ...["stamped : List Handoff", "stamped =", '    stamp 1 [ { email = "a", createdAt = Nothing } ]', ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });
  const text = () => readFileSync(file, "utf-8");

  const renamed = await callTool(client, "elm_rename_field", { file_path: file, line: 5, character: 6, old_name: "createdAt", newName: "bornAt" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.equal(text(), lines.join("\n").replace("    , createdAt : Int", "    , bornAt : Int").replace("createdAt = now", "bornAt = now"));
  const removed = await callTool(client, "elm_remove_field", { file_path: file, line: 5, character: 6, field_name: "bornAt" });
  assert.equal(removed.isError, false, removed.text);
  assert.equal(text(), lines.join("\n").replace("    , createdAt : Int\n", "").replace(", createdAt = now", ""));
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

test("a removed field leaves each record laid out as it was", async (t) => {
  const project = copyFixture(t);
  const file = join(project, "src/Points.elm");
  const lines = [
    ...["module Points exposing (Point, height, lift, origin, shift, sum)", "", ""],
    ...["type alias Point =", "    { x : Int -- across", "    , y : Int -- down", "    , z : Int", "    }", "", ""],
    ...["origin : Point", "origin =", "    { x = 0, y = 0, z = 0 }", "", ""],
    ...["lift : Point -> Point", "lift point =", "    { point | y = 1 }", "", ""],
    ...["shift : Point -> Point", "shift point =", "    { point", "        | x = 1", "        , y = 2", "    }", "", ""],
    ...["height : Point -> Int", "height { y } =", "    0", "", ""],
    ...["sum : Point -> Int", "sum { x, y, z } =", "    x + z", ""],
  ];
  writeFileSync(file, lines.join("\n"));
  const client = await connect(t, { cwd: project });

  const removed = await callTool(client, "elm_remove_field", { file_path: file, line: 5, character: 6, field_name: "y" });
  assert.equal(removed.isError, false, removed.text);
  // The line of the field goes with its comment, an update of the field alone leaves the record it
  // updates, and a pattern of the field alone becomes _
  const left = lines
    .join("\n")
    .replace("    , y : Int -- down\n", "")
    .replace("{ x = 0, y = 0, z = 0 }", "{ x = 0, z = 0 }")
    .replace("    { point | y = 1 }", "    point")
    .replace("        , y = 2\n", "")
    .replace("height { y } =", "height _ =")
    .replace("sum { x, y, z } =", "sum { x, z } =");
  assert.equal(readFileSync(file, "utf-8"), left);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: file }), { text: "No errors or warnings", isError: false });
});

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
  mkdirSync(join(project, "tests/Support"), { recursive: true });
  const support = join(project, "tests/Support/Fake.elm");
  writeFileSync(support, "module Support.Fake exposing (fake)\n\n\nfake =\n    1\n");
  const supported = await callTool(client, "elm_rename_file", { file_path: support, new_name: "Stub.elm" });
  assert.equal(supported.isError, false, supported.text);
  assert.match(readFileSync(join(project, "tests/Support/Stub.elm"), "utf-8"), /^module Support\.Stub exposing /);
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
  const renamed = await callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: "formatName", newName: "shout" });
  assert.equal(renamed.isError, false, renamed.text);
  assert.ok(renamed.text.includes(`${utils}:`), renamed.text);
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

    const renamed = await callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name: "formatName", newName: "shout" });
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

  const renamed = await callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name: "formatName", newName: "shout" });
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
  const renamed = await callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name: "formatName", newName: "shout" });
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
  mkdirSync(join(project, "tests"));
  const utilsTest = join(project, "tests/UtilsTest.elm");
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

  const renamed = await callTool(client, "elm_rename_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 6,
    character: 0,
    old_name: "formatName",
    newName: "shout",
  });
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
  assert.ok((await usesOfFormatName(client)).text.startsWith(`Cannot read ${elmJson}: `));
  // There and not readable as text is no missing elm.json, whose modules would be looked for in src
  writeFileSync(elmJson, Buffer.from([0xff, 0xfe]));
  assert.equal((await usesOfFormatName(client)).text, `Cannot read ${elmJson}: stream did not contain valid UTF-8.`);
  writeFileSync(elmJson, sound);
  assert.deepEqual(await usesOfFormatName(client), found);
});

test("while a source file cannot be read every tool says so, and the file is indexed once it can", async (t) => {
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
  const rename = (client, from, to) =>
    callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: from, newName: to });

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

test("while a directory of sources cannot be listed every tool says so", { skip: asRoot }, async (t) => {
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const hidden = join(project, "src/Hidden");
  const deep = join(hidden, "Deep.elm");
  mkdirSync(hidden);
  writeFileSync(deep, "module Hidden.Deep exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n");
  const rename = (client, from, to) =>
    callTool(client, "elm_rename_function", { file_path: utils, line: 6, character: 0, old_name: from, newName: to });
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
  const move = (target) =>
    callTool(client, "elm_move_function", { file_path: at("Utils.elm"), line: 6, character: 0, function_name: "formatName", target_module: at(target) });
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
  // A template in a string, with a line that reads like an import in the first column and one that is
  // indented. page calls title, which moves, so Templates imports it.
  const page = ["page : String", "page =", '    """', "import Html exposing (text)", "    import Html.Attributes", '"""', "        ++ title"];
  writeFileSync(at("Templates.elm"), ["module Templates exposing (page, title)", "", "", ...page, "", "", "title : String", "title =", '    "Title"', ""].join("\n"));
  writeFileSync(at("Told.elm"), "module Told exposing (told)\n\n\ntold : Int\ntold =\n    0\n");
  writeFileSync(at("Main.elm"), readFileSync(at("Main.elm"), "utf-8").replace("import Browser\n", "import Browser\nimport Templates\nimport Told\n"));
  const client = await connect(t, { cwd: project });

  const moved = await callTool(client, "elm_move_function", { file_path: at("Templates.elm"), line: 12, character: 0, function_name: "title", target_module: at("Told.elm") });
  assert.equal(moved.isError, false, moved.text);
  const left = readFileSync(at("Templates.elm"), "utf-8");
  assert.ok(left.startsWith(["module Templates exposing (page)", "", "import Told exposing (title)", "", "", ...page, ""].join("\n")), left);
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
  // No import, and a doc comment that belongs to the first declaration and not to the module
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
  assert.deepEqual(first.text.split("\n").slice(3), [...lists, "- Updated imports in 4 other file(s)."]);
  top("Words.elm", [...once, "module Words exposing", "    ( Kind(..)", "    , whisper {- , quiet ( -}", "    )", "", "import Text exposing (shout)", "", "{- The words."]);
  top("Text.elm", ["module Text exposing", "    ( Case(..) -- every case (for now), and more", "    , lower {- ) -}", "    , shout", "    )"]);
  // An import that exposed nothing else stays, since its file can name the module by itself
  top("Reader.elm", ["module Reader exposing (read)", "", "import Text exposing (Case(..), lower, shout)", "import Words exposing (Kind(..))", ""]);
  top("Keeper.elm", ["module Keeper exposing (kept)", "", "import Text exposing (..)", "import Words", ""]);
  top("Aliased.elm", ["module Aliased exposing (loud)", "", "import Text exposing (shout)", "import Words as W", ""]);
  top("Twice.elm", ["module Twice exposing (twice)", "", "import Text exposing (shout)", "import Words exposing (Kind(..))", "import Words", ""]);
  assert.equal(text("Gen.elm"), page.join("\n") + "\n");
  // Words imports Text by now. It calls the second function nowhere, so that one joins no import of it.
  const last = await move("Words.elm", "whisper");
  assert.equal(last.isError, false, last.text);
  top("Words.elm", [...once, "module Words exposing", "    ( Kind(..)", "    )", "", "import Text exposing (shout)", "", "{- The words."]);
  top("Text.elm", ["module Text exposing", "    ( Case(..) -- every case (for now), and more", "    , lower {- ) -}", "    , shout", "    , whisper", "    )"]);

  // A list on one line, with the parentheses of another item in front of the name and one more in a comment.
  // The comment stays where it is in both lists: the name leaves the one in front of it, and joins the other
  // behind the last name
  const behind = await move("Solo.elm", "only", "Note.elm");
  assert.equal(behind.isError, false, behind.text);
  top("Solo.elm", ["module Solo exposing (Flag(..) {- ) -})", "", ""]);
  top("Note.elm", ["module Note exposing (keep, only {- ) -}) -- ("]);
  assert.deepEqual(await callTool(client, "elm_diagnostics", { file_path: at("Main.elm") }), { text: "No errors or warnings", isError: false });

  // A list cannot be empty, so the only name in one stays, and the answer says so
  const only = await move("One.elm", "single");
  assert.deepEqual(only.text.split("\n").slice(3), [
    '- Left "single" in source module\'s exposing list, where it is the only name. A list cannot be empty, so change it yourself',
    lists[1],
    "- Updated imports in 0 other file(s).",
  ]);
  // single was all that One declared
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
  top("Closed.elm", ["module Closed exposing", "    ( near", "     )", "", ""]);
  // And the first name leaves the comment in front of the next one
  assert.equal((await move("Front.elm", "ahead")).isError, false);
  top("Front.elm", ["module Front exposing ({- then -} behind)", "", ""]);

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

  // The first import of a module goes above the doc comment of its first declaration. In Doc, Legal, Noted and
  // Stamp, the function that stays calls the one that moves, which the module then imports.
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
    assert.match(moved.text, /- Updated imports in 1 other file\(s\)\.$/);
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
  // étés calls the three functions that move, so Shapes imports each of them from where it goes
  const etes = ["étés : Int", "étés =", "    String.length (describe keep) + apart"];
  const rest = ["", "", "-- SECTION", "", "", ...keep, "", "", ...etes, "", "", ...apart, ...kinds];
  writeFileSync(at("Shapes.elm"), ["module Shapes exposing (describe, keep, étés, apart)", "", "{-| Shapes.", "-}", "", "", ...describe, ...rest].join("\n"));
  writeFileSync(at("Told.elm"), "module Told exposing (told)\n\n\ntold : Int\ntold =\n    0\n");
  writeFileSync(at("Tail.elm"), "module Tail exposing (head, tail)\n\n\nhead : Int\nhead =\n    tail\n\n\ntail : Int\ntail =\n    2\n");
  // Neither has an import. The one doc comment of First stands right above its first function, and
  // the one of Lone apart from it, which makes it the module's. In each module, second calls the
  // function that moves, which the module then imports.
  const second = (first) => ["", "", "second : Int", "second =", `    ${first}`, ""];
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
  // three calls the functions that move out of Laid, so Laid imports each of them from where it goes
  write("Laid.elm", ["module Laid exposing (one, rounded, three, two)", ...number("one", 1), ...rounded, ...number("two", 2), ...number("three", "List.sum (one :: two :: rounded 3)")]);
  // A file in the middle of an edit, with a string that is left open. The parser ends that declaration on the
  // type signature of the next one, which stays without it and without its doc comment.
  const open = ["", "", "open : String", "open =", '    "left open'];
  write("Edited.elm", ["module Edited exposing (..)", ...number("one", 1), ...open, ...number("two", "three"), ...number("three", 3)]);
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
  write("Cut.elm", ["module Cut exposing (..)", ...cut, ...rest, ...number("two", "cut 1")]);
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
  assert.equal(text("Edited.elm"), ["module Edited exposing (..)", "", "import Told exposing (three)", ...number("one", 1), ...open, ...number("two", "three"), ""].join("\n"));
  // A function above such lines goes as far as the parser read it, and the rest of its body stays behind
  assert.equal((await move("Cut.elm", "cut", "cut number =")).isError, false);
  assert.ok(text("Told.elm").endsWith(`\n\n${cut.slice(2).join("\n")}\n`), text("Told.elm"));
  assert.equal(text("Cut.elm"), ["module Cut exposing (..)", "", "import Told exposing (cut)", "", "", ...rest, ...number("two", "cut 1"), ""].join("\n"));

  // elm-format lays the case out as the parser knows it
  assert.equal((await callTool(client, "elm_format", { file_path: at("Laid.elm") })).isError, false);
  assert.equal((await move("Laid.elm", "two")).isError, false);
  assert.ok(text("Told.elm").endsWith(moved("two", 2)), text("Told.elm"));
  assert.equal((await move("Laid.elm", "rounded", "rounded number =")).isError, false);
  assert.match(text("Laid.elm"), /^module Laid exposing \(three\)\n\nimport Told exposing \(one, two, rounded\)\n\n\n\{-\| The number three\.\n/);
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

  const moved = await callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 6,
    character: 0,
    function_name: "formatName",
    target_module: join(project, "src/Types.elm"),
  });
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

  const moved = await callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 6,
    character: 0,
    function_name: "formatName",
    target_module: join(project, "src/Types.elm"),
  });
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
      const moved = await callTool(client, "elm_move_function", {
        file_path: join(project, "src/Utils.elm"),
        line: 6,
        character: 0,
        function_name: "formatName",
        target_module: join(project, "src", target),
      });
      return { moved, before, after: sourcesOf(project) };
    };
    const body = /^formatName name =\n    String\.toUpper name$/m;

    // The target under its other name is the target. Written as another file, it was put back
    // as it had been, with a new import, and the function was in no file. Types imports nothing
    // of Utils, which still calls the function and imports it from there.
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
  mkdirSync(join(project, "tests"));
  const locked = join(project, "tests/Locked.elm");
  writeFileSync(locked, "module Locked exposing (..)\n");
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);
  const move = () =>
    callTool(client, "elm_move_function", {
      file_path: join(project, "src/Utils.elm"),
      line: 6,
      character: 0,
      function_name: "formatName",
      target_module: join(project, "src/Types.elm"),
    });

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
    const rename = () =>
      callTool(client, "elm_rename_function", {
        file_path: join(project, "src/Utils.elm"),
        line: 6,
        character: 0,
        old_name: "formatName",
        newName: "shout",
      });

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
  const linked = join(project, "tests/Linked.elm");
  mkdirSync(vault);
  mkdirSync(join(project, "tests"));
  writeFileSync(join(vault, "Linked.elm"), "module Linked exposing (..)\n\nimport Utils exposing (formatName)\n");
  symlinkSync(join(vault, "Linked.elm"), linked);
  const client = await connect(t, { cwd: project });
  const before = sourcesOf(project);

  chmodSync(vault, 0o000);
  try {
    const moved = await callTool(client, "elm_move_function", {
      file_path: join(project, "src/Utils.elm"),
      line: 6,
      character: 0,
      function_name: "formatName",
      target_module: join(project, "src/Types.elm"),
    });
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
  const rename = (from, to) =>
    callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name: from, newName: to });

  const renamed = await rename("formatName", "shout");
  assert.match(renamed.text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.equal(readFileSync(consumer, "utf-8"), text.replaceAll("formatName", "shout"));
  // The file has one name in the index, so a second rename finds each use once
  assert.match((await rename("shout", "formatName")).text, /Applied 8 edit\(s\) in 3 file\(s\)/);
  assert.equal(readFileSync(consumer, "utf-8"), text);

  // A function that moves to another module is imported from there in the shared directory too
  const moved = await callTool(client, "elm_move_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 6,
    character: 0,
    function_name: "formatName",
    target_module: join(project, "src/Types.elm"),
  });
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
  assert.equal((await inProject.listTools()).tools.length, LISTED.length);

  // elm.json one level down, as in repo/client/elm.json
  const monorepo = dirname(copyFixture(t, "client"));
  const inMonorepo = await connect(t, { args: ["--elm-projects-only"], cwd: monorepo });
  assert.equal((await inMonorepo.listTools()).tools.length, LISTED.length);
});

// The tools that never write: the one that the server lists, and those that it runs as its actions
const READ_ONLY_TOOLS = ["elm_query"];
const READ_ONLY_ACTIONS = [
  "elm_code_actions",
  "elm_definition",
  "elm_diagnostics",
  "elm_notify_file_changed",
  "elm_prepare_add_variant",
  "elm_prepare_remove_field",
  "elm_prepare_remove_variant",
  "elm_references",
  "elm_symbols",
];

test("every tool names the file whose project its call belongs to", () => {
  // A call waits its turn among the calls for its project, which is found from one of these arguments
  for (const tool of tools) {
    assert.ok(PATH_ARGUMENTS.some((name) => name in tool.input), `${tool.name} takes none of ${PATH_ARGUMENTS.join(", ")}`);
  }
  // A tool that runs others finds it in the arguments of the one it runs
  for (const tool of dispatchers) {
    assert.deepEqual(tool.argumentsOf({ action: "symbols", params: { file_path: "/p/src/A.elm" } }), { file_path: "/p/src/A.elm" }, tool.name);
  }
  assert.deepEqual(
    tools.filter((tool) => tool.readOnly).map((tool) => tool.name).sort(),
    READ_ONLY_ACTIONS
  );
});

test("every tool tells the harness whether it writes", async (t) => {
  const client = await connect(t, { cwd: copyFixture(t) });
  const { tools } = await client.listTools();

  assert.deepEqual(tools.map((tool) => tool.name).sort(), [...LISTED].sort());
  for (const tool of tools) {
    assert.ok(tool.title, `${tool.name} has a title`);
    // Only the compiler reaches the network, to fetch packages it does not have yet, and elm_query runs it
    assert.equal(tool.annotations.openWorldHint, tool.name === "elm_query", `${tool.name} and the network`);
    assert.equal(
      tool.annotations.destructiveHint,
      !tool.annotations.readOnlyHint,
      `${tool.name} is either read-only or able to overwrite files`
    );
  }
  const readOnly = tools.filter((tool) => tool.annotations.readOnlyHint).map((tool) => tool.name);
  assert.deepEqual(readOnly.sort(), READ_ONLY_TOOLS);
});

test("--read-only leaves out every tool that writes", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { args: ["--read-only"], cwd: project });

  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name).sort(), READ_ONLY_TOOLS);

  const rename = await callTool(client, "elm_rename_function", {
    file_path: join(project, "src/Utils.elm"),
    line: 16,
    character: 0,
    old_name: "helper",
    newName: "assist",
  });
  assert.deepEqual(rename, { text: "MCP error -32602: Tool elm_rename_function not found", isError: true });
  // A tool that is left out is not found before its arguments are looked at
  assert.deepEqual(await callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm") }), rename);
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

test("arguments that do not fit the schema and a tool that is not offered are answered as the SDK answers them", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const types = join(project, "src/Types.elm");
  const invalid = (tool, issues) => ({
    text: `MCP error -32602: Input validation error: Invalid arguments for tool ${tool}: ${JSON.stringify(issues, null, 2)}`,
    isError: true,
  });

  assert.deepEqual(
    await callTool(client, "elm_rename_function", { file_path: types, line: 0, character: 0, old_name: "x" }),
    invalid("elm_rename_function", [{ expected: "string", code: "invalid_type", path: ["newName"], message: "Invalid input: expected string, received undefined" }])
  );
  assert.deepEqual(
    await callTool(client, "elm_definition", { file_path: types, line: 1.5, character: 0 }),
    invalid("elm_definition", [
      { expected: "int", format: "safeint", code: "invalid_type", path: ["line"], message: "Invalid input: expected int, received number" },
    ])
  );
  // No arguments at all are no empty set of arguments
  assert.deepEqual(
    await callTool(client, "elm_symbols", undefined),
    invalid("elm_symbols", [{ expected: "object", code: "invalid_type", path: [], message: "Invalid input: expected object, received undefined" }])
  );
  assert.deepEqual(await callTool(client, "elm_nope", { file_path: types }), {
    text: "MCP error -32602: Tool elm_nope not found",
    isError: true,
  });
  // An argument the tool does not take is dropped
  const symbols = await callTool(client, "elm_symbols", { file_path: types, extra: 1 });
  assert.deepEqual(symbols, { text: (await callTool(client, "elm_symbols", { file_path: types })).text, isError: false });
});

test("a module stays in the index while its file is there, whatever the server is told about a move", async (t) => {
  const project = copyFixture(t);
  const client = await connect(t, { cwd: project });
  const main = join(project, "src/Main.elm");
  const rename = (from, to) =>
    callTool(client, "elm_rename_function", { file_path: join(project, "src/Utils.elm"), line: 6, character: 0, old_name: from, newName: to });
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
