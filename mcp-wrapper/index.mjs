#!/usr/bin/env node
/**
 * Minimal-context MCP wrapper for Rust Elm LSP.
 * Exposes 5 direct refactoring tools + read-only `elm_query` + `elm_edit`
 * (or `elm_query` only with --read-only), backed by tools.mjs, over stdio or streamable HTTP.
 */

import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";
import { CallToolRequestSchema, ErrorCode, ListToolsRequestSchema, McpError } from "@modelcontextprotocol/sdk/types.js";
import { randomUUID, webcrypto } from "crypto";
import { existsSync, readdirSync, readFileSync, statSync } from "fs";
import { createServer as createHttpServer } from "http";
import { delimiter, join, resolve } from "path";
import { z } from "zod";
import { needMemoryToBuild } from "./builds.mjs";
import { ToolError } from "./errors.mjs";
import { refuseMigrationsIn } from "./kept-types.mjs";
import { ensureClient, RUST_LSP_PATH, stopClients } from "./lsp-client.mjs";
import { SESSION_IDLE_MS, Sessions } from "./sessions.mjs";
import { AUTO_RENAME_TOOL, locateDeclarations, runInTurn, tools } from "./tools.mjs";
import { allowProjectTools, asSpelledOnDisk } from "./workspace.mjs";

