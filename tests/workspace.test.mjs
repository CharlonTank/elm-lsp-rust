/**
 * File URIs and the writing of edits.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import fs, { existsSync, mkdirSync, readFileSync, writeFileSync } from "fs";
import { syncBuiltinESMExports } from "module";
import { dirname, join } from "path";
import { workFor } from "../mcp-wrapper/cancellation.mjs";
import { ToolError } from "../mcp-wrapper/errors.mjs";
import { ElmLspClient, stopClients } from "../mcp-wrapper/lsp-client.mjs";
import { tools } from "../mcp-wrapper/tools.mjs";
import { applyWorkspaceEdit, projectDirectories, toFileUri } from "../mcp-wrapper/workspace.mjs";
import { copyFixture, tempDir } from "./support.mjs";

// A language server as a change of files needs it, where nobody else writes any
const quiet = (notifyFilesChanged = async () => {}) => ({ changedOnDisk: async () => [], notifyFilesChanged });

test("the wrapper spells a file URI exactly as the language server does", async (t) => {
  // Every printable ASCII character a directory name can hold, and some that are not ASCII
  const ascii = Array.from({ length: 95 }, (_, i) => String.fromCharCode(32 + i)).filter((c) => c !== "/");
  const project = copyFixture(t, `${ascii.join("")} é 日本 🌳`);
  const [main, utils] = [join(project, "src/Main.elm"), join(project, "src/Utils.elm")];
  const client = new ElmLspClient(project);
  t.after(() => client.stop());
  await client.start();
  await client.openDocument(toFileUri(utils), readFileSync(utils, "utf-8"));

  // formatName is defined in Utils.elm and used in Main.elm. The server names
  // Main.elm from its own index and Utils.elm as the wrapper opened it.
  const { changes } = await client.executeCommand("elm.renameFunction", [toFileUri(utils), 6, 0, "shout"]);
  assert.deepEqual(Object.keys(changes).sort(), [toFileUri(main), toFileUri(utils)].sort());
});

test("the files that a refactoring writes reach the language server's index", async (t) => {
  const project = copyFixture(t);
  const [main, utils] = [join(project, "src/Main.elm"), join(project, "src/Utils.elm")];
  const client = new ElmLspClient(project);
  t.after(() => client.stop());
  await client.start();
  await client.openDocument(toFileUri(utils), readFileSync(utils, "utf-8"));

  const { changes } = await client.executeCommand("elm.renameFunction", [toFileUri(utils), 6, 0, "shout"]);
  const sent = [];
  const execute = client.executeCommand.bind(client);
  client.executeCommand = (command, args) => {
    sent.push([command, args[0].map?.((file) => file.uri ?? toFileUri(file)).sort()]);
    return execute(command, args);
  };
  const applied = await applyWorkspaceEdit(changes, client, project);
  assert.deepEqual(applied.map(({ path }) => path).sort(), [main, utils].sort());
  // Both files in one message
  const both = [toFileUri(main), toFileUri(utils)].sort();
  assert.deepEqual(sent, [["elm.changedOnDisk", both], ["elm.filesChanged", both]]);

  // The open file's symbols and the index of the other file have the new text
  const symbols = (await client.getSymbols(toFileUri(utils))).map((symbol) => symbol.name);
  assert.ok(symbols.includes("shout") && !symbols.includes("formatName"), symbols.join(", "));
  const leftovers = await client.executeCommand("elm.leftovers", ["formatName"]);
  assert.equal(leftovers.codeCount, 0);
});

test("an edit listed under two spellings of one file is applied once", async (t) => {
  const root = join(tempDir(t), "a~b");
  mkdirSync(root);
  const file = join(root, "Main.elm");
  writeFileSync(file, "old = 1\nmain = old\n");
  const told = [];
  const client = quiet(async (files) => told.push(...files.map(([filePath]) => toFileUri(filePath))));
  const rename = (line, character) => ({
    range: { start: { line, character }, end: { line, character: character + 3 } },
    newText: "fresh",
  });

  const applied = await applyWorkspaceEdit(
    {
      [toFileUri(file)]: [rename(0, 0), rename(1, 7)],
      [toFileUri(file).replace("~", "%7E")]: [rename(1, 7), rename(0, 0)],
    },
    client,
    root
  );

  // Applied twice, the second pass would overwrite text the first one moved
  assert.equal(readFileSync(file, "utf-8"), "fresh = 1\nmain = fresh\n");
  assert.deepEqual(applied, [{ path: file, edits: 2 }]);
  assert.deepEqual(told, [toFileUri(file)]);
});

test("a change that names a file outside the project, or one that is gone, changes no file", async (t) => {
  const root = join(tempDir(t), "app");
  mkdirSync(join(root, "src"), { recursive: true });
  writeFileSync(join(root, "elm.json"), JSON.stringify({ "source-directories": ["src", "../shared"] }));
  const inside = join(root, "src/Main.elm");
  const outside = join(dirname(root), "elsewhere/Other.elm");
  mkdirSync(dirname(outside));
  writeFileSync(inside, "old = 1\n");
  writeFileSync(outside, "old = 1\n");
  const client = quiet(async () => assert.fail("no file was to be changed"));
  const rename = [{ range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } }, newText: "fresh" }];
  const apply = (...files) => applyWorkspaceEdit(Object.fromEntries(files.map((file) => [toFileUri(file), rename])), client, root);

  assert.deepEqual(projectDirectories(root), [root, join(root, "src"), join(dirname(root), "shared")]);
  await assert.rejects(apply(inside, outside), (error) => {
    assert.ok(error instanceof ToolError);
    assert.equal(error.message, `The change reaches ${outside}, outside the project and the source directories of its elm.json, so no file was changed.`);
    return true;
  });
  // A file the index still names, though it is no longer there
  const gone = join(root, "src/Gone.elm");
  await assert.rejects(apply(inside, gone), (error) => error instanceof ToolError && error.message.startsWith(`Cannot read ${gone}, so no file was changed. `));
  assert.equal(readFileSync(inside, "utf-8"), "old = 1\n");
  assert.equal(readFileSync(outside, "utf-8"), "old = 1\n");
});

test("the server has time for other calls while it reads and writes the files of a large change", async (t) => {
  const root = tempDir(t);
  const files = Array.from({ length: 200 }, (_, i) => join(root, `Module${i}.elm`));
  for (const file of files) writeFileSync(file, "old = 1\n");
  const client = quiet();
  const rename = { range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } }, newText: "fresh" };

  let turns = 0;
  const count = () => {
    turns++;
    next = setImmediate(count);
  };
  let next = setImmediate(count);
  t.after(() => clearImmediate(next));
  const applied = await applyWorkspaceEdit(Object.fromEntries(files.map((file) => [toFileUri(file), [rename]])), client, root);

  assert.deepEqual(applied, files.map((path) => ({ path, edits: 1 })));
  for (const file of files) assert.equal(readFileSync(file, "utf-8"), "fresh = 1\n");
  assert.ok(turns > 10, `${turns} turns of the event loop`);
});

// What a call says that was cancelled, though nobody listens any more
const CANCELLED = new ToolError("The call was cancelled, so no file was changed.");

test("edits that arrive after their call was cancelled are not written", async (t) => {
  const file = join(tempDir(t), "Main.elm");
  writeFileSync(file, "old = 1\n");
  const client = quiet(async () => assert.fail("no file was to be changed"));
  const rename = { range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } }, newText: "fresh" };
  const harness = new AbortController();
  const call = workFor(harness.signal, async () => {
    // The language server works the edits out, and the harness gives up in the meantime
    await new Promise(setImmediate);
    return applyWorkspaceEdit({ [toFileUri(file)]: [rename] }, client, dirname(file));
  });

  harness.abort();
  await assert.rejects(call, CANCELLED);
  assert.equal(readFileSync(file, "utf-8"), "old = 1\n");
});

test("a diagram that arrives after its call was cancelled is not written", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const { run } = tools.find((tool) => tool.name === "elm_generate_erd");
  const harness = new AbortController();
  const call = workFor(harness.signal, () => run({ file_path: join(project, "src/Types.elm"), type_name: "User" }));

  harness.abort();
  await assert.rejects(call, CANCELLED);
  assert.equal(existsSync(join(project, "erd.mmd")), false);
});

test("a move looks each file up a few times, however many files use the function", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const at = (name) => join(project, "src", `${name}.elm`);
  const consumers = Array.from({ length: 40 }, (_, i) => `Consumer${i}`);
  for (const name of consumers) {
    writeFileSync(at(name), `module ${name} exposing (loud)\n\nimport Utils exposing (formatName)\n\n\nloud =\n    formatName\n`);
  }
  writeFileSync(at("Spare"), "module Spare exposing (spare)\n\n\nspare =\n    0\n");

  const { statSync } = fs;
  const setStatSync = (look) => {
    fs.statSync = look;
    syncBuiltinESMExports();
  };
  t.after(() => setStatSync(statSync));
  let looks = 0;
  setStatSync((...args) => {
    looks++;
    return statSync(...args);
  });

  const { run } = tools.find((tool) => tool.name === "elm_move_function");
  await run({ file_path: at("Utils"), line: 6, function_name: "formatName", target_module: at("Spare") });
  for (const name of consumers) assert.match(readFileSync(at(name), "utf-8"), /^import Spare exposing \(formatName\)$/m);
  assert.ok(looks < 10 * consumers.length, `${looks} looks`);
});
