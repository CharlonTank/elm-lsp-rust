/**
 * Client for the Rust Elm language server.
 * Spawns the binary and speaks LSP to it over stdio.
 */

import { spawn } from "child_process";
import { fileURLToPath } from "url";
import { dirname, join } from "path";
import { existsSync } from "fs";
import { buildInTurn } from "./builds.mjs";
import { ToolError } from "./errors.mjs";
import { toFileUri, toolPath } from "./workspace.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = dirname(__filename);

// Path to the Rust LSP binary
export const RUST_LSP_PATH = join(__dirname, "..", "target", "release", "elm_lsp");

// What a call says when the binary lacks a command that this wrapper sends
const OLDER_BINARY = `${RUST_LSP_PATH} is older than this wrapper. Run node scripts/setup.mjs to rebuild it.`;

// How long a request waits for the server's answer where the server goes on with the work without it,
// as it does with a compile. The next call finds that work done, or waits for it.
export const REQUEST_TIMEOUT_MS = 30_000;

// How long any other request waits. The types of a large project keep a busy machine at work for more
// than half a minute, and a call that gives up on them only has them worked out again by the next one.
export const ANSWER_TIMEOUT_MS = 5 * 60_000;

// Whether a language server stays for the calls after the one that started it. The command line
// runs one call and stops the language server once the call returns.
let serversStay = true;

// Have each language server stop with the call that started it, as the command line does.
export function serveOneCall(on = true) {
  serversStay = !on;
}

const startTimedOut = () => `The language server did not start within ${REQUEST_TIMEOUT_MS / 1000} seconds`;

// What a request for diagnostics says when it runs out of time. The next one waits for the compiler that
// goes on, whose work it then finds done. A language server that stops with its call leaves the
// compiler running without it, and the next call starts a compiler of its own.
const compilerTimedOut = () =>
  `The Elm compiler did not finish within ${REQUEST_TIMEOUT_MS / 1000} seconds, so nothing is known about the code yet. ` +
  (serversStay
    ? "It goes on, and the other calls for this project are answered meanwhile. " +
      "Make the same call again now or later: it waits for that compiler and then builds what is left"
    : "It goes on in the background after this command ends. " +
      "Wait for it to end before you ask for diagnostics again, because each call starts a compiler of its own");

// What a call says when its time runs out while the language server is still reading the project. The
// server goes on with the index, and the next call finds it done or waits for it.
const readingTimedOut = () =>
  `The language server did not finish reading the project within ${REQUEST_TIMEOUT_MS / 1000} seconds, so nothing was done. ` +
  (serversStay
    ? "It goes on. Make the same call again: it waits for that work instead of starting over"
    : "It stopped with this command. Run the command again when the machine is less busy");

// A language server that no call has used for this long is stopped. The next call starts it again.
export const IDLE_TIMEOUT_MS = 10 * 60 * 1000;

// The most UTF-8 bytes of text that one elm.filesChanged message carries,
// unless a single file is larger, which then goes alone
export const FILES_CHANGED_MAX_BYTES = 1 << 18;

// Separates the headers of an LSP message from its body
const HEADER_END = "\r\n\r\n";

// One language server process, bound to one Elm project for its whole life.
// Its failures are ToolErrors: the caller can rebuild the binary or repeat the call.
export class ElmLspClient {
  constructor(workspaceRoot) {
    this.workspaceRoot = workspaceRoot;
    this.process = null;
    this.requestId = 0;
    this.pendingRequests = new Map(); // id -> { resolve, reject, timer }
    // The id of the last request for diagnostics that ran out of time, until its answer arrives after all
    this.lateCompile = null;
    // Called when that answer arrives, or the process ends without it
    this.onLateCompileEnd = () => {};
    this.buffer = Buffer.alloc(0);
    // Until a server answers that it does not know elm.filesChanged
    this.knowsFilesChanged = true;
    // Settles once the handshake is over. Set by start().
    this.started = null;
    this.idleTimer = null;
    // Called when the server is told to stop, and once its process is gone, however it ended
    this.onExit = () => {};
  }

