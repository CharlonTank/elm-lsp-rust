/**
 * The language server client: process lifetime and message framing.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { once } from "node:events";
import { test } from "node:test";
import { readFileSync, rmSync, writeFileSync } from "fs";
import { join } from "path";
import { ANSWER_TIMEOUT_MS, ElmLspClient, ensureClient, IDLE_TIMEOUT_MS, REQUEST_TIMEOUT_MS, serveOneCall, stopClients } from "../mcp-wrapper/lsp-client.mjs";
import { toFileUri } from "../mcp-wrapper/workspace.mjs";
import { copyFixture, installTool, runsUntil, tempDir } from "./support.mjs";

const uriOf = (...segments) => toFileUri(join(...segments));

// A call can wait for others before it sends its request
async function requestSent(client) {
  while (client.pendingRequests.size === 0) await new Promise(setImmediate);
}

// The language servers that start after this compile with this shell script
function compileWith(t, script) {
  const bin = tempDir(t);
  const path = process.env.PATH;
  installTool(bin, "elm", script);
  process.env.PATH = `${bin}:${path}`;
  t.after(() => (process.env.PATH = path));
}

async function symbolNames(client, file) {
  const uri = uriOf(file);
  await client.openDocument(uri, readFileSync(file, "utf-8"));
  return (await client.getSymbols(uri)).map((symbol) => symbol.name);
}

test("concurrent calls for one project share one language server", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);

  const [first, second] = await Promise.all([ensureClient(project), ensureClient(project)]);
  assert.equal(first, second);
});

test("the index of a project is built for the first call that has a use for it", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const uses = (client) => client.executeCommand("elm.leftovers", ["formatName"]);

  const client = await ensureClient(project, { indexed: false });
  assert.match((await uses(client)).error, /not initialized/);
  assert.equal(await ensureClient(project), client);
  assert.ok((await uses(client)).codeCount > 0);
});

test("a new index is compared with the disk, which can change while the project is read", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const client = await ensureClient(project, { indexed: false });
  const sync = () => client.executeCommand("elm.syncWithDisk", []);

  // The counts are those of the comparison
  const first = await sync();
  assert.deepEqual(first, { synced: true, reindexed: true, changed: first.changed, deleted: 0 });
  assert.equal(typeof first.changed, "number");
  rmSync(join(project, "src/Utils.elm"));
  const second = await sync();
  assert.deepEqual(second, { synced: true, reindexed: false, changed: second.changed, deleted: 1 });
});

test("a call whose time runs out while the project is read leaves the index to the next call", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const project = copyFixture(t);
  const client = await ensureClient(project, { indexed: false });

  // A frozen server stands for one that reads a large project on a busy machine
  client.process.kill("SIGSTOP");
  const late = ensureClient(project);
  await requestSent(client);
  t.mock.timers.tick(REQUEST_TIMEOUT_MS);
  await assert.rejects(late, {
    message:
      "The language server did not finish reading the project within 30 seconds, so nothing was done. " +
      "It goes on. Make the same call again: it waits for that work instead of starting over",
  });

  client.process.kill("SIGCONT");
  assert.equal(await ensureClient(project), client);
  assert.ok((await symbolNames(client, join(project, "src/Types.elm"))).includes("defaultUser"));
});

test("each project gets its own language server", async (t) => {
  t.after(stopClients);
  const [one, two] = [copyFixture(t, "one"), copyFixture(t, "two")];

  const clientOne = await ensureClient(one);
  const clientTwo = await ensureClient(two);
  assert.notEqual(clientOne, clientTwo);
  // Starting the second server left the first one running
  assert.equal(await ensureClient(one), clientOne);
  assert.deepEqual(await symbolNames(clientOne, join(one, "src/Types.elm")), [
    "User",
    "defaultUser",
    "Guest",
    "createGuest",
  ]);
});

test("a language server that died is replaced on the next call", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);

  const first = await ensureClient(project);
  const exited = once(first.process, "close");
  first.process.kill();
  await exited;
  await assert.rejects(first.getSymbols(uriOf(project, "src/Types.elm")), /language server has stopped/);

  const second = await ensureClient(project);
  assert.notEqual(second, first);
  assert.equal((await symbolNames(second, join(project, "src/Types.elm"))).length, 4);
});

test("a language server nobody has used for a while is stopped, and the next call starts a new one", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const project = copyFixture(t);

  const first = await ensureClient(project);
  t.mock.timers.tick(IDLE_TIMEOUT_MS - 1);
  // A use shortly before the limit starts the countdown again
  assert.equal(await ensureClient(project), first);
  t.mock.timers.tick(IDLE_TIMEOUT_MS - 1);
  assert.notEqual(first.process, null);

  const exited = once(first.process, "close");
  t.mock.timers.tick(1);
  // The old server has its signal and is not gone yet. A call that arrives now gets a new one.
  const second = await ensureClient(project);
  assert.notEqual(second, first);
  assert.notEqual(second.process, null);

  await exited;
  // The old server's exit leaves the new one in its place
  assert.equal(await ensureClient(project), second);
});

test("a request in flight fails when the language server dies", async (t) => {
  t.after(stopClients);
  const client = await ensureClient(copyFixture(t));

  // Freeze the server first, so it cannot answer before it is killed
  client.process.kill("SIGSTOP");
  const answer = client.getSymbols(uriOf(client.workspaceRoot, "src/Types.elm"));
  client.process.kill("SIGKILL");
  await assert.rejects(answer, /LSP process exited/);
  assert.equal(client.pendingRequests.size, 0);
});

test("a compile that outlasts the wait for an answer says that the compiler goes on", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const project = copyFixture(t);
  const client = await ensureClient(project);
  const main = uriOf(project, "src/Main.elm");

  // A frozen server stands for one whose compiler takes long
  client.process.kill("SIGSTOP");
  const answer = client.getDiagnostics(main);
  await requestSent(client);
  t.mock.timers.tick(REQUEST_TIMEOUT_MS);
  await assert.rejects(answer, {
    message:
      "The Elm compiler did not finish within 30 seconds, so nothing is known about the code yet. " +
      "It goes on, and the other calls for this project are answered meanwhile. " +
      "Make the same call again now or later: it waits for that compiler and then builds what is left",
  });
  assert.equal(client.pendingRequests.size, 0);

  // The same call again waits for that compiler. The late answer settles nothing, and the
  // second call gets its own.
  const again = client.getDiagnostics(main);
  await new Promise(setImmediate);
  assert.equal(client.pendingRequests.size, 0);
  client.process.kill("SIGCONT");
  assert.ok(Array.isArray((await again).diagnostics));
});

test("an answer that the next call would have to start over for is waited for longer", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const project = copyFixture(t);
  const client = await ensureClient(project);
  const symbols = () => client.getSymbols(uriOf(project, "src/Types.elm"));

  // A frozen server stands for one that works out the types of a large project
  client.process.kill("SIGSTOP");
  const slow = symbols();
  t.mock.timers.tick(ANSWER_TIMEOUT_MS / 2);
  client.process.kill("SIGCONT");
  assert.equal((await slow).length, 4);

  client.process.kill("SIGSTOP");
  const never = symbols();
  t.mock.timers.tick(ANSWER_TIMEOUT_MS);
  await assert.rejects(never, { message: "Request textDocument/documentSymbol timed out" });
  client.process.kill("SIGKILL");
});

test("the other requests of a project are answered while its compiler runs", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const done = join(tempDir(t), "done");
  compileWith(t, runsUntil(done));
  const client = await ensureClient(project);
  let built = false;

  const report = client.getDiagnostics(uriOf(project, "src/Main.elm")).then((answer) => {
    built = true;
    return answer;
  });
  await requestSent(client);
  // Every tool call begins with the comparison of the index with the disk
  assert.equal(await ensureClient(project), client);
  assert.ok((await symbolNames(client, join(project, "src/Types.elm"))).includes("defaultUser"));
  assert.equal(built, false);

  writeFileSync(done, "");
  assert.deepEqual((await report).diagnostics, []);
});

test("builds that a client asks for at once run one after the other", async (t) => {
  t.after(stopClients);
  const project = copyFixture(t);
  const turn = join(tempDir(t), "turn");
  compileWith(t, `mkdir '${turn}' || exit 1\nsleep 0.2\nrmdir '${turn}'`);
  const client = await ensureClient(project);

  const build = () => client.sendRequest("workspace/executeCommand", { command: "elm.getDiagnostics", arguments: [uriOf(project, "src/Main.elm")] });
  const answers = await Promise.all([build(), build(), build()]);
  assert.deepEqual(answers.map((answer) => answer.diagnostics), [[], [], []]);
});

test("a compile waits for the one of another project, also after that one's call was answered", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const [slow, quick] = [copyFixture(t, "slow"), copyFixture(t, "quick")];
  const [slowClient, quickClient] = [await ensureClient(slow), await ensureClient(quick)];
  let answered = false;

  slowClient.process.kill("SIGSTOP");
  const late = slowClient.getDiagnostics(uriOf(slow, "src/Main.elm"));
  const next = quickClient.getDiagnostics(uriOf(quick, "src/Main.elm")).then((report) => {
    answered = true;
    return report;
  });
  await requestSent(slowClient);
  t.mock.timers.tick(REQUEST_TIMEOUT_MS);
  await assert.rejects(late, /did not finish within 30 seconds/);
  // Any other request of the second project is answered meanwhile
  assert.ok((await symbolNames(quickClient, join(quick, "src/Main.elm"))).includes("main"));
  assert.equal(quickClient.pendingRequests.size, 0);
  assert.equal(answered, false);

  slowClient.process.kill("SIGCONT");
  assert.ok(Array.isArray((await next).diagnostics));
});

test("a compiler that dies with its server, or never ends, does not keep the next compile waiting", async (t) => {
  t.after(stopClients);
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const projects = ["killed", "hanging", "next"].map((name) => copyFixture(t, name));
  const [killed, hanging, next] = await Promise.all(projects.map((project) => ensureClient(project)));
  const compile = (client, index) => client.getDiagnostics(uriOf(projects[index], "src/Main.elm"));

  killed.process.kill("SIGSTOP");
  const lost = compile(killed, 0);
  await requestSent(killed);
  killed.process.kill("SIGKILL");
  await assert.rejects(lost, /LSP process exited/);

  hanging.process.kill("SIGSTOP");
  const late = compile(hanging, 1);
  await requestSent(hanging);
  t.mock.timers.tick(REQUEST_TIMEOUT_MS);
  await assert.rejects(late, /did not finish within 30 seconds/);
  const answer = compile(next, 2);
  await new Promise(setImmediate);
  t.mock.timers.tick(5 * 60_000);
  assert.ok(Array.isArray((await answer).diagnostics));
  // Gone before the next test, whose mocked timers its end would disturb
  const gone = once(hanging.process, "close");
  hanging.process.kill("SIGKILL");
  await gone;
});

test("on the command line a compile that outlasts the wait says that the compiler goes on after the command", async (t) => {
  t.after(stopClients);
  serveOneCall();
  t.after(() => serveOneCall(false));
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const project = copyFixture(t);
  const client = await ensureClient(project);

  client.process.kill("SIGSTOP");
  const answer = client.getDiagnostics(uriOf(project, "src/Main.elm"));
  await requestSent(client);
  t.mock.timers.tick(REQUEST_TIMEOUT_MS);
  await assert.rejects(answer, {
    message:
      "The Elm compiler did not finish within 30 seconds, so nothing is known about the code yet. " +
      "It goes on in the background after this command ends. " +
      "Wait for it to end before you ask for diagnostics again, because each call starts a compiler of its own",
  });
  client.process.kill("SIGKILL");
});

test("the language server answers the handshake on every start", async (t) => {
  // In an empty directory the server has nothing to index and answers at once.
  // With tokio 1.52.0 such an answer stayed unwritten about once in a hundred
  // starts, until the next message arrived (tokio-rs/tokio#8056).
  const emptyDir = tempDir(t);
  const start = async () => {
    const client = new ElmLspClient(emptyDir);
    await client.start();
    client.stop();
  };

  for (let batch = 0; batch < 50; batch++) {
    await Promise.all(Array.from({ length: 8 }, start));
  }
});

// An LSP response as the server writes it: a byte count, a blank line, the JSON body.
function frame(message) {
  const body = JSON.stringify(message);
  return Buffer.from(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
}

// A client that is not attached to a process, with requests 1..count pending.
function clientAwaiting(count) {
  const client = new ElmLspClient("/unused");
  const answers = [];
  for (let id = 1; id <= count; id++) {
    client.pendingRequests.set(id, { resolve: (result) => answers.push(result), reject: assert.fail });
  }
  return { client, answers };
}

test("a response with non-ASCII text arrives whole, however it is chunked", () => {
  const { client, answers } = clientAwaiting(1);
  const bytes = frame({ jsonrpc: "2.0", id: 1, result: "café ☕" });

  // Cut inside the two-byte "é"
  const cut = bytes.indexOf("é") + 1;
  client.handleData(bytes.subarray(0, cut));
  assert.deepEqual(answers, []);
  client.handleData(bytes.subarray(cut));
  assert.deepEqual(answers, ["café ☕"]);
});

test("responses that share a chunk are told apart", () => {
  const { client, answers } = clientAwaiting(2);
  const first = frame({ jsonrpc: "2.0", id: 1, result: "naïve" });
  const second = frame({ jsonrpc: "2.0", id: 2, result: "plain" });
  const stream = Buffer.concat([first, second]);

  // The first chunk ends inside the header of the second response
  client.handleData(stream.subarray(0, first.length + 5));
  assert.deepEqual(answers, ["naïve"]);
  client.handleData(stream.subarray(first.length + 5));
  assert.deepEqual(answers, ["naïve", "plain"]);
});
