/**
 * The new texts of the files that a refactoring writes, told to the language
 * server by elm.filesChanged, as many didChange notifications would tell them.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync, writeFileSync } from "fs";
import { join } from "path";
import { ToolError } from "../mcp-wrapper/errors.mjs";
import { ElmLspClient, FILES_CHANGED_MAX_BYTES } from "../mcp-wrapper/lsp-client.mjs";
import { applyWorkspaceEdit, toFileUri } from "../mcp-wrapper/workspace.mjs";
import { copyFixture } from "./support.mjs";

// Files that a project gets before its language server starts
const ALPHA = "module Alpha exposing (a)\n\n\na =\n    1\n";
const BETA = "module Beta exposing (b)\n\n\nb =\n    2\n";

async function started(t, project) {
  writeFileSync(join(project, "src/Alpha.elm"), ALPHA);
  writeFileSync(join(project, "src/Beta.elm"), BETA);
  const client = new ElmLspClient(project);
  t.after(() => client.stop());
  await client.start();
  return client;
}

// What the server answers about the files: their symbols, the references of
// each symbol and the leftovers of each name, with the project's path left out
async function stateOf(client, project, paths, names) {
  const answers = [];
  for (const path of paths) {
    const uri = toFileUri(join(project, path));
    const symbols = await client.getSymbols(uri);
    answers.push(symbols);
    for (const symbol of symbols ?? []) {
      const { line, character } = symbol.location.range.start;
      answers.push(await client.getReferences(uri, line, character));
    }
  }
  for (const name of names) answers.push(await client.executeCommand("elm.leftovers", [name]));
  return JSON.stringify(answers).replaceAll(toFileUri(project), "<project>");
}

// The changes told by elm.filesChanged to one copy of the fixture and by
// didChange to another give the same answers
async function assertLikeDidChange(t, changes, names) {
  const [batched, notified] = [copyFixture(t, "batched"), copyFixture(t, "notified")];
  const [byBatch, byNotification] = [await started(t, batched), await started(t, notified)];
  const sent = [];
  const execute = byBatch.executeCommand.bind(byBatch);
  byBatch.executeCommand = (command, args) => {
    sent.push([command, args[0]?.length]);
    return execute(command, args);
  };

  const files = changes.map(([path, text]) => [join(batched, path), text]);
  for (const [path, text] of files) writeFileSync(path, text);
  await byBatch.notifyFilesChanged(files);
  for (const [path, text] of changes) {
    writeFileSync(join(notified, path), text);
    byNotification.sendNotification("textDocument/didChange", {
      textDocument: { uri: toFileUri(join(notified, path)), version: 1 },
      contentChanges: [{ text }],
    });
  }

  const paths = [...new Set(changes.map(([path]) => path)), "src/Main.elm"];
  assert.equal(await stateOf(byBatch, batched, paths, names), await stateOf(byNotification, notified, paths, names));
  return sent.filter(([command]) => command === "elm.filesChanged");
}

test("a file changed twice in one message ends as the second text", async (t) => {
  const utils = readFileSync(join(copyFixture(t, "read"), "src/Utils.elm"), "utf-8");
  const sent = await assertLikeDidChange(
    t,
    [
      ["src/Utils.elm", utils.replaceAll("formatName", "shout")],
      ["src/Utils.elm", utils.replaceAll("formatName", "whisper")],
    ],
    ["formatName", "shout", "whisper"]
  );
  assert.deepEqual(sent, [["elm.filesChanged", 2]]);
});

test("two files that swap their module names, and a file that does not parse", async (t) => {
  await assertLikeDidChange(
    t,
    [
      ["src/Alpha.elm", BETA],
      ["src/Beta.elm", ALPHA],
      ["src/Types.elm", "module Types exposing (..)\n\ntype alias = (\n"],
    ],
    ["a", "b", "Alpha", "Beta", "User"]
  );
});

test("a large change goes in messages of FILES_CHANGED_MAX_BYTES at most, in its order", async (t) => {
  // Each file takes a little under half of a message, counted in UTF-8 bytes
  const padding = (fill) => `-- ${fill.repeat(Math.floor((FILES_CHANGED_MAX_BYTES * 0.45) / Buffer.byteLength(fill)))}\n`;
  const sent = await assertLikeDidChange(
    t,
    [
      ["src/Alpha.elm", `${ALPHA}${padding("界")}`],
      ["src/Beta.elm", `${BETA}${padding("b")}`],
      ["src/Alpha.elm", `${ALPHA.replace("a =", "a =\n    0 +")}${padding("a")}`],
    ],
    ["a", "b"]
  );
  assert.deepEqual(sent, [
    ["elm.filesChanged", 2],
    ["elm.filesChanged", 1],
  ]);
});

// A client whose server answers each command with `answer`, and which keeps
// the notifications it would send
function standIn(answer) {
  const client = new ElmLspClient("/nowhere");
  const notifications = [];
  client.sendRequest = async (method, { command }) => answer(command);
  client.sendNotification = (method, params) => notifications.push([method, params.textDocument.uri]);
  return { client, notifications };
}

test("a server that does not know elm.filesChanged is told by didChange", async () => {
  const { client, notifications } = standIn(() => ({ error: "Unknown command: elm.filesChanged" }));
  await client.notifyFilesChanged([
    ["/nowhere/src/A.elm", "module A exposing (..)\n"],
    ["/nowhere/src/B.elm", "module B exposing (..)\n"],
  ]);
  assert.deepEqual(notifications, [
    ["textDocument/didChange", toFileUri("/nowhere/src/A.elm")],
    ["textDocument/didChange", toFileUri("/nowhere/src/B.elm")],
  ]);
  assert.equal(client.knowsFilesChanged, false);
});

test("written files stay written and reported where the server cannot be told of them", async (t) => {
  const project = copyFixture(t);
  const main = join(project, "src/Main.elm");
  const { client } = standIn((command) => {
    if (command === "elm.changedOnDisk") return { changed: [] };
    throw new ToolError("Request workspace/executeCommand timed out");
  });
  const before = readFileSync(main, "utf-8");
  const at = before.indexOf("formatName");
  const line = before.slice(0, at).split("\n").length - 1;
  const character = at - before.lastIndexOf("\n", at) - 1;
  const rename = { range: { start: { line, character }, end: { line, character: character + "formatName".length } }, newText: "shout" };

  const applied = await applyWorkspaceEdit({ [toFileUri(main)]: [rename] }, client, project);
  assert.deepEqual(applied, [{ path: main, edits: 1 }]);
  assert.equal(readFileSync(main, "utf-8"), before.replace("formatName", "shout"));
  assert.equal(client.indexSynced, false);
});

test("elm.filesChanged keeps let-bound document symbols consistent with didOpen", async (t) => {
  const project = copyFixture(t);
  const client = await started(t, project);
  const path = join(project, "src/Utils.elm");
  const uri = toFileUri(path);
  const withLet = "module Utils exposing (outer)\n\nouter x =\n    let\n        inner y =\n            y + 1\n    in\n    inner x\n";

  await client.openDocument(uri, withLet);
  const before = (await client.getSymbols(uri)).map((s) => s.name);
  assert.deepEqual(before, ["outer", "inner"]);

  await client.notifyFilesChanged([[path, withLet]]);
  const after = (await client.getSymbols(uri)).map((s) => s.name);
  assert.deepEqual(after, before);
});

test("elm.syncWithDisk serves documentSymbol and definition for never-opened files", async (t) => {
  const project = copyFixture(t);
  const client = await started(t, project);
  const otherPath = join(project, "src/Other.elm");
  const aPath = join(project, "src/A.elm");
  const aUri = toFileUri(aPath);
  const otherUri = toFileUri(otherPath);

  writeFileSync(
    otherPath,
    "module Other exposing (inner)\n\ninner : Int -> Int\ninner x =\n    x\n"
  );
  writeFileSync(
    aPath,
    "module A exposing (..)\n\nimport Other exposing (inner)\n\nrefresh =\n    inner 1\n"
  );

  await client.sendRequest("workspace/executeCommand", {
    command: "elm.syncWithDisk",
    arguments: [],
  });

  const symbols = (await client.getSymbols(aUri)).map((s) => s.name);
  assert.deepEqual(symbols, ["refresh"]);

  const def = await client.sendRequest("textDocument/definition", {
    textDocument: { uri: aUri },
    position: { line: 5, character: 4 },
  });
  assert.equal(def?.uri, otherUri);
  assert.equal(def?.range?.start?.line, 3);
});

test("elm.filesChanged serves locate, unreadRanges, variant, and rename queries without didOpen", async (t) => {
  const project = copyFixture(t);
  const client = await started(t, project);
  const path = join(project, "src/Alpha.elm");
  const uri = toFileUri(path);
  const source =
    "module Alpha exposing (Status(..), helper)\n\n\ntype Status\n    = Active\n    | Idle\n\n\nhelper : Status -> Int\nhelper s =\n    case s of\n        Active ->\n            1\n\n        Idle ->\n            0\n";

  writeFileSync(path, source);
  await client.notifyFilesChanged([[path, source]]);

  const located = await client.executeCommand("elm.locate", [uri, "Active", ["variant"], null]);
  assert.equal(located?.matches?.length, 1);

  const unread = await client.executeCommand("elm.unreadRanges", [uri]);
  assert.deepEqual(unread?.ranges, []);

  const prep = await client.executeCommand("elm.prepareRemoveVariant", [uri, 4, 6]);
  assert.equal(prep?.success, true);
  assert.equal(prep?.typeName, "Status");
  assert.equal(prep?.variantName, "Active");

  const renamed = await client.executeCommand("elm.rename", [uri, 9, 0, "statusCode"]);
  assert.equal(renamed?.success, true);
  assert.equal(renamed?.kind, "function");
  assert.equal(renamed?.oldName, "helper");
});
