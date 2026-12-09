#!/usr/bin/env node
/**
 * Minimal-context MCP wrapper for Rust Elm LSP.
 * Exposes 5 direct refactoring tools + 1 `elm_query` tool (or `elm_query` only with --read-only),
 * backed by tools.mjs, over stdio or streamable HTTP.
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

const WRITE_ANNOTATIONS = { readOnlyHint: false, destructiveHint: true, openWorldHint: true };
const QUERY_SCHEMA = {
  type: "object",
  properties: { action: { type: "string" }, params: { type: "object" } },
  required: ["action"],
};

const INSTRUCTIONS =
  "Call elm_rename, elm_move_function, elm_add_variant, elm_remove_variant, or elm_remove_field as your FIRST tool call for any Elm refactoring (do NOT Read, Grep, or run Bash first). " +
  "Omit line/char to auto-find; one call updates all Elm files project-wide (type-aware record fields, exposing lists, imports, callers, case branches, Debug.todo). " +
  "Then verify with the compiler only; never edit comments, strings, or non-Elm files. (Abs paths, 0-indexed line/UTF-8 byte char.)";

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
        line: { type: "integer" },
        char: { type: "integer" },
        kind: { type: "string" },
      },
      required: ["file", "old_name", "new_name"],
    },
    annotations: WRITE_ANNOTATIONS,
  },
  {
    name: "elm_move_function",
    description: "Move top-level Elm function to target .elm file and update all imports and callers.",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string" },
        name: { type: "string" },
        target: { type: "string" },
        line: { type: "integer" },
        char: { type: "integer" },
      },
      required: ["file", "name", "target"],
    },
    annotations: WRITE_ANNOTATIONS,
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
    annotations: WRITE_ANNOTATIONS,
  },
  {
    name: "elm_remove_variant",
    description: "Remove Elm variant, delete its case branches, and replace constructor uses with Debug.todo.",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string" },
        name: { type: "string" },
        line: { type: "integer" },
        char: { type: "integer" },
      },
      required: ["file", "name"],
    },
    annotations: WRITE_ANNOTATIONS,
  },
  {
    name: "elm_remove_field",
    description: "Remove Elm record field and update all literals, patterns, and updates project-wide.",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string" },
        name: { type: "string" },
        line: { type: "integer" },
        char: { type: "integer" },
      },
      required: ["file", "name"],
    },
    annotations: WRITE_ANNOTATIONS,
  },
];

const ELM_QUERY_TOOL = {
  name: "elm_query",
  description:
    "Elm LSP queries & file ops: " +
    "definition|references(file,line,char), symbols(file,offset?,limit?), diagnostics|format(file), " +
    "code_actions(file,line,char,end_line?,end_char?,apply?), rename_file(file,new_name), move_file(file,target), " +
    "notify_file_changed(old_path,new_path), erd(file,type), help(action?).",
  inputSchema: QUERY_SCHEMA,
  annotations: { readOnlyHint: false, destructiveHint: false, openWorldHint: true },
};

const ELM_QUERY_READ_ONLY = {
  name: "elm_query",
  description:
    "Elm LSP read-only: " +
    "definition|references(file,line,char), symbols(file,offset?,limit?), diagnostics(file), " +
    "code_actions(file,line,char,end_line?,end_char?), notify_file_changed(old_path,new_path), " +
    "add_variant(file,type,variant,dry_run:true), remove_variant|remove_field(file,name?,line?,char?,dry_run:true), help(action?).",
  inputSchema: QUERY_SCHEMA,
  annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: true },
};

const DEFAULT_TOOLS = [...DIRECT_TOOLS, ELM_QUERY_TOOL];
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
    "elm_rename(file, old_name, new_name, line?, char?, kind?) -> Rename across project. kind: variant|type|function|field (auto-detected if omitted). Omit line/char to auto-find declaration.",
  move_function:
    "elm_move_function(file, name, target, line?, char?) -> Move top-level function to target .elm file and update imports/callers. Omit line to auto-find.",
  rename_file:
    "rename_file(file, new_name) -> Rename .elm file (filename only, e.g. 'New.elm') and update module, imports, and exposed-modules.",
  move_file:
    "move_file(file, target) -> Move .elm file (absolute or relative to elm.json root, e.g. 'src/Sub/File.elm') and update module/imports.",
  notify_file_changed: "notify_file_changed(old_path, new_path) -> Update LSP index after external file rename/move.",
  add_variant:
    "elm_add_variant(file, type, variant, args?, branches?, dry_run?) -> Pass dry_run:true to preview cases. args e.g. 'Int String'. branches matches casesNeedingBranch: 'AddDebug' | {AddCode:'expr'} | {AddCodeWithImports:{imports:['Mod'],code:'expr'}}.",
  remove_variant:
    "elm_remove_variant(file, name, line?, char?, dry_run?) -> Pass dry_run:true to preview. Constructors become Debug.todo and pattern branches are removed. Omit line/char to auto-find.",
  remove_field:
    "elm_remove_field(file, name, line?, char?, dry_run?) -> Pass dry_run:true to preview. Uses whole-project type inference. Omit line/char to auto-find.",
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

// Auto-detect rename when `kind` is omitted in `elm_rename`.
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

const IDENT_CHAR = /[\p{L}\d_]/u;
const escapeRegex = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const byteOffset = (lineText, utf16Index) => Buffer.byteLength(lineText.slice(0, utf16Index), "utf-8");

// Replace Elm comments and string contents with spaces, preserving line structure and 1:1 UTF-16 indexes.
function stripElmCommentsAndStrings(text) {
  let out = "";
  let i = 0;
  let blockDepth = 0;
  while (i < text.length) {
    if (blockDepth > 0) {
      if (text.startsWith("{-", i)) {
        blockDepth++;
        out += "  ";
        i += 2;
      } else if (text.startsWith("-}", i)) {
        blockDepth--;
        out += "  ";
        i += 2;
      } else {
        out += text[i] === "\n" ? "\n" : " ";
        i++;
      }
    } else if (text.startsWith("{-", i)) {
      blockDepth = 1;
      out += "  ";
      i += 2;
    } else if (text.startsWith("--", i)) {
      const nl = text.indexOf("\n", i);
      const end = nl === -1 ? text.length : nl;
      out += " ".repeat(end - i);
      i = end;
    } else if (text.startsWith('"""', i)) {
      out += "   ";
      i += 3;
      while (i < text.length && !text.startsWith('"""', i)) {
        if (text[i] === "\\" && i + 1 < text.length) {
          out += text[i + 1] === "\n" ? " \n" : "  ";
          i += 2;
        } else {
          out += text[i] === "\n" ? "\n" : " ";
          i++;
        }
      }
      if (text.startsWith('"""', i)) {
        out += "   ";
        i += 3;
      }
    } else if (text[i] === '"') {
      out += " ";
      i++;
      while (i < text.length && text[i] !== '"' && text[i] !== "\n") {
        if (text[i] === "\\" && i + 1 < text.length) {
          out += "  ";
          i += 2;
        } else {
          out += " ";
          i++;
        }
      }
      if (text[i] === '"') {
        out += " ";
        i++;
      }
    } else {
      out += text[i];
      i++;
    }
  }
  return out;
}

function findSymbolByteOffset(lineText, symbol, startIdx = 0) {
  let idx = lineText.indexOf(symbol, startIdx);
  while (idx !== -1) {
    const before = idx === 0 ? "" : lineText[idx - 1];
    const after = idx + symbol.length >= lineText.length ? "" : lineText[idx + symbol.length];
    if (!IDENT_CHAR.test(before) && !IDENT_CHAR.test(after)) {
      return byteOffset(lineText, idx);
    }
    idx = lineText.indexOf(symbol, idx + 1);
  }
  return null;
}

const SYMBOL_PARAM_FOR = {
  elm_rename: "old_name",
  elm_rename_variant: "old_name",
  elm_rename_type: "old_name",
  elm_rename_function: "old_name",
  elm_rename_field: "old_name",
  elm_remove_variant: "variant_name",
  elm_prepare_remove_variant: "variant_name",
  elm_remove_field: "field_name",
  elm_prepare_remove_field: "field_name",
  elm_move_function: "function_name",
};

const ELM_KEYWORDS = new Set(["module", "port", "import", "type", "infix", "effect", "where"]);

function findDeclarations(rawText, symbol, toolName) {
  const lines = rawText.split("\n");
  const stripped = stripElmCommentsAndStrings(rawText).split("\n");
  const esc = escapeRegex(symbol);
  const isUpper = /^\p{Lu}/u.test(symbol);
  const wantType = toolName === "elm_rename_type" || (toolName === "elm_rename" && isUpper);
  const wantVariant =
    toolName === "elm_rename_variant" ||
    toolName === "elm_remove_variant" ||
    toolName === "elm_prepare_remove_variant" ||
    (toolName === "elm_rename" && isUpper);
  const wantFunc =
    toolName === "elm_rename_function" || toolName === "elm_move_function" || (toolName === "elm_rename" && !isUpper);
  const wantField =
    toolName === "elm_rename_field" ||
    toolName === "elm_remove_field" ||
    toolName === "elm_prepare_remove_field" ||
    (toolName === "elm_rename" && !isUpper);

  const typeNameRe = new RegExp(`^\\s*(${esc})(?![\\p{L}\\d_])`, "u");
  const typeRe = new RegExp(`^type\\s+(?:alias\\s+)?(${esc})(?![\\p{L}\\d_])`, "u");
  const variantRe = new RegExp(`[=|]\\s*(${esc})(?![\\p{L}\\d_])`, "gu");
  const funcRe = new RegExp(`^(${esc})(?=\\s*[:=]|\\s+\\S)`, "u");
  const fieldRe = new RegExp(`(?:[{,|]\\s*)(${esc})\\s*:(?!:)`, "gu");

  const hits = [];
  let block = null;
  let seenFunc = false;

  for (let i = 0; i < stripped.length; i++) {
    const s = stripped[i];
    if (/^\S/.test(s)) {
      const aliasMatch = /^type\s+alias(?:\s+([\p{L}\d_]+))?(?![\p{L}\d_])/u.exec(s);
      const customMatch = !aliasMatch ? /^type(?:\s+([\p{L}\d_]+))?(?![\p{L}\d_])/u.exec(s) : null;
      block = aliasMatch
        ? { kind: "alias", name: aliasMatch[1] || null }
        : customMatch
          ? { kind: "custom", name: customMatch[1] || null }
          : null;
    } else if (block && block.name === null && /\S/.test(s)) {
      const nameMatch = /^\s*([\p{L}\d_]+)/u.exec(s);
      if (nameMatch) {
        block.name = nameMatch[1];
        if (wantType && typeNameRe.test(s)) {
          const idx = s.indexOf(symbol);
          hits.push({ line: i, character: byteOffset(lines[i], idx), kind: "type", label: `type ${symbol}` });
        }
      }
    }

    if (wantType) {
      const m = typeRe.exec(s);
      if (m) {
        const idx = s.indexOf(symbol, m[0].length - symbol.length);
        hits.push({ line: i, character: byteOffset(lines[i], idx), kind: "type", label: `type ${symbol}` });
      }
    }
    if (wantVariant && block?.kind === "custom") {
      variantRe.lastIndex = 0;
      for (let m; (m = variantRe.exec(s)) !== null; ) {
        const idx = m.index + m[0].length - symbol.length;
        hits.push({ line: i, character: byteOffset(lines[i], idx), kind: "variant", label: `variant of ${block.name}` });
      }
    }
    if (wantFunc && block === null && !ELM_KEYWORDS.has(symbol) && funcRe.test(s)) {
      if (!seenFunc) {
        seenFunc = true;
        hits.push({ line: i, character: 0, kind: "function", label: `function ${symbol}` });
      }
    }
    if (wantField && block?.kind === "alias") {
      fieldRe.lastIndex = 0;
      for (let m; (m = fieldRe.exec(s)) !== null; ) {
        const idx = s.indexOf(symbol, m.index);
        hits.push({ line: i, character: byteOffset(lines[i], idx), kind: "field", label: `field in ${block.name}` });
      }
    }
  }
  return hits;
}

// Resolve (line, UTF-8 byte char) automatically when omitted, off by a few columns, or pointing at a module header.
function locateSymbol(filePath, line, character, symbol, toolName) {
  if (typeof filePath !== "string" || typeof symbol !== "string" || !symbol) {
    return { line, character };
  }
  let rawText;
  try {
    rawText = readFileSync(resolve(filePath), "utf-8");
  } catch {
    return { line, character };
  }
  const lines = rawText.split("\n");

  const scanFile = () => {
    const hits = findDeclarations(rawText, symbol, toolName);
    if (hits.length === 1) return { line: hits[0].line, character: hits[0].character };
    if (hits.length > 1) {
      const choices = hits.map((h) => `line=${h.line} char=${h.character} (${h.label})`).join(", ");
      throw new ToolError(
        `Multiple declarations of '${symbol}' in ${filePath} (0-indexed): ${choices}. Pass exact 0-indexed line (and char or kind) to disambiguate.`
      );
    }
    throw new ToolError(`Could not find declaration of '${symbol}' in ${filePath}. Pass line (0-indexed) explicitly.`);
  };

  if (line === undefined) return scanFile();
  if (!Number.isInteger(line) || line < 0) return { line, character };

  const startInLine = (text) => (toolName.includes("variant") && /^\s*type\s/.test(text) ? Math.max(0, text.indexOf("=")) : 0);
  const lineText = lines[line];
  if (lineText !== undefined) {
    // Calling rename/remove pointing at the module name in `module Foo exposing (Foo)` should find the declaration, not the module name.
    const modMatch = /^\s*(?:port\s+)?module\s+([\p{L}\d_.]+)/u.exec(lineText);
    if (
      modMatch &&
      modMatch[1].split(".").at(-1) === symbol &&
      (character === undefined || character < Buffer.byteLength(modMatch[0], "utf-8"))
    ) {
      return scanFile();
    }
    if (Number.isInteger(character) && character >= 0) {
      const buf = Buffer.from(lineText, "utf-8");
      if (buf.subarray(character, character + Buffer.byteLength(symbol, "utf-8")).toString("utf-8") === symbol) {
        return { line, character };
      }
    }
    const found = findSymbolByteOffset(lineText, symbol, startInLine(lineText));
    if (found !== null) return { line, character: found };
  }
  if (character === undefined && line > 0 && lines[line - 1] !== undefined) {
    const prev = findSymbolByteOffset(lines[line - 1], symbol, startInLine(lines[line - 1]));
    if (prev !== null) return { line: line - 1, character: prev };
  }
  return { line, character };
}

const RENAME_TOOLS = new Set(["elm_rename", "elm_rename_variant", "elm_rename_type", "elm_rename_function", "elm_rename_field"]);
const DONE_NOTES = new Map([
  ["elm_add_variant", "\nAll Elm files updated; run the compiler to verify."],
  ["elm_remove_variant", "\nAll Elm files updated; run the compiler to verify."],
  ["elm_remove_field", "\nAll Elm files updated; run the compiler to verify."],
]);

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
      return { file_path, start_line, start_char, end_line: p.end_line ?? start_line, end_char: p.end_char ?? start_char };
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
      return { file_path, line: p.line, character, old_name: p.old_name ?? p.name, newName: p.newName ?? p.new_name };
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
      return { old_path: p.old_path ?? p.file ?? p.file_path, new_path: p.new_path ?? p.target ?? p.target_path };
    case "elm_prepare_add_variant":
      return { file_path, type_name: p.type_name ?? p.type, new_variant_name: p.new_variant_name ?? p.variant ?? p.new_name };
    case "elm_add_variant": {
      const branches = Array.isArray(p.branches) && p.branches.length === 0 ? undefined : p.branches;
      return {
        file_path,
        type_name: p.type_name ?? p.type,
        new_variant_name: p.new_variant_name ?? p.variant ?? p.new_name,
        ...(p.variant_args !== undefined || p.args !== undefined ? { variant_args: p.variant_args ?? p.args } : {}),
        ...(branches !== undefined && { branches }),
      };
    }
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

function resolveToolCall(name, rawArgs) {
  let rawAction;
  let p;
  const directAction = DIRECT_TOOL_ACTIONS.get(name);
  if (directAction) {
    if (!rawArgs || typeof rawArgs !== "object" || Array.isArray(rawArgs)) {
      throw new McpError(ErrorCode.InvalidParams, `Arguments for '${name}' must be an object`);
    }
    rawAction = directAction;
    p = rawArgs;
  } else if (name === "elm_query" || name === "elm") {
    if (!rawArgs || typeof rawArgs !== "object" || Array.isArray(rawArgs)) {
      throw new McpError(ErrorCode.InvalidParams, "Arguments must be an object with an 'action' string");
    }
    const { action, params, ...rest } = rawArgs;
    if (typeof action !== "string" || action.trim() === "") {
      throw new McpError(ErrorCode.InvalidParams, `Missing 'action'. Valid: ${Object.keys(ACTION_HELP).join(", ")}, help`);
    }
    rawAction = action;
    const nested = params && typeof params === "object" && !Array.isArray(params) ? params : {};
    p = { ...rest, ...nested };
  } else {
    throw new McpError(ErrorCode.InvalidParams, `Tool ${name} not found.`);
  }

  const normalized = rawAction.trim().replace(/^elm_/, "");
  const alias = ACTION_ALIASES[normalized];
  const action = alias ? alias[0] : normalized;
  if (alias) p = { ...alias[1], ...p };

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
  return { kind: "tool", action: rawAction, tool, schema, p };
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
    { capabilities: { tools: {} }, instructions: readOnly ? INSTRUCTIONS_READ_ONLY : INSTRUCTIONS }
  );

  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: readOnly ? [ELM_QUERY_READ_ONLY] : DEFAULT_TOOLS,
  }));

  // Validate synchronously so two calls that arrive together take their turns in arrival order.
  server.setRequestHandler(CallToolRequestSchema, async ({ params }) => {
    try {
      const resolved = resolveToolCall(params.name, params.arguments);
      if (resolved.kind === "help") {
        return { content: [{ type: "text", text: formatHelp(resolved.p, readOnly) }] };
      }

      const { action, tool, schema, p } = resolved;
      if (readOnly && !tool.readOnly) {
        throw new McpError(ErrorCode.InvalidParams, `Action "${action}" is disabled in --read-only mode`);
      }

      const mapped = mapToolArgs(tool.name, p);
      const symbolKey = SYMBOL_PARAM_FOR[tool.name];
      if (symbolKey && mapped[symbolKey]) {
        const loc = locateSymbol(mapped.file_path, mapped.line, mapped.character, mapped[symbolKey], tool.name);
        mapped.line = loc.line;
        if (loc.character !== undefined) mapped.character = loc.character;
      }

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
        let text = await call;
        if (RENAME_TOOLS.has(tool.name)) {
          text += "\nAll Elm code references updated. Leave string literals, comments, and non-Elm files untouched; run the compiler to verify.";
        } else if (DONE_NOTES.has(tool.name)) {
          text += DONE_NOTES.get(tool.name);
        }
        return { content: [{ type: "text", text }] };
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