  // Spawn the server and complete the LSP handshake. With `indexOnSync` the first syncWithDisk()
  // builds the index, so that a call which needs none does not wait for it.
  start({ indexOnSync = false } = {}) {
    this.started = new Promise((resolve, reject) => {
      if (!existsSync(RUST_LSP_PATH)) {
        reject(new ToolError(`Rust LSP binary not found at ${RUST_LSP_PATH}. Run node scripts/setup.mjs to build it.`));
        return;
      }

      const child = spawn(RUST_LSP_PATH, [], {
        stdio: ["pipe", "pipe", "pipe"],
        // The server runs the Elm compiler for diagnostics and finds it on PATH
        env: { ...process.env, RUST_LOG: "warn", PATH: toolPath(this.workspaceRoot) },
      });
      this.process = child;

      child.stdout.on("data", (chunk) => {
        this.handleData(chunk);
      });

      child.stderr.on("data", (data) => {
        // Log errors but don't fail
        console.error(`[elm-lsp-rust] ${data.toString()}`);
      });

      // A write to a server that just died fails here. The close handler reports the exit.
      child.stdin.on("error", () => {});

      child.on("error", (error) => {
        reject(new ToolError(`Could not start ${RUST_LSP_PATH}: ${error.message}`));
      });

      child.on("close", (code) => {
        this.process = null;
        clearTimeout(this.idleTimer);
        for (const { reject, timer } of this.pendingRequests.values()) {
          clearTimeout(timer);
          reject(new ToolError(`LSP process exited with code ${code}`));
        }
        this.pendingRequests.clear();
        this.onLateCompileEnd();
        this.onExit();
      });

      this.sendRequest(
        "initialize",
        {
          processId: process.pid,
          rootUri: toFileUri(this.workspaceRoot),
          capabilities: {},
          initializationOptions: { indexOnSync },
        },
        { timedOut: startTimedOut }
      )
        .then(() => this.sendNotification("initialized", {}))
        .then(resolve, reject);
    }).catch((error) => {
      this.stop();
      throw error;
    });
    return this.started;
  }

  // Take a chunk of the server's output and settle every request whose
  // response is now complete. Content-Length counts bytes, and a chunk can end
  // inside a multi-byte character, so the stream stays a Buffer until a whole
  // message is in.
  handleData(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);

