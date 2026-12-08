#!/usr/bin/env node
/**
 * Minimal-context MCP wrapper for Rust Elm LSP.
 * Exposes one unified `elm` tool over stdio or streamable HTTP, backed by tools.mjs.
 */

import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";
import { CallToolRequestSchema, ErrorCode, ListToolsRequestSchema, McpError } from "@modelcontextprotocol/sdk/types.js";
import { randomUUID } from "crypto";
import { existsSync, readdirSync, readFileSync, statSync } from "fs";
import { createServer as createHttpServer } from "http";
import { join, resolve } from "path";
import { z } from "zod";
import { ToolError } from "./errors.mjs";
import { ensureClient, RUST_LSP_PATH, stopClients } from "./lsp-client.mjs";
import { runInTurn, tools } from "./tools.mjs";
import { allowProjectTools, applyWorkspaceEdit, asSpelledOnDisk, findWorkspaceRoot, toFileUri } from "./workspace.mjs";

const USAGE = `Usage: node index.mjs [options]

Serves the Elm tools over MCP.

  --stdio              Serve over stdio (default)
  --http               Serve over streamable HTTP at /mcp
  --host <host>        HTTP bind address (default 127.0.0.1, or MCP_HOST)
  --port <port>        HTTP port (default 3333, or MCP_PORT)
  --read-only          Offer only the read-only actions
  --project-tools      Take the compiler and elm-format from a project's node_modules/.bin
                       when they are there. Only for projects you trust: it lets a
                       repository choose the program that diagnostics and formatting run
  --elm-projects-only  Exit at once unless the working directory holds an Elm project
  --help               Show this text`;

const FLAGS = ["--stdio", "--http", "--read-only", "--project-tools", "--elm-projects-only", "--help", "-h"];
const OPTIONS_WITH_VALUE = ["--host", "--port"];

const ELM_TOOL = {
  name: "elm",
  description:
    "Elm LSP (abs paths, 0-indexed line/UTF-8 byte char). Prefer over manual edits: one call updates all callers, imports, and case branches.\n" +
    "rename(file,line,char,old_name,new_name,kind?:variant|type|function|field): type-aware project rename\n" +
    "move_function(file,line,char?,name,target): move fn and update all imports/callers\n" +
    "add_variant(file,type,variant,args?,branches?,dry_run?): add variant and Debug.todo case branches project-wide\n" +
    "remove_variant|remove_field(file,line,char,name,dry_run?): remove branches/fields and replace uses with Debug.todo\n" +
    "rename_file(file,new_name)|move_file(file,target): update module and imports\n" +
    "definition|references(file,line,char)|symbols(file,offset?,limit?)|diagnostics|format(file)\n" +
    "code_actions(file,line,char,end_line?,end_char?,apply?)|notify_file_changed(old_path,new_path)|erd(file,type)|help(action?)",
  inputSchema: {
    type: "object",
    properties: {
      action: { type: "string" },
      params: { type: "object" },
    },
    required: ["action"],
  },
  annotations: { readOnlyHint: false, destructiveHint: true, openWorldHint: true },
};

const ELM_TOOL_READ_ONLY = {
  name: "elm",
  description:
    "Elm LSP read-only (abs paths, 0-indexed line/UTF-8 byte char). Actions:\n" +
    "definition|references(file,line,char)\n" +
    "symbols(file,offset?,limit?)\n" +
    "diagnostics(file)\n" +
    "code_actions(file,line,char,end_line?,end_char?)\n" +
    "notify_file_changed(old_path,new_path)\n" +
    "add_variant(file,type,variant,dry_run:true)\n" +
    "remove_variant|remove_field(file,line,char,name?,dry_run:true)\n" +
    "help(action?)",
  inputSchema: {
    type: "object",
    properties: {
      action: { type: "string" },
      params: { type: "object" },
    },
    required: ["action"],
  },
  annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: true },
};