// The SDK names the streams of the HTTP server with it, and Node.js 18 has it in its module alone
globalThis.crypto ??= webcrypto;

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
  --build-memory <GB>  Start the compiler only while the machine has this much memory available
  --no-migrations <paths>
                       Refuse the refactorings that affect values which Lamdera keeps or sends,
                       in the projects whose path starts with one of these, split by "${delimiter}"
  --elm-projects-only  Exit at once unless the working directory holds an Elm project
  --help               Show this text`;

const FLAGS = ["--stdio", "--http", "--read-only", "--project-tools", "--elm-projects-only", "--help", "-h"];
const HTTP_OPTIONS = ["--host", "--port"];
const OPTIONS_WITH_VALUE = [...HTTP_OPTIONS, "--build-memory", "--no-migrations"];

const QUERY_SCHEMA = {
  type: "object",
  properties: { action: { type: "string" }, params: { type: "object" } },
  required: ["action"],
};

const INSTRUCTIONS =
  "Call elm_rename, elm_move_function, elm_add_variant, elm_remove_variant, or elm_remove_field as your FIRST tool call for any Elm refactoring (do NOT Read, Grep, or run Bash first). " +
  "Pass abs paths (plus `type` for record fields/variants); one call updates all Elm files project-wide (type-aware fields, exposing lists, imports, callers, case branches, Debug.todo). " +
  "Then skip git diff/grep; run the compiler once and stop if it passes. Never edit comments, strings, or non-Elm files.";

const INSTRUCTIONS_READ_ONLY =
  "Elm LSP read-only (abs paths, 0-indexed line/UTF-8 byte char). " +
  "Use elm_query for definition, references, symbols, diagnostics, code_actions, and dry_run previews.";

const DIRECT_TOOLS = [
  {
    name: "elm_rename",
    description: "Type-aware project-wide rename for Elm type, variant, function, or record field (kind?: variant|type|function|field).",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string" },
        old_name: { type: "string" },
        new_name: { type: "string" },
        kind: { type: "string" },
        type: { type: "string" },
      },
      required: ["file", "old_name", "new_name"],
    },
  },
  {
    name: "elm_move_function",
    description: "Move top-level Elm function to target .elm file and update all imports and callers.",
    inputSchema: {
      type: "object",
      properties: { file: { type: "string" }, name: { type: "string" }, target: { type: "string" } },
      required: ["file", "name", "target"],
    },
  },
  {
    name: "elm_add_variant",
    description: "Add variant to Elm custom type and insert Debug.todo or custom case branches project-wide.",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string" },
        type: { type: "string" },
        variant: { type: "string" },
        args: { type: "string" },
        branches: { type: "array" },
      },
      required: ["file", "type", "variant"],
    },
  },
  {
    name: "elm_remove_variant",
    description: "Remove Elm variant, delete its case branches, and replace constructor uses with Debug.todo.",
    inputSchema: {
      type: "object",
      properties: { file: { type: "string" }, name: { type: "string" }, type: { type: "string" } },
      required: ["file", "name"],
    },
  },
  {
    name: "elm_remove_field",
    description: "Remove Elm record field and update all literals, patterns, and updates project-wide.",
    inputSchema: {
      type: "object",
      properties: { file: { type: "string" }, name: { type: "string" }, type: { type: "string" } },
      required: ["file", "name"],
    },
  },
];

const ELM_QUERY_TOOL = {
  name: "elm_query",
  description:
    "Read-only Elm LSP queries (0-indexed line/UTF-8 byte char): definition, references, symbols, diagnostics, code_actions, notify_file_changed, help(action?).",
  inputSchema: QUERY_SCHEMA,
  annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: true },
};

const READ_ONLY_QUERY_TOOL = {
  ...ELM_QUERY_TOOL,
  description:
    "Read-only Elm LSP queries (0-indexed line/UTF-8 byte char): definition, references, symbols, diagnostics, code_actions, notify_file_changed, add_variant/remove_variant/remove_field(dry_run:true), help(action?).",
};

const ELM_EDIT_TOOL = {
  name: "elm_edit",
  description: "Other Elm file edits: format, apply_code_action, rename_file, move_file, erd, help(action?).",
  inputSchema: QUERY_SCHEMA,
  annotations: { destructiveHint: false },
};

const DEFAULT_TOOLS = [...DIRECT_TOOLS, ELM_QUERY_TOOL, ELM_EDIT_TOOL];
const DIRECT_TOOL_ACTIONS = new Map(DIRECT_TOOLS.map((t) => [t.name, t.name.slice(4)]));

const ACTION_HELP = {
  definition: "definition(file, line, char) -> Go to symbol definition (0-indexed line, UTF-8 byte char).",
  references: "references(file, line, char) -> Find all references across the project (type-aware for fields).",
  symbols: "symbols(file, offset?, limit?) -> List symbols in file (default limit 50).",
  diagnostics: "diagnostics(file) -> Compile file and its imports. Use the entry module to check the whole project.",
  format: "format(file) -> Format an Elm file using elm-format.",
  code_actions:
    "code_actions(file, line, char, end_line?, end_char?, apply?) -> List actions for range, or pass apply:'<title>' to execute.",
  rename:
    "elm_rename(file, old_name, new_name, kind?, type?, line?, char?) -> Rename across project. kind: variant|type|function|field. Pass type to disambiguate fields/variants, or 0-indexed line/char.",
  move_function:
    "elm_move_function(file, name, target, line?, char?) -> Move top-level function to target .elm file and update imports/callers.",
  rename_file:
    "rename_file(file, new_name) -> Rename .elm file (filename only, e.g. 'New.elm') and update module, imports, and exposed-modules.",
  move_file:
    "move_file(file, target) -> Move .elm file (absolute or relative to elm.json root, e.g. 'src/Sub/File.elm') and update module/imports.",
  notify_file_changed: "notify_file_changed(old_path, new_path) -> Update LSP index after external file rename/move.",
  add_variant:
    "elm_add_variant(file, type, variant, args?, branches?, dry_run?) -> Pass dry_run:true to preview cases. args e.g. 'Int String'. branches: 'AddDebug' | {AddCode:'expr'} | {AddCodeWithImports:{imports:['Mod'],code:'expr'}}.",
  remove_variant:
    "elm_remove_variant(file, name, type?, line?, char?, dry_run?) -> Pass dry_run:true to preview. Constructors become Debug.todo and pattern branches are removed.",
  remove_field:
    "elm_remove_field(file, name, type?, line?, char?, dry_run?) -> Pass dry_run:true to preview. Uses whole-project type inference.",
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

const TOOLS_BY_NAME = new Map([...tools, AUTO_RENAME_TOOL].map((tool) => [tool.name, tool]));
const SCHEMAS_BY_NAME = new Map([...tools, AUTO_RENAME_TOOL].map((tool) => [tool.name, z.object(tool.input)]));

const LOCATE_INFO = {
  elm_rename: { param: "old_name", kinds: (s) => (/^\p{Lu}/u.test(s) ? ["type", "variant"] : ["function", "field"]) },
  elm_rename_type: { param: "old_name", kinds: () => ["type"] },
  elm_rename_variant: { param: "old_name", kinds: () => ["variant"] },
  elm_rename_function: { param: "old_name", kinds: () => ["function"] },
  elm_rename_field: { param: "old_name", kinds: () => ["field"] },
  elm_remove_variant: { param: "variant_name", kinds: () => ["variant"] },
  elm_prepare_remove_variant: { param: "variant_name", kinds: () => ["variant"] },
  elm_remove_field: { param: "field_name", kinds: () => ["field"] },
  elm_prepare_remove_field: { param: "field_name", kinds: () => ["field"] },
  elm_move_function: { param: "function_name", kinds: () => ["function"] },
};

const IDENT_CHAR = /[\p{L}\d_]/u;

function findSymbolByteOffset(lineText, symbol, startIdx = 0) {
  let idx = lineText.indexOf(symbol, startIdx);
  while (idx !== -1) {
    const before = idx === 0 ? "" : lineText[idx - 1];
    const after = idx + symbol.length >= lineText.length ? "" : lineText[idx + symbol.length];
    if (!IDENT_CHAR.test(before) && !IDENT_CHAR.test(after)) {
      return Buffer.byteLength(lineText.slice(0, idx), "utf-8");
    }
    idx = lineText.indexOf(symbol, idx + 1);
  }
  return null;
}

// Fast synchronous position adjustment when `line` is given explicitly.
// Returns `{ needsScan: true }` when `line` is omitted or points at a `module <Name>` header.
function adjustExplicitPosition(filePath, line, character, symbol, toolName) {
  if (typeof filePath !== "string" || typeof symbol !== "string" || !symbol) {
    return { line, character, needsScan: false };
  }
  if (line === undefined) return { line, character, needsScan: true };
  if (!Number.isInteger(line) || line < 0) return { line, character, needsScan: false };

  let lines;
  try {
    lines = readFileSync(resolve(filePath), "utf-8").split("\n");
  } catch {
    return { line, character, needsScan: false };
  }

  const startInLine = (text) => (toolName.includes("variant") && /^\s*type\s/.test(text) ? Math.max(0, text.indexOf("=")) : 0);
  const lineText = lines[line];
  if (lineText !== undefined) {
    // Calling rename/remove on the module name in `module Foo exposing (Foo)` should locate the declaration, not the module name.
    const modMatch = /^\s*(?:port\s+)?module\s+([\p{L}\d_.]+)/u.exec(lineText);
    if (
      modMatch &&
      modMatch[1].split(".").at(-1) === symbol &&
      (character === undefined || character < Buffer.byteLength(modMatch[0], "utf-8"))
    ) {
      return { line, character, needsScan: true };
    }
    if (Number.isInteger(character) && character >= 0) {
      const buf = Buffer.from(lineText, "utf-8");
      if (buf.subarray(character, character + Buffer.byteLength(symbol, "utf-8")).toString("utf-8") === symbol) {
        return { line, character, needsScan: false };
      }
    }
    const found = findSymbolByteOffset(lineText, symbol, startInLine(lineText));
    if (found !== null) return { line, character: found, needsScan: false };
  }
  if (character === undefined && line > 0 && lines[line - 1] !== undefined) {
    const prev = findSymbolByteOffset(lines[line - 1], symbol, startInLine(lines[line - 1]));
    if (prev !== null) return { line: line - 1, character: prev, needsScan: false };
  }
  return { line, character, needsScan: false };
}

async function resolveWithAstLocate(toolName, mapped, symbol, container) {
  const kinds = LOCATE_INFO[toolName].kinds(symbol);
  const matches = await locateDeclarations(mapped.file_path, symbol, kinds, container);
  if (!matches) {
    throw new ToolError(`Could not parse ${mapped.file_path} to locate '${symbol}'. Pass 0-indexed line explicitly.`);
  }
  if (matches.length === 1) {
    mapped.line = matches[0].line;
    mapped.character = matches[0].character;
    return;
  }
  if (matches.length > 1) {
    const containers = [...new Set(matches.map((m) => m.container).filter(Boolean))];
    const kindNames = [...new Set(matches.map((m) => m.kind))];
    const hint =
      containers.length > 1
        ? `Pass type (${containers.map((c) => `"${c}"`).join(" or ")})`
        : kindNames.length > 1
          ? `Pass kind (${kindNames.map((k) => `"${k}"`).join(" or ")})`
          : "Pass exact 0-indexed line and char";
    const choices = matches
      .map((m) => `line=${m.line} char=${m.character} (${m.container ? `${m.kind} in ${m.container}` : m.kind})`)
      .join(", ");
    throw new ToolError(`Multiple declarations of '${symbol}' in ${mapped.file_path} (0-indexed): ${choices}. ${hint}.`);
  }
  const scope = container ? ` in '${container}'` : "";
  throw new ToolError(`Could not find declaration of '${symbol}'${scope} in ${mapped.file_path}. Pass 0-indexed line explicitly.`);
}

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
  const httpOnly = Object.keys(values).filter((option) => HTTP_OPTIONS.includes(option));
  if (!http && httpOnly.length > 0) {
    throw new UsageError(`${httpOnly.join(" and ")} can only be used with --http`);
  }
  const port = values["--port"] || env.MCP_PORT || "3333";
  if (http && !(/^\d+$/.test(port) && Number(port) >= 1 && Number(port) <= 65535)) {
    throw new UsageError(`Invalid port: ${port}`);
  }
  const buildMemory = Number(values["--build-memory"] ?? 0);
  if (!(buildMemory >= 0 && buildMemory < Infinity)) {
    throw new UsageError(`Invalid number of gigabytes: ${values["--build-memory"]}`);
  }
  const noMigrations = (values["--no-migrations"] ?? "").split(delimiter).filter(Boolean);
  return { flags, http, host: values["--host"] || env.MCP_HOST || "127.0.0.1", port: Number(port), buildMemory, noMigrations };
}

// Parameter aliases from concise MCP names to the canonical field names in tools.mjs.
const PARAM_ALIASES = {
  file_path: ["file_path", "file", "path"],
  character: ["character", "char", "col"],
  start_line: ["start_line", "line"],
  start_char: ["start_char", "character", "char", "col"],
  action_title: ["action_title", "apply", "title"],
  old_name: ["old_name", "name"],
  newName: ["newName", "new_name"],
  new_name: ["new_name", "newName"],
  function_name: ["function_name", "name"],
  target_module: ["target_module", "target"],
  target_path: ["target_path", "target"],
  old_path: ["old_path", "file", "file_path"],
  new_path: ["new_path", "target", "target_path"],
  type_name: ["type_name", "type", "name"],
  new_variant_name: ["new_variant_name", "variant", "new_name"],
  variant_args: ["variant_args", "args"],
  variant_name: ["variant_name", "name"],
  field_name: ["field_name", "name"],
};

// Map short canonical params (and legacy aliases) to the exact keys declared on tool.input.
function mapToolArgs(tool, p) {
  const out = {};
  for (const key of Object.keys(tool.input)) {
    const sources = PARAM_ALIASES[key] || [key];
    for (const src of sources) {
      if (p[src] !== undefined) {
        out[key] = p[src];
        break;
      }
    }
  }
  if (tool.name === "elm_code_actions" || tool.name === "elm_apply_code_action") {
    if (out.end_line === undefined) out.end_line = out.start_line;
    if (out.end_char === undefined) out.end_char = out.start_char;
  } else if (tool.name === "elm_add_variant" && Array.isArray(out.branches) && out.branches.length === 0) {
    delete out.branches;
  }
  return out;
}

const SIMPLE_ACTIONS = new Set([
  "definition",
  "references",
  "symbols",
  "diagnostics",
  "format",
  "move_function",
  "rename_file",
  "move_file",
  "notify_file_changed",
]);
const DRY_RUN_ACTIONS = new Set(["add_variant", "remove_variant", "remove_field"]);
const RENAME_KINDS = new Set(["variant", "type", "function", "field"]);

function resolveToolCall(name, rawArgs) {
  const isObj = rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs);
  let rawAction;
  let p;
  const directAction = DIRECT_TOOL_ACTIONS.get(name);
  if (directAction) {
    if (!isObj) throw new McpError(ErrorCode.InvalidParams, `Arguments for '${name}' must be an object`);
    rawAction = directAction;
    p = rawArgs;
  } else if (name === "elm_query" || name === "elm_edit" || name === "elm") {
    if (!isObj) throw new McpError(ErrorCode.InvalidParams, "Arguments must be an object with an 'action' string");
    const { action, params, ...rest } = rawArgs;
    if (typeof action !== "string" || action.trim() === "") {
      throw new McpError(ErrorCode.InvalidParams, `Missing 'action'. Valid: ${Object.keys(ACTION_HELP).join(", ")}, help`);
    }
    rawAction = action;
    p = { ...rest, ...(params && typeof params === "object" && !Array.isArray(params) ? params : {}) };
  } else if (TOOLS_BY_NAME.has(name)) {
    // Keep all 22+ individual elm_* tools callable by name (as in 0.3.69) so open sessions
    // do not break on upgrade, while tools/list stays at the 7 minimal tools.
    if (!isObj) throw new McpError(ErrorCode.InvalidParams, `Arguments for '${name}' must be an object`);
    return { kind: "tool", action: name, tool: TOOLS_BY_NAME.get(name), schema: SCHEMAS_BY_NAME.get(name), p: rawArgs };
  } else {
    throw new McpError(ErrorCode.InvalidParams, `Tool ${name} not found.`);
  }

  const normalized = rawAction.trim().replace(/^elm_/, "");
  const alias = ACTION_ALIASES[normalized];
  const action = alias ? alias[0] : normalized;
  if (alias) p = { ...alias[1], ...p };
  if (action === "help") return { kind: "help", p };

  let toolName;
  if (SIMPLE_ACTIONS.has(action)) {
    toolName = `elm_${action}`;
  } else if (DRY_RUN_ACTIONS.has(action)) {
    toolName = p.dry_run || p.prepare ? `elm_prepare_${action}` : `elm_${action}`;
  } else if (action === "code_actions") {
    toolName = p._requireApply || (p.apply ?? p.action_title ?? p.title) !== undefined ? "elm_apply_code_action" : "elm_code_actions";
  } else if (action === "rename") {
    if (p.kind === undefined) toolName = "elm_rename";
    else if (RENAME_KINDS.has(p.kind)) toolName = `elm_rename_${p.kind}`;
    else throw new McpError(ErrorCode.InvalidParams, `Invalid rename kind "${p.kind}". Use variant|type|function|field`);
  } else if (action === "erd") {
    toolName = "elm_generate_erd";
  } else {
    throw new McpError(ErrorCode.InvalidParams, `Unknown action "${rawAction}". Valid: ${Object.keys(ACTION_HELP).join(", ")}, help`);
  }

  return { kind: "tool", action: rawAction, tool: TOOLS_BY_NAME.get(toolName), schema: SCHEMAS_BY_NAME.get(toolName), p };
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

function validateArgs(toolName, schema, mapped) {
  const checked = schema.safeParse(mapped);
  if (!checked.success) {
    throw new McpError(ErrorCode.InvalidParams, `Input validation error: Invalid arguments for ${toolName}: ${checked.error.message}`);
  }
  return checked.data;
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
    { name: "elr", version: "0.4.1" },
    { capabilities: { tools: {} }, instructions: readOnly ? INSTRUCTIONS_READ_ONLY : INSTRUCTIONS }
  );

  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: readOnly ? [READ_ONLY_QUERY_TOOL] : DEFAULT_TOOLS,
  }));

  // Validate synchronously so two calls that arrive together take their turns in arrival order.
  server.setRequestHandler(CallToolRequestSchema, async ({ params }, { signal }) => {
    try {
      if (readOnly && params.name === "elm_edit") {
        throw new McpError(ErrorCode.InvalidParams, 'Tool "elm_edit" is disabled in --read-only mode');
      }
      const resolved = resolveToolCall(params.name, params.arguments);
      if (resolved.kind === "help") {
        return { content: [{ type: "text", text: formatHelp(resolved.p, readOnly) }] };
      }

      const { action, tool, schema, p } = resolved;
      if (readOnly && !tool.readOnly) {
        throw new McpError(ErrorCode.InvalidParams, `Action "${action}" is disabled in --read-only mode`);
      }
      if (params.name === "elm_query" && !tool.readOnly) {
        throw new McpError(
          ErrorCode.InvalidParams,
          `Action "${action}" edits files; call elm_edit (or its direct tool) instead of read-only elm_query`
        );
      }

      const mapped = mapToolArgs(tool, p);
      const locateInfo = LOCATE_INFO[tool.name];
      const symbol = locateInfo ? mapped[locateInfo.param] : undefined;
      let needsScan = false;
      if (locateInfo && symbol) {
        const adjusted = adjustExplicitPosition(mapped.file_path, mapped.line, mapped.character, symbol, tool.name);
        mapped.line = adjusted.line;
        if (adjusted.character !== undefined) mapped.character = adjusted.character;
        needsScan = adjusted.needsScan;
      }

      let call;
      if (needsScan) {
        const rawContainer = p.type ?? p.type_name;
        const container = typeof rawContainer === "string" && rawContainer.trim() ? rawContainer.trim() : undefined;
        call = runInTurn(
          {
            run: async () => {
              await resolveWithAstLocate(tool.name, mapped, symbol, container);
              return tool.run(validateArgs(tool.name, schema, mapped));
            },
          },
          mapped,
          signal
        );
      } else {
        call = runInTurn(tool, validateArgs(tool.name, schema, mapped), signal);
      }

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

// Find the Elm project root at cwd or in a direct child directory (for --elm-projects-only and pre-warming).
function findElmProjectRoot() {
  const cwd = process.cwd();
  if (existsSync(join(cwd, "elm.json"))) return cwd;
  try {
    for (const entry of readdirSync(cwd)) {
      const sub = join(cwd, entry);
      try {
        if (statSync(sub).isDirectory() && existsSync(join(sub, "elm.json"))) {
          return sub;
        }
      } catch {
        // Ignore broken symlinks or unreadable entries
      }
    }
  } catch {
    // Ignore unreadable directories
  }
  return null;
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

// The transport of the session that a request names, which the request holds open. Null when there is
// none, and then the request is answered: a client starts a new session when it reads a 404.
function sessionTransport(req, res, sessions) {
  const id = req.headers["mcp-session-id"];
  if (!id) {
    sendJsonError(res, 400, -32000, "Bad Request: Mcp-Session-Id header is required");
    return null;
  }
  const transport = sessions.transport(id);
  if (!transport) {
    sendJsonError(res, 404, -32001, "Session not found");
    return null;
  }
  sessions.hold(id, res);
  return transport;
}

async function handleHttpRequest(req, res, sessions, { serverOptions, transportOptions }) {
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
          sessions.add(sessionId, transport);
          sessions.hold(sessionId, res);
        },
      });
      transport.onclose = () => sessions.delete(transport.sessionId);

      const server = createMcpServer(serverOptions);
      await server.connect(transport);
    } else {
      transport = sessionTransport(req, res, sessions);
      if (!transport) return;
    }

    await transport.handleRequest(req, res, parsedBody);
    return;
  }

  if (req.method === "GET" || req.method === "DELETE") {
    await sessionTransport(req, res, sessions)?.handleRequest(req, res);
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
  const sessions = new Sessions();
  const options = { serverOptions, transportOptions: {} };
  const server = createHttpServer((req, res) => {
    handleHttpRequest(req, res, sessions, options).catch((error) => {
      console.error("MCP HTTP server error:", error);
      if (!res.headersSent) {
        res.statusCode = 500;
        res.end("Internal server error");
      }
    });
  });

  // Node.js closes a connection after five idle seconds, which is about as long as a model thinks between
  // two calls, and a call that goes out on it at that moment is lost
  server.keepAliveTimeout = SESSION_IDLE_MS;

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
  const { flags, http, host, port, buildMemory, noMigrations } = parseArguments(process.argv.slice(2), process.env);
  if (flags.has("--help") || flags.has("-h")) {
    console.log(USAGE);
    return;
  }

  const serverOptions = { readOnly: flags.has("--read-only") };
  const projectRoot = findElmProjectRoot();

  if (flags.has("--elm-projects-only") && !projectRoot) {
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
    console.error("Run node scripts/setup.mjs to build it");
    process.exit(1);
  }

  if (flags.has("--project-tools")) {
    allowProjectTools();
  }
  refuseMigrationsIn(noMigrations);
  needMemoryToBuild(buildMemory);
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
  // Pre-warm the language server in the background so Turn 1 pays no spawn/index latency.
  if (projectRoot) {
    ensureClient(asSpelledOnDisk(projectRoot)).catch(() => {});
  }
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
