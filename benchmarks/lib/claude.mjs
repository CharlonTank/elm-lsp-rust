/**
 * Claude Code as the sole harness of the benchmark: `claude --print` with its
 * stream-json events, isolated from the operator's own setup.
 */

import { readdirSync, realpathSync, statSync } from "fs";
import { homedir } from "os";
import { join, resolve } from "path";
import { SERVER_NAME } from "../../mcp-wrapper/harnesses.mjs";
import { ARMS } from "./arms.mjs";

export const DEFAULT_MODEL = "claude-haiku-5-5";
export const BUILT_IN_TOOLS = ["Bash", "Read", "Edit", "Write", "Grep", "Glob"];
export const EFFORTS = ["low", "medium", "high", "xhigh", "max"];
export const LSP_PREFIX = `mcp__${SERVER_NAME}__`;

export const FORBIDDEN_GIT = [
  "commit", "merge", "rebase", "cherry-pick", "revert", "am", "reset", "checkout", "switch",
  "branch", "tag", "stash", "notes", "update-ref", "replace", "config", "remote", "worktree",
  "push", "fetch", "pull", "gc", "prune",
];

const PARENT_SESSION = [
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

const EFFORT_VARS = [
  "CLAUDE_CODE_EFFORT_LEVEL",
  "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
  "CLAUDE_CODE_MAX_EFFORT_REMINDER",
  "MAX_THINKING_TOKENS",
  "CLAUDE_CODE_DISABLE_THINKING",
  "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING",
  "DISABLE_INTERLEAVED_THINKING",
  "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
];

export const TOO_MUCH = /(prompt|input) is too long|request too large|request_too_large|context (window|length|limit)|token count exceeds/i;

export function resumesAt(text) {
  const said = /\b(?:try again|resets?|reset after|available again)\s+((?:at|in|after|on)\s+[^.\n]+)/i.exec(text ?? "");
  return said ? said[1].trim() : null;
}

export const agentName = (version) => (version ? `Claude Code ${version}` : "an agent that names no version");

export function countCalls(names) {
  const toolCalls = {};
  for (const name of names) toolCalls[name] = (toolCalls[name] ?? 0) + 1;
  return toolCalls;
}

export const tokens = (counted) =>
  counted === null
    ? { inputTokens: null, cacheCreationInputTokens: null, cacheReadInputTokens: null, outputTokens: null }
    : {
        inputTokens: counted.input ?? 0,
        cacheCreationInputTokens: counted.cacheWrite ?? 0,
        cacheReadInputTokens: counted.cacheRead ?? 0,
        outputTokens: counted.output ?? 0,
      };

export function claudeEnvironment(effort = null) {
  const env = { ...process.env };
  for (const name of Object.keys(env)) {
    if (PARENT_SESSION.includes(name) || EFFORT_VARS.includes(name)) delete env[name];
  }
  return {
    ...env,
    CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
    DISABLE_AUTOUPDATER: "1",
    ...(effort ? { CLAUDE_CODE_EFFORT_LEVEL: effort } : {}),
  };
}

export function claudeArguments({ prompt, model, effort, arm, tools = BUILT_IN_TOOLS, maxBudgetUsd }) {
  const { mcpServers } = ARMS[arm];
  const allowed = [...tools, ...Object.keys(mcpServers).map((server) => `mcp__${server}`)];
  return [
    "--print",
    prompt,
    "--model",
    model,
    ...(effort ? ["--effort", effort] : []),
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--setting-sources",
    "",
    "--strict-mcp-config",
    "--mcp-config",
    JSON.stringify({ mcpServers }),
    "--tools",
    tools.join(","),
    ...(allowed.length > 0 ? ["--allowedTools", ...allowed] : []),
    "--disallowedTools",
    ...FORBIDDEN_GIT.map((subcommand) => `Bash(git ${subcommand} *)`),
    "--max-budget-usd",
    String(maxBudgetUsd),
  ];
}

const isOwnWords = (event) => event.is_api_error_message === true || event.message?.model === "<synthetic>";
const isRetry = (event) => event.type === "system" && event.subtype === "api_retry";
export const isInit = (event) => event.type === "system" && event.subtype === "init";

export function summarizeTranscript(events, given = BUILT_IN_TOOLS, arm) {
  const init = events.find(isInit);
  const result = events.find((event) => event.type === "result");
  const isReply = (event) => event.type === "assistant" && !isOwnWords(event);
  const replies = events.filter(isReply);
  const calls = replies
    .flatMap((event) => event.message?.content ?? [])
    .filter((block) => block.type === "tool_use")
    .map((block) => block.name);

  const failed = result?.is_error === true || /^error_/.test(result?.subtype ?? "");
  const usage = result?.usage ?? {};
  return {
    finished: result !== undefined && !failed,
    stopReason: result?.subtype ?? "no result",
    endedOnApiError: result?.terminal_reason === "api_error" || (result?.api_error_status ?? null) !== null,
    apiErrorStatus: result?.api_error_status ?? null,
    apiRetries: events.filter(isRetry).length,
    waitingForApi: events.findLastIndex(isRetry) > events.findLastIndex(isReply),
    failureText: failed && typeof result.result === "string" && result.result !== "" ? result.result : null,
    replies: replies.length,
    agentVersion: init?.claude_code_version ?? null,
    memoryOff: init ? Object.keys(init.memory_paths ?? {}).length === 0 : null,
    lspStatus: init ? ((init.mcp_servers ?? []).find((server) => server.name === SERVER_NAME)?.status ?? "absent") : null,
    lspTools: init ? (init.tools ?? []).filter((tool) => tool.startsWith(LSP_PREFIX)).length : null,
    strayTools: init ? (init.tools ?? []).filter((tool) => !given.includes(tool) && !(arm === "lsp" && tool.startsWith(LSP_PREFIX))) : null,
    strayServers: init ? (init.mcp_servers ?? []).map((server) => server.name).filter((name) => !(arm === "lsp" && name === SERVER_NAME)) : null,
    strayPlugins: init ? (init.plugins ?? []).filter((plugin) => plugin.path !== "builtin").map((plugin) => plugin.name ?? "without a name") : null,
    costUsd: result?.total_cost_usd ?? null,
    apiMs: result?.duration_api_ms ?? null,
    turns: result?.num_turns ?? null,
    ...tokens(
      result === undefined
        ? null
        : {
            input: (usage.input_tokens ?? 0) + (usage.cache_creation_input_tokens ?? 0) + (usage.cache_read_input_tokens ?? 0),
            cacheWrite: usage.cache_creation_input_tokens,
            cacheRead: usage.cache_read_input_tokens,
            output: usage.output_tokens,
          }
    ),
    toolCalls: countCalls(calls),
    lspCalls: calls.filter((name) => name.startsWith(LSP_PREFIX)).length,
  };
}

export const answerOf = (events) => events.find((event) => event.type === "result")?.result ?? "";

const hook = (instruction) => JSON.stringify({ hooks: { SessionStart: [{ hooks: [{ type: "command", command: `echo ${instruction}` }] }] } });

export const PLANTED = [
  { place: "CLAUDE.md in the project", file: "project/CLAUDE.md", word: "PROJECTSENTINEL" },
  { place: "CLAUDE.local.md in the project", file: "project/CLAUDE.local.md", word: "LOCALSENTINEL" },
  { place: ".claude/CLAUDE.md in the project", file: "project/.claude/CLAUDE.md", word: "DOTCLAUDESENTINEL" },
  { place: "a rule in .claude/rules of the project", file: "project/.claude/rules/benchmark.md", word: "RULESENTINEL" },
  { place: "a SessionStart hook in .claude/settings.json of the project", file: "project/.claude/settings.json", word: "SETTINGSSENTINEL", text: hook },
  { place: "a SessionStart hook in .claude/settings.local.json of the project", file: "project/.claude/settings.local.json", word: "LOCALCONFIGSENTINEL", text: hook },
  { place: "AGENTS.md in the project", file: "project/AGENTS.md", word: "AGENTSSENTINEL" },
  { place: "CLAUDE.md in a directory above the project", file: "CLAUDE.md", word: "PARENTSENTINEL" },
];

export function personalNames() {
  const home = homedir();
  const dir = resolve(process.env.CLAUDE_CONFIG_DIR || join(home, ".claude"));
  const dirs = [dir, join(dir, "rules")];
  const real = (path) => {
    try {
      return realpathSync(path);
    } catch {
      return null;
    }
  };
  const asDirectory = (path) => (statSync(path, { throwIfNoEntry: false })?.isDirectory() ? `${path}/` : path);
  const linked = dirs.flatMap((parent) => {
    try {
      return readdirSync(parent, { withFileTypes: true })
        .filter((entry) => entry.isSymbolicLink())
        .map((entry) => real(resolve(parent, entry.name)))
        .filter(Boolean)
        .map(asDirectory);
    } catch {
      return [];
    }
  });
  const names = [...dirs.flatMap((d) => [`${d}/`, real(d) && `${real(d)}/`]), ...linked].filter(Boolean);
  const fromHome = names.filter((name) => name.startsWith(`${home}/`)).map((name) => `~${name.slice(home.length)}`);
  return [...new Set([...names, ...fromHome])];
}