const ACTION_HELP = {
  definition: "definition(file, line, char) -> Go to symbol definition (0-indexed line, UTF-8 byte char).",
  references: "references(file, line, char) -> Find all references across the project (type-aware for fields).",
  symbols: "symbols(file, offset?, limit?) -> List symbols in file (default limit 50).",
  diagnostics: "diagnostics(file) -> Compile file and its imports. Use the entry module to check the whole project.",
  format: "format(file) -> Format an Elm file using elm-format.",
  code_actions:
    "code_actions(file, line, char, end_line?, end_char?, apply?) -> List actions for range, or pass apply:'<title>' to execute.",
  rename:
    "rename(file, line, char, old_name, new_name, kind?) -> Rename across project. kind: variant|type|function|field (auto-detected if omitted). old_name is a safety check.",
  move_function:
    "move_function(file, line, char?, name, target) -> Move top-level function to target .elm file and update imports.",
  rename_file:
    "rename_file(file, new_name) -> Rename .elm file (filename only, e.g. 'New.elm') and update module, imports, and exposed-modules.",
  move_file:
    "move_file(file, target) -> Move .elm file (absolute or relative to elm.json root, e.g. 'src/Sub/File.elm') and update module/imports.",
  notify_file_changed: "notify_file_changed(old_path, new_path) -> Update LSP index after external file rename/move.",
  add_variant:
    "add_variant(file, type, variant, args?, branches?, dry_run?) -> Pass dry_run:true to preview cases. args e.g. 'Int String'. branches matches casesNeedingBranch: 'AddDebug' | {AddCode:'expr'} | {AddCodeWithImports:{imports:['Mod'],code:'expr'}}.",
  remove_variant:
    "remove_variant(file, line, char, name?, dry_run?) -> Pass dry_run:true to preview; name required when executing. Constructors become Debug.todo and pattern branches are removed.",
  remove_field:
    "remove_field(file, line, char, name?, dry_run?) -> Pass dry_run:true to preview; name required when executing. Uses whole-project type inference.",
  erd: "erd(file, type) -> Generate Mermaid ERD for type alias and save to erd.mmd.",
};

const ACTION_ALIASES = {
  rename_variant: ["rename", { kind: "variant" }],
  rename_type: ["rename", { kind: "type" }],
  rename_function: ["rename", { kind: "function" }],
  rename_field: ["rename", { kind: "field" }],
  prepare_add_variant: ["add_variant", { dry_run: true }],
  prepare_remove_variant: ["remove_variant", { dry_run: true }],
  prepare_remove_field: ["remove_field", { dry_run: true }],
  apply_code_action: ["code_actions", { _requireApply: true }],
  generate_erd: ["erd", {}],
};

const TOOLS_BY_NAME = new Map(tools.map((tool) => [tool.name, tool]));
const SCHEMAS_BY_NAME = new Map(tools.map((tool) => [tool.name, z.object(tool.input)]));

// Auto-detect rename when `kind` is omitted in `rename` action.
const AUTO_RENAME_TOOL = {
  name: "elm_rename",
  readOnly: false,
  input: {
    file_path: z.string(),
    line: z.number().int().min(0),
    character: z.number().int().min(0),
    old_name: z.string(),
    newName: z.string(),
  },
  async run({ file_path, line, character, old_name, newName }) {
    const absPath = asSpelledOnDisk(resolve(file_path));
    if (!existsSync(absPath)) {
      throw new ToolError(`Cannot read ${absPath}: it does not exist`);
    }
    const workspaceRoot = findWorkspaceRoot(absPath);
    if (!workspaceRoot) {
      throw new ToolError(`No elm.json found in the parent directories of ${absPath}`);
    }
    const client = await ensureClient(workspaceRoot);
    const uri = toFileUri(absPath);
    await client.openDocument(uri, readFileSync(absPath, "utf-8"));

    const prepared = await client.prepareRename(uri, line, character);
    if (!prepared) {
      // Type annotation lines are matched by elm_rename_function even when prepareRename returns null
      return TOOLS_BY_NAME.get("elm_rename_function").run({ file_path, line, character, old_name, newName });
    }
    const actual = prepared.placeholder || "";
    if (actual !== old_name) {
      throw new ToolError(
        `Safety check failed: Expected symbol '${old_name}' but found '${actual}' at line ${line + 1}.\n` +
          `The line number may have shifted. Please verify the correct line for '${old_name}'.`
      );
    }
    const result = await client.rename(uri, line, character, newName);
    if (!result || !result.changes) {
      throw new ToolError(`No symbol found at this position or rename not possible`);
    }
    const applied = await applyWorkspaceEdit(result.changes, client, workspaceRoot);
    const totalEdits = applied.reduce((sum, a) => sum + a.edits, 0);
    const summary = applied.slice(0, 20).map((a) => `  ${a.path}: ${a.edits} edits`).join("\n");
    return `Renamed "${old_name}" to "${newName}"\nApplied ${totalEdits} edit(s) in ${applied.length} file(s):\n${summary}`;
  },
};
const AUTO_RENAME_SCHEMA = z.object(AUTO_RENAME_TOOL.input);