    while (true) {
      const headerEnd = this.buffer.indexOf(HEADER_END);
      if (headerEnd === -1) break;

      const bodyStart = headerEnd + HEADER_END.length;
      const header = this.buffer.toString("ascii", 0, headerEnd);
      const length = Number(/Content-Length: (\d+)/i.exec(header)?.[1]);
      if (Number.isNaN(length)) {
        // Not an LSP header. Skip it, or the loop would never get past it.
        this.buffer = this.buffer.subarray(bodyStart);
        continue;
      }

      if (this.buffer.length < bodyStart + length) break;

      const content = this.buffer.toString("utf8", bodyStart, bodyStart + length);
      this.buffer = this.buffer.subarray(bodyStart + length);

      try {
        const message = JSON.parse(content);
        if (message.id === this.lateCompile) {
          this.lateCompile = null;
          this.onLateCompileEnd();
        }
        const pending = this.pendingRequests.get(message.id);
        if (pending) {
          clearTimeout(pending.timer);
          this.pendingRequests.delete(message.id);
          if (message.error) {
            pending.reject(new ToolError(message.error.message));
          } else {
            pending.resolve(message.result);
          }
        }
      } catch (e) {
        // Ignore parse errors
      }
    }
  }

  sendMessage(message) {
    if (!this.process) {
      throw new ToolError("The Elm language server has stopped. Repeat the call to start it again.");
    }
    const content = JSON.stringify(message);
    const byteLength = Buffer.byteLength(content, 'utf8');
    const header = `Content-Length: ${byteLength}\r\n\r\n`;
    this.process.stdin.write(header + content);
  }

  // `timedOut` is what the call says about a request that is not worth a long wait. One that runs the
  // compiler goes on in the server after its wait is over.
  sendRequest(method, params, { runsCompiler = false, timedOut } = {}) {
    return new Promise((resolve, reject) => {
      const id = ++this.requestId;
      this.sendMessage({ jsonrpc: "2.0", id, method, params });

      const timer = setTimeout(() => {
        this.pendingRequests.delete(id);
        reject(new ToolError(timedOut ? timedOut() : `Request ${method} timed out`));
        if (runsCompiler) this.lateCompile = id;
      }, timedOut ? REQUEST_TIMEOUT_MS : ANSWER_TIMEOUT_MS);
      this.pendingRequests.set(id, { resolve, reject, timer });
    });
  }

  sendNotification(method, params) {
    this.sendMessage({ jsonrpc: "2.0", method, params });
    return Promise.resolve();
  }

  // The server takes its messages in the order they arrive, and it has
  // indexed a document before it looks at the next message. A request can
  // follow this notification at once.
  openDocument(uri, content) {
    return this.sendNotification("textDocument/didOpen", {
      textDocument: {
        uri,
        languageId: "elm",
        version: 1,
        text: content,
      },
    });
  }

  /**
   * Tell the server the new texts of the files that a refactoring wrote, as
   * many notifications of didChange in this order would. Takes [path, content]
   * pairs. The server parses the files of a message on several threads, and a
   * message holds FILES_CHANGED_MAX_BYTES of text at most, so that the server
   * does not hold the text of a large change twice.
   *
   * The files are written already, so this never fails: a server that does
   * not know elm.filesChanged is told by didChange, and one that cannot be
   * told now reads the files at the next call, which compares the index with
   * the disk first. A command line server that stops after this call is only
   * told where `readsIndexAfter` says that the call asks it something more.
   */
  async notifyFilesChanged(files, { readsIndexAfter = false } = {}) {
    if (!serversStay && !readsIndexAfter) return;
    this.indexSynced = true;
    try {
      let batch = [];
      let bytes = 0;
      for (const [filePath, text] of files) {
        const size = Buffer.byteLength(text, "utf8");
        if (batch.length > 0 && bytes + size > FILES_CHANGED_MAX_BYTES) {
          await this.sendFilesChanged(batch);
          batch = [];
          bytes = 0;
        }
        batch.push({ uri: toFileUri(filePath), text });
        bytes += size;
      }
      if (batch.length > 0) await this.sendFilesChanged(batch);
    } catch (error) {
      this.indexSynced = false;
      console.error(`[elm-lsp-rust] The language server reads the written files at the next call: ${error.message}`);
    }
  }

  // One message of notifyFilesChanged, as didChange notifications for a server that predates the command
  async sendFilesChanged(batch) {
    if (!this.knowsFilesChanged) {
      for (const { uri, text } of batch) {
        this.sendNotification("textDocument/didChange", { textDocument: { uri, version: 1 }, contentChanges: [{ text }] });
      }
      return;
    }
    try {
      await this.executeCommand("elm.filesChanged", [batch]);
    } catch (error) {
      if (error.message !== OLDER_BINARY) throw error;
      this.knowsFilesChanged = false;
      await this.sendFilesChanged(batch);
    }
  }

  async getSymbols(uri) {
    return this.sendRequest("textDocument/documentSymbol", {
      textDocument: { uri },
    });
  }

  async getDefinition(uri, line, character) {
    return this.sendRequest("textDocument/definition", {
      textDocument: { uri },
      position: { line, character },
    });
  }

  async getReferences(uri, line, character) {
    return this.sendRequest("textDocument/references", {
      textDocument: { uri },
      position: { line, character },
      context: { includeDeclaration: true },
    });
  }

  async prepareRename(uri, line, character) {
    return this.sendRequest("textDocument/prepareRename", {
      textDocument: { uri },
      position: { line, character },
    });
  }

  async rename(uri, line, character, newName) {
    return this.sendRequest("textDocument/rename", {
      textDocument: { uri },
      position: { line, character },
      newName,
    });
  }

  async getCodeActions(uri, startLine, startChar, endLine, endChar) {
    return this.sendRequest("textDocument/codeAction", {
      textDocument: { uri },
      range: {
        start: { line: startLine, character: startChar },
        end: { line: endLine, character: endChar },
      },
      context: { diagnostics: [] },
    });
  }

  async getDiagnostics(uri) {
    // The server runs the compiler before it answers. The first build of a large application, or one
    // that downloads packages, can take longer than a request waits.
    return buildInTurn(() => {
      const answer = this.sendRequest(
        "workspace/executeCommand",
        { command: "elm.getDiagnostics", arguments: [uri] },
        { runsCompiler: true, timedOut: compilerTimedOut }
      );
      return { answer, ended: answer.then(() => {}, () => this.lateCompileEnd()) };
    });
  }

  // Settles when no compiler of an earlier request is running in the server
  lateCompileEnd() {
    if (this.lateCompile === null || !this.process) return Promise.resolve();
    return new Promise((resolve) => {
      this.onLateCompileEnd = resolve;
    });
  }

  // Those of some files that somebody has written since the last syncWithDisk(). What the server computed
  // since is for the texts that they had.
  async changedOnDisk(filePaths) {
    return (await this.executeCommand("elm.changedOnDisk", [filePaths])).changed;
  }

  async executeCommand(command, args, options) {
    const result = await this.sendRequest("workspace/executeCommand", { command, arguments: args }, options);
    // A server built before the command existed does not know it
    if (result?.error?.startsWith("Unknown command")) throw new ToolError(OLDER_BINARY);
    return result;
  }

  /**
   * Have the server compare its index with the project's source files and read
   * the ones that changed, or all of them where it has no index yet. An agent
   * edits, creates and deletes files with its own tools between calls, and a
   * refactoring computed from the old text would put its edits in the wrong
   * places.
   */
  async syncWithDisk() {
    const result = await this.executeCommand("elm.syncWithDisk", [], { timedOut: readingTimedOut });
    // The server says why it has no index, for instance an elm.json it cannot read
    if (!result?.synced) throw new ToolError(result?.error);
  }

  /**
   * The stretches of an open file that the server's parser could not read, each
   * with a start and an end like the range of a symbol. Around one of them the
   * symbols of the file can lack a declaration, or begin and end one in the
   * wrong place.
   */
  async getUnreadRanges(uri) {
    const { ranges, error } = await this.executeCommand("elm.unreadRanges", [uri]);
    if (error) throw new ToolError(error);
    return ranges;
  }

  // Start the idle countdown again. Called for every use of the client.
  keepAlive() {
    clearTimeout(this.idleTimer);
    this.idleTimer = setTimeout(() => this.stop(), IDLE_TIMEOUT_MS);
    // An idle server must not keep a process alive that has nothing else to do
    this.idleTimer.unref();
  }

  // The process takes a moment to go, and a call that arrives in that moment
  // must not be sent to it. The close handler settles what is still pending.
  stop() {
    this.onExit();
    this.process?.kill();
  }
}

// One language server per Elm project, started on first use and stopped once
// it has been idle for IDLE_TIMEOUT_MS.
const clients = new Map(); // workspace root -> ElmLspClient

/**
 * The language server for a project, with its index in step with the
 * project's files as they are on disk right now. A call that has no use for
 * the index says so: on a large project it takes seconds to build and
 * hundreds of megabytes to keep.
 */
export async function ensureClient(workspaceRoot, { indexed = true } = {}) {
  let client = clients.get(workspaceRoot);
  if (!client) {
    client = new ElmLspClient(workspaceRoot);
    clients.set(workspaceRoot, client);
    // Drop a server that failed to start, is stopping or has exited, so the next call starts a new one
    const forget = () => {
      if (clients.get(workspaceRoot) === client) {
        clients.delete(workspaceRoot);
      }
    };
    client.onExit = forget;
    client.start({ indexOnSync: true }).catch(forget);
  }

  await client.started;
  client.keepAlive();
  if (indexed) await client.syncWithDisk();
  return client;
}

// Stop every language server, so the process can exit. Each one has its
// signal by the time this returns, including one that is still starting.
export function stopClients() {
  for (const client of clients.values()) {
    client.stop();
  }
  clients.clear();
}