// A command line the server does not understand
class UsageError extends Error {}

function parseArguments(argv, env) {
  const flags = new Set();
  const values = {};
  for (let i = 0; i < argv.length; i++) {
    const argument = argv[i];
    if (FLAGS.includes(argument)) {
      flags.add(argument);
    } else if (OPTIONS_WITH_VALUE.includes(argument)) {
      const value = argv[++i];
      if (value === undefined || value.startsWith("-")) {
        throw new UsageError(`${argument} needs a value`);
      }
      values[argument] = value;
    } else {
      throw new UsageError(`Unknown option "${argument}"`);
    }
  }
  if (flags.has("--http") && flags.has("--stdio")) {
    throw new UsageError("Choose either --http or --stdio (not both).");
  }

  const http = flags.has("--http") || (!flags.has("--stdio") && env.MCP_TRANSPORT === "http");
  if (!http && Object.keys(values).length > 0) {
    throw new UsageError(`${Object.keys(values).join(" and ")} can only be used with --http`);
  }
  const port = values["--port"] || env.MCP_PORT || "3333";
  if (http && !(/^\d+$/.test(port) && Number(port) >= 1 && Number(port) <= 65535)) {
    throw new UsageError(`Invalid port: ${port}`);
  }
  return { flags, http, host: values["--host"] || env.MCP_HOST || "127.0.0.1", port: Number(port) };
}

// Map short canonical params (and legacy aliases) to the exact shape tools.mjs expects.
function mapToolArgs(toolName, p) {
  const file_path = p.file_path ?? p.file ?? p.path;
  const character = p.character ?? p.char ?? p.col;
  switch (toolName) {
    case "elm_definition":
    case "elm_references":
      return { file_path, line: p.line, character };
    case "elm_symbols":
      return { file_path, ...(p.offset !== undefined && { offset: p.offset }), ...(p.limit !== undefined && { limit: p.limit }) };
    case "elm_format":
    case "elm_diagnostics":
      return { file_path };
    case "elm_code_actions": {
      const start_line = p.start_line ?? p.line;
      const start_char = p.start_char ?? character;
      return {
        file_path,
        start_line,
        start_char,
        end_line: p.end_line ?? start_line,
        end_char: p.end_char ?? start_char,
      };
    }
    case "elm_apply_code_action": {
      const start_line = p.start_line ?? p.line;
      const start_char = p.start_char ?? character;
      return {
        file_path,
        start_line,
        start_char,
        end_line: p.end_line ?? start_line,
        end_char: p.end_char ?? start_char,
        action_title: p.action_title ?? p.apply ?? p.title,
      };
    }
    case "elm_rename_variant":
    case "elm_rename_type":
    case "elm_rename_function":
    case "elm_rename_field":
    case "elm_rename":
      return {
        file_path,
        line: p.line,
        character,
        old_name: p.old_name ?? p.name,
        newName: p.newName ?? p.new_name,
      };
    case "elm_move_function":
      return {
        file_path,
        line: p.line,
        ...(character !== undefined && { character }),
        function_name: p.function_name ?? p.name,
        target_module: p.target_module ?? p.target,
      };
    case "elm_rename_file":
      return { file_path, new_name: p.new_name ?? p.newName };
    case "elm_move_file":
      return { file_path, target_path: p.target_path ?? p.target };
    case "elm_notify_file_changed":
      return {
        old_path: p.old_path ?? p.file ?? p.file_path,
        new_path: p.new_path ?? p.target ?? p.target_path,
      };
    case "elm_prepare_add_variant":
      return {
        file_path,
        type_name: p.type_name ?? p.type,
        new_variant_name: p.new_variant_name ?? p.variant ?? p.new_name,
      };
    case "elm_add_variant":
      return {
        file_path,
        type_name: p.type_name ?? p.type,
        new_variant_name: p.new_variant_name ?? p.variant ?? p.new_name,
        ...(p.variant_args !== undefined || p.args !== undefined ? { variant_args: p.variant_args ?? p.args } : {}),
        ...(p.branches !== undefined && { branches: p.branches }),
      };
    case "elm_prepare_remove_variant":
      return {
        file_path,
        line: p.line,
        character,
        ...((p.variant_name ?? p.name) !== undefined && { variant_name: p.variant_name ?? p.name }),
      };
    case "elm_remove_variant":
      return { file_path, line: p.line, character, variant_name: p.variant_name ?? p.name };
    case "elm_prepare_remove_field":
      return {
        file_path,
        line: p.line,
        character,
        ...((p.field_name ?? p.name) !== undefined && { field_name: p.field_name ?? p.name }),
      };
    case "elm_remove_field":
      return { file_path, line: p.line, character, field_name: p.field_name ?? p.name };
    case "elm_generate_erd":
      return { file_path, type_name: p.type_name ?? p.type ?? p.name };
    default:
      return p;
  }
}

function resolveAction(rawArgs) {
  if (!rawArgs || typeof rawArgs !== "object" || Array.isArray(rawArgs)) {
    throw new McpError(ErrorCode.InvalidParams, "Arguments must be an object with an 'action' string");
  }
  const { action: rawAction, params, ...rest } = rawArgs;
  if (typeof rawAction !== "string" || rawAction.trim() === "") {
    throw new McpError(ErrorCode.InvalidParams, `Missing 'action'. Valid: ${Object.keys(ACTION_HELP).join(", ")}, help`);
  }

  const normalized = rawAction.trim().replace(/^elm_/, "");
  const alias = ACTION_ALIASES[normalized];
  const action = alias ? alias[0] : normalized;
  const defaults = alias ? alias[1] : {};
  const nested = params && typeof params === "object" && !Array.isArray(params) ? params : {};
  const p = { ...defaults, ...rest, ...nested };

  if (action === "help") {
    return { kind: "help", p };
  }

  let toolName;
  switch (action) {
    case "definition":
    case "references":
    case "symbols":
    case "diagnostics":
    case "format":
    case "move_function":
    case "rename_file":
    case "move_file":
    case "notify_file_changed":
      toolName = `elm_${action}`;
      break;
    case "code_actions":
      toolName = p._requireApply || (p.apply ?? p.action_title ?? p.title) !== undefined ? "elm_apply_code_action" : "elm_code_actions";
      break;
    case "rename":
      if (p.kind === undefined) {
        toolName = "elm_rename";
      } else if (["variant", "type", "function", "field"].includes(p.kind)) {
        toolName = `elm_rename_${p.kind}`;
      } else {
        throw new McpError(ErrorCode.InvalidParams, `Invalid rename kind "${p.kind}". Use variant|type|function|field`);
      }
      break;
    case "add_variant":
      toolName = p.dry_run || p.prepare ? "elm_prepare_add_variant" : "elm_add_variant";
      break;
    case "remove_variant":
      toolName = p.dry_run || p.prepare ? "elm_prepare_remove_variant" : "elm_remove_variant";
      break;
    case "remove_field":
      toolName = p.dry_run || p.prepare ? "elm_prepare_remove_field" : "elm_remove_field";
      break;
    case "erd":
      toolName = "elm_generate_erd";
      break;
    default:
      throw new McpError(ErrorCode.InvalidParams, `Unknown action "${rawAction}". Valid: ${Object.keys(ACTION_HELP).join(", ")}, help`);
  }

  const tool = toolName === "elm_rename" ? AUTO_RENAME_TOOL : TOOLS_BY_NAME.get(toolName);
  const schema = toolName === "elm_rename" ? AUTO_RENAME_SCHEMA : SCHEMAS_BY_NAME.get(toolName);
  return { kind: "tool", tool, schema, p };
}

function formatHelp(p, readOnly) {
  const topic = (p.action ?? p.name ?? p.topic)?.replace(/^elm_/, "");
  const allowed = readOnly
    ? ["definition", "references", "symbols", "diagnostics", "code_actions", "notify_file_changed", "add_variant", "remove_variant", "remove_field"]
    : Object.keys(ACTION_HELP);
  if (topic) {
    const resolved = ACTION_ALIASES[topic]?.[0] || topic;
    if (!allowed.includes(resolved)) {
      throw new McpError(ErrorCode.InvalidParams, `Unknown action "${topic}". Valid: ${allowed.join(", ")}`);
    }
    return ACTION_HELP[resolved];
  }
  return allowed.map((key) => ACTION_HELP[key]).join("\n");
}

// The tool calls that are running now. A refactoring among them has files left
// to write, so the server does not leave before they are done.
const runningCalls = new Set();

async function callsDone() {
  while (runningCalls.size > 0) {
    await Promise.allSettled([...runningCalls]);
  }
}

function createMcpServer({ readOnly }) {
  const server = new Server(
    { name: "elr", version: "0.4.0" },
    { capabilities: { tools: {} } }
  );

  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: [readOnly ? ELM_TOOL_READ_ONLY : ELM_TOOL],
  }));

  // Validate synchronously so two calls that arrive together take their turns in arrival order.
  server.setRequestHandler(CallToolRequestSchema, async ({ params }) => {
    try {
      if (params.name !== "elm") {
        throw new McpError(ErrorCode.InvalidParams, `Tool ${params.name} not found. Use 'elm'.`);
      }
      const resolved = resolveAction(params.arguments);
      if (resolved.kind === "help") {
        return { content: [{ type: "text", text: formatHelp(resolved.p, readOnly) }] };
      }

      const { tool, schema, p } = resolved;
      if (readOnly && !tool.readOnly) {
        throw new McpError(ErrorCode.InvalidParams, `Action "${params.arguments.action}" is disabled in --read-only mode`);
      }

      const mapped = mapToolArgs(tool.name, p);
      const checked = schema.safeParse(mapped);
      if (!checked.success) {
        throw new McpError(
          ErrorCode.InvalidParams,
          `Input validation error: Invalid arguments for ${tool.name}: ${checked.error.message}`
        );
      }

      const call = runInTurn(tool, checked.data);
      runningCalls.add(call);
      try {
        return { content: [{ type: "text", text: await call }] };
      } finally {
        runningCalls.delete(call);
      }
    } catch (error) {
      return { content: [{ type: "text", text: error.message }], isError: true };
    }
  });

  return server;
}

function isElmProject() {
  const cwd = process.cwd();
  if (existsSync(join(cwd, "elm.json"))) return true;
  try {
    for (const entry of readdirSync(cwd)) {
      const sub = join(cwd, entry);
      try {
        if (statSync(sub).isDirectory() && existsSync(join(sub, "elm.json"))) {
          return true;
        }
      } catch {
        // Ignore broken symlinks or unreadable entries
      }
    }
  } catch {
    // Ignore unreadable directories
  }
  return false;
}

function isInitializePayload(payload) {
  if (Array.isArray(payload)) {
    return payload.some(isInitializePayload);
  }
  return payload?.method === "initialize";
}

async function readJsonBody(req) {
  const chunks = [];
  for await (const chunk of req) {
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString("utf-8"));
}

function sendJsonError(res, status, code, message) {
  res.statusCode = status;
  res.setHeader("Content-Type", "application/json");
  res.end(JSON.stringify({ jsonrpc: "2.0", error: { code, message }, id: null }));
}

async function handleHttpRequest(req, res, transports, { serverOptions, transportOptions }) {
  if (!req.url || (req.url !== "/mcp" && !req.url.startsWith("/mcp?"))) {
    res.statusCode = 404;
    res.end("Not found");
    return;
  }

  if (req.method === "POST") {
    let parsedBody;
    try {
      parsedBody = await readJsonBody(req);
    } catch {
      sendJsonError(res, 400, -32700, "Parse error: Invalid JSON");
      return;
    }

    let transport;
    if (isInitializePayload(parsedBody)) {
      transport = new StreamableHTTPServerTransport({
        ...transportOptions,
        sessionIdGenerator: () => randomUUID(),
        onsessioninitialized: (sessionId) => {
          transports.set(sessionId, transport);
        },
      });
      transport.onclose = () => transports.delete(transport.sessionId);

      const server = createMcpServer(serverOptions);
      await server.connect(transport);
    } else {
      transport = transports.get(req.headers["mcp-session-id"]);
      if (!transport) {
        sendJsonError(res, 400, -32000, "Bad Request: No valid session ID provided");
        return;
      }
    }

    await transport.handleRequest(req, res, parsedBody);
    return;
  }

  if (req.method === "GET" || req.method === "DELETE") {
    const transport = transports.get(req.headers["mcp-session-id"]);
    if (!transport) {
      res.statusCode = 400;
      res.end("Invalid or missing session ID");
      return;
    }
    await transport.handleRequest(req, res);
    return;
  }

  res.statusCode = 405;
  res.end("Method Not Allowed");
}

class StartError extends Error {}

const isLoopback = (address) => address === "::1" || /^(::ffff:)?127\./.test(address);
const inUrl = (address) => (address.includes(":") ? `[${address}]` : address);

function loopbackGuard(address, host, port) {
  if (!isLoopback(address)) return {};
  const names = new Set(["127.0.0.1", "localhost", "[::1]", inUrl(host), inUrl(address)]);
  const hosts = [...names].map((name) => (port === 80 ? name : `${name}:${port}`));
  return {
    enableDnsRebindingProtection: true,
    allowedHosts: hosts,
    allowedOrigins: hosts.map((name) => `http://${name}`),
  };
}

async function startHttpServer({ host, port, serverOptions }) {
  const transports = new Map();
  const options = { serverOptions, transportOptions: {} };
  const server = createHttpServer((req, res) => {
    handleHttpRequest(req, res, transports, options).catch((error) => {
      console.error("MCP HTTP server error:", error);
      if (!res.headersSent) {
        res.statusCode = 500;
        res.end("Internal server error");
      }
    });
  });

  return new Promise((resolveListen, rejectListen) => {
    server.once("error", (error) => {
      rejectListen(new StartError(`Cannot listen on ${host}:${port}: ${error.message}`));
    });
    server.listen(port, host, () => {
      options.transportOptions = loopbackGuard(server.address().address, host, port);
      console.log(`MCP HTTP server listening on http://${inUrl(host)}:${port}/mcp`);
      resolveListen();
    });
  });
}

function shutDown() {
  stopClients();
  process.exit(0);
}

const ANSWER_GRACE_MS = 60_000;
const callsOver = () => Promise.race([callsDone(), new Promise((r) => setTimeout(r, ANSWER_GRACE_MS))]);

async function main() {
  const { flags, http, host, port } = parseArguments(process.argv.slice(2), process.env);
  if (flags.has("--help") || flags.has("-h")) {
    console.log(USAGE);
    return;
  }

  const serverOptions = { readOnly: flags.has("--read-only") };

  if (flags.has("--elm-projects-only") && !isElmProject()) {
    if (http) {
      console.error(
        `No server started: --elm-projects-only was given, and neither ${process.cwd()} nor a direct child of it holds an elm.json.`
      );
      process.exit(1);
    }
    process.exit(0);
  }

  if (!existsSync(RUST_LSP_PATH)) {
    console.error(`Rust LSP binary not found at ${RUST_LSP_PATH}`);
    console.error("Run scripts/setup.sh to build it");
    process.exit(1);
  }

  if (flags.has("--project-tools")) {
    allowProjectTools();
  }
  let leaving = false;
  for (const signal of ["SIGTERM", "SIGINT"]) {
    process.on(signal, () => {
      if (leaving) shutDown();
      leaving = true;
      callsOver().then(shutDown);
    });
  }

  if (http) {
    await startHttpServer({ host, port, serverOptions });
    return;
  }

  const server = createMcpServer(serverOptions);
  await server.connect(new StdioServerTransport());
  process.stdout.on("error", () => callsOver().then(shutDown));
  process.stdin.on("end", async () => {
    await callsOver();
    setImmediate(() => process.stdout.write("", shutDown));
  });
}

main().catch((err) => {
  if (err instanceof UsageError) {
    console.error(`${err.message}\n\n${USAGE}`);
    process.exit(2);
  }
  if (err instanceof StartError) {
    console.error(err.message);
    process.exit(1);
  }
  console.error(err);
  process.exit(1);
});
