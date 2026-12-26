/**
 * Run records condensed into a JSON summary, an HTML report, and a compact terminal report.
 * Holds counts and measurements only: prompts, file names and symbols stay out.
 */

export { renderHtml } from "./report-html.mjs";

import { ARMS } from "./arms.mjs";
import { BUILT_IN_TOOLS, LSP_PREFIX, tokens } from "./claude.mjs";
import { firstProblemKind, PROBLEM_KINDS } from "./problems.mjs";
import { DRAWS, savedInterval, savedPercent, signTest } from "./stats.mjs";
import { plural, TASK_TYPES } from "./tasks.mjs";

function median(values) {
  const sorted = values.filter((value) => value !== null).sort((a, b) => a - b);
  if (sorted.length === 0) return null;
  const middle = sorted.length >> 1;
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

const mean = (values) => {
  const known = values.filter((value) => value !== null && value !== undefined);
  return known.length === 0 ? null : known.reduce((total, value) => total + value, 0) / known.length;
};

const meanAndMedian = (values) => ({ mean: mean(values), median: median(values.map((value) => value ?? null)) });
const totalToolCalls = (record) => Object.values(record.toolCalls).reduce((total, count) => total + count, 0);

const ENDINGS = [
  { id: "passed", title: "Solved" },
  { id: "wrong-result", title: "Wrong result" },
  { id: "does-not-compile", title: "Does not compile" },
  { id: "not-judged", title: PROBLEM_KINDS.find(({ id }) => id === "not-judged").title, seen: true },
  { id: "time-limit", title: "Out of time" },
  { id: "budget-limit", title: "Out of budget" },
  { id: "error", title: "Session error" },
  { id: "server-failed", title: "Server did not start" },
];

const endingOf = (record) =>
  record.outcome === "agent-failed"
    ? record.failure
    : ["wrong-result", "does-not-compile"].includes(record.outcome) && firstProblemKind(record) === "not-judged"
      ? "not-judged"
      : record.outcome;

const endingsOf = (records) => ENDINGS.filter(({ id, seen }) => !seen || records.some((record) => endingOf(record) === id));
const asCounted = (record) => (record.costUsd === null ? { ...record, ...tokens(null) } : record);
const levelOf = (record) => record.level ?? null;

export const isSolved = (record) => record.outcome === "passed";

function measure(records, endings) {
  return {
    sessions: records.length,
    solved: records.filter(isSolved).length,
    endings: Object.fromEntries(endings.map(({ id }) => [id, records.filter((record) => endingOf(record) === id).length])),
    withoutCost: records.filter((record) => record.costUsd === null).length,
    costUsd: median(records.map((record) => record.costUsd)),
    wallMs: median(records.map((record) => record.wallMs)),
    turns: median(records.map((record) => record.turns)),
    toolCalls: median(records.map(totalToolCalls)),
  };
}

const roundOf = (record) => `${record.task} #${record.repetition}`;
export const SAVED = ["wallMs", "costUsd", "inputTokens", "outputTokens"];

function pairsOf(records) {
  const withServer = new Map(records.filter((record) => record.arm === "lsp").map((record) => [roundOf(record), record]));
  return records
    .filter((record) => record.arm === "baseline" && withServer.has(roundOf(record)))
    .map((baseline) => ({ task: baseline.task, baseline, lsp: withServer.get(roundOf(baseline)) }));
}

function saved(pairs, figure, withInterval) {
  const counted = pairs.filter((pair) => (pair.baseline[figure] ?? null) !== null && (pair.lsp[figure] ?? null) !== null);
  const sum = (subset, arm) => subset.reduce((total, pair) => total + pair[arm][figure], 0);
  const [baseline, lsp] = [sum(counted, "baseline"), sum(counted, "lsp")];
  const figures = { pairs: counted.length, baseline, lsp, savedPercent: savedPercent(baseline, lsp) };
  if (!withInterval) return figures;
  const tasks = [...new Set(counted.map((pair) => pair.task))].sort().map((task) => {
    const ofTask = counted.filter((pair) => pair.task === task);
    return [sum(ofTask, "baseline"), sum(ofTask, "lsp")];
  });
  return { ...figures, tasks: tasks.length, interval: savedInterval(tasks) };
}

export function solvedByTask(pairs) {
  const tasks = new Map();
  for (const { task, first, second } of pairs) {
    const [one, other] = tasks.get(task) ?? [0, 0];
    tasks.set(task, [one + isSolved(first), other + isSolved(second)]);
  }
  return [...tasks.values()];
}

function savingsOf(records, withInterval) {
  const pairs = pairsOf(records);
  const count = (holds) => pairs.filter((pair) => holds(isSolved(pair.baseline), isSolved(pair.lsp))).length;
  const { firstMore, secondMore, tied, signP } = signTest(solvedByTask(pairs.map(({ task, baseline, lsp }) => ({ task, first: baseline, second: lsp }))));
  return {
    pairs: pairs.length,
    ...Object.fromEntries(SAVED.map((figure) => [figure, saved(pairs, figure, withInterval)])),
    solved: {
      both: count((without, withIt) => without && withIt),
      baselineOnly: count((without, withIt) => without && !withIt),
      lspOnly: count((without, withIt) => !without && withIt),
      neither: count((without, withIt) => !without && !withIt),
      tasks: { baselineMore: firstMore, lspMore: secondMore, tied },
      signP,
    },
  };
}

const byName = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
const SERVER_TOOLS = "language server";
const toolOf = (name) => (name.startsWith(LSP_PREFIX) ? SERVER_TOOLS : name);
const calledServer = (record) => record.lspCalls > 0;

function callsBy(records, named) {
  const calls = {};
  for (const record of records) {
    for (const [name, count] of Object.entries(record.toolCalls)) calls[named(name)] = (calls[named(name)] ?? 0) + count;
  }
  return calls;
}

function activityOf(records, armIds) {
  const totals = callsBy(records, toolOf);
  const tools = [SERVER_TOOLS, ...Object.keys(totals).filter((tool) => tool !== SERVER_TOOLS).sort((a, b) => totals[b] - totals[a] || byName(a, b))];
  return Object.fromEntries(
    armIds.map((arm) => {
      const ofArm = records.filter((record) => record.arm === arm);
      const calls = callsBy(ofArm, toolOf);
      return [
        arm,
        {
          sessions: ofArm.length,
          toolCalls: meanAndMedian(ofArm.map(totalToolCalls)),
          replies: meanAndMedian(ofArm.map((record) => record.replies)),
          outputTokens: meanAndMedian(ofArm.map((record) => record.outputTokens)),
          withoutTokens: ofArm.filter((record) => record.outputTokens === null).length,
          tools: tools.map((tool) => ({ tool, calls: calls[tool] ?? 0, perSession: ofArm.length === 0 ? null : (calls[tool] ?? 0) / ofArm.length })),
        },
      ];
    })
  );
}

function serverUseOf(records) {
  const ofArm = records.filter((record) => record.arm === "lsp");
  const [called, notCalled] = [ofArm.filter(calledServer), ofArm.filter((record) => !calledServer(record))];
  const solved = (group) => group.filter(isSolved).length;
  return {
    sessions: ofArm.length,
    called: called.length,
    answeredCalls: ofArm.reduce((total, record) => total + record.lspCalls, 0),
    calledSolved: solved(called),
    notCalledSolved: solved(notCalled),
    calledWallMs: median(called.map((record) => record.wallMs)),
    notCalledWallMs: median(notCalled.map((record) => record.wallMs)),
    taskTypes: TASK_TYPES.filter((type) => ofArm.some((record) => record.type === type.id)).map((type) => {
      const ofType = ofArm.filter((record) => record.type === type.id);
      return { id: type.id, sessions: ofType.length, called: ofType.filter(calledServer).length };
    }),
    tools: Object.entries(callsBy(ofArm, (name) => name))
      .filter(([name]) => name.startsWith(LSP_PREFIX))
      .sort(([a, one], [b, other]) => other - one || byName(a, b))
      .map(([name, count]) => ({ tool: name.slice(LSP_PREFIX.length), calls: count })),
  };
}

const STOPPED = ENDINGS.filter(({ id }) => !["passed", "wrong-result", "does-not-compile", "not-judged"].includes(id));
const UNTOLD = ["unknown", "unstated"];
const FAILURE_KINDS = [...PROBLEM_KINDS.filter(({ id }) => !UNTOLD.includes(id)), ...STOPPED, ...PROBLEM_KINDS.filter(({ id }) => UNTOLD.includes(id))];

function failureKindOf(record) {
  const ending = endingOf(record);
  if (ending === "passed") return null;
  if (STOPPED.some(({ id }) => id === ending)) return ending;
  return firstProblemKind(record);
}

function failuresOf(records, armIds) {
  const counts = (group, kind) => group.filter((record) => failureKindOf(record) === kind).length;
  const ofArm = (arm) => records.filter((record) => record.arm === arm);
  return FAILURE_KINDS.filter(({ id }) => records.some((record) => failureKindOf(record) === id)).map(({ id, title }) => ({
    id,
    title,
    ...Object.fromEntries(armIds.map((arm) => [arm, counts(ofArm(arm), id)])),
    ...(armIds.includes("lsp")
      ? { calledServer: counts(ofArm("lsp").filter(calledServer), id), notCalledServer: counts(ofArm("lsp").filter((record) => !calledServer(record)), id) }
      : {}),
  }));
}

export function summarize(plan, allRecords, arms) {
  const models = [...new Set(allRecords.map((record) => record.model))];
  if (models.length > 1) {
    throw new Error(`The records are of sessions with ${models.join(" and ")}. A report shows one run: give each model an --out of its own, and report each one.`);
  }
  const armIds = Object.keys(ARMS).filter((arm) => (arms ? arms.includes(arm) : allRecords.some((record) => record.arm === arm)));
  const complete = (key) => armIds.every((arm) => allRecords.some((record) => record.arm === arm && roundOf(record) === key));
  const records = allRecords.filter((record) => complete(roundOf(record))).map(asCounted);
  const endings = endingsOf(records);
  const perArm = (subset) => Object.fromEntries(armIds.map((arm) => [arm, measure(subset.filter((record) => record.arm === arm), endings)]));
  const targetsOf = (subset) =>
    plan.codebases
      .filter(({ label }) => subset.some((record) => record.codebase === label))
      .map(({ label }) => ({ codebase: label, files: subset.find((record) => record.codebase === label).files ?? null }));
  const perLevel = (subset) =>
    [...new Set(subset.map(levelOf))]
      .sort((a, b) => a - b)
      .map((level) => {
        const atLevel = subset.filter((record) => levelOf(record) === level);
        return { level, targets: targetsOf(atLevel), ...perArm(atLevel), savings: savingsOf(atLevel, false) };
      });

  return {
    harness: "Claude Code",
    tools: BUILT_IN_TOOLS,
    model: models.join(", "),
    efforts: [...new Set(allRecords.map((record) => record.effort ?? null))],
    unpaired: allRecords.length - records.length,
    agentVersions: [...new Set(allRecords.map((record) => record.agentVersion).filter(Boolean))].sort(),
    languageServers: [...new Set(allRecords.filter((record) => record.arm === "lsp").map((record) => record.languageServer).filter(Boolean))].sort(),
    codebases: plan.codebases
      .filter(({ label }) => records.some((record) => record.codebase === label))
      .map(({ label, modules, lines }) => ({ label, modules, lines })),
    arms: armIds.map((id) => ({ id, title: ARMS[id].title })),
    overall: perArm(records),
    savings: savingsOf(records, true),
    draws: DRAWS,
    taskTypes: TASK_TYPES.filter((type) => records.some((record) => record.type === type.id)).map((type) => {
      const ofType = records.filter((record) => record.type === type.id);
      return { id: type.id, title: type.title, ...perArm(ofType), levels: perLevel(ofType), savings: savingsOf(ofType, false) };
    }),
    levels: [...new Set(records.map(levelOf))]
      .sort((a, b) => a - b)
      .map((level) => ({ level, savings: savingsOf(records.filter((record) => levelOf(record) === level), false) })),
    activity: activityOf(records, armIds),
    serverUse: armIds.includes("lsp") ? serverUseOf(records) : null,
    failures: failuresOf(records, armIds),
    runs: records.map((record) => ({
      task: record.task,
      codebase: record.codebase,
      type: record.type,
      level: levelOf(record),
      files: record.files ?? null,
      arm: record.arm,
      repetition: record.repetition,
      outcome: record.outcome,
      ending: endingOf(record),
      failureKind: failureKindOf(record),
      wallMs: record.wallMs,
      costUsd: record.costUsd,
      turns: record.turns,
      toolCalls: totalToolCalls(record),
      lspCalls: record.lspCalls,
      changedFiles: record.changedFiles,
      apiRetries: record.apiRetries,
    })),
  };
}

const fmtSec = (ms) => (ms === null ? "n/a" : `${Math.round(ms / 1000)}s`);
const fmtUsd = (usd) => (usd === null ? "n/a" : `$${usd.toFixed(2)}`);
const fmtPct = (pct, interval) => {
  if (pct === null) return "n/a";
  const ci = interval ? ` (95% CI ${Math.round(interval[0])}%..${Math.round(interval[1])}%)` : "";
  return `${Math.round(pct)}%${ci}`;
};

export function formatSummary(summary) {
  const lines = [`Model: ${summary.model} (${summary.harness})`];
  if (summary.languageServers.length > 0) lines.push(`Server: ${summary.languageServers.join(", ")}`);
  lines.push("");

  for (const arm of summary.arms) {
    const m = summary.overall[arm.id];
    lines.push(
      `${arm.id.padEnd(10)} solved ${m.solved}/${m.sessions}  median ${fmtSec(m.wallMs)}  ${fmtUsd(m.costUsd)}  ${Math.round(m.toolCalls ?? 0)} tool calls`
    );
  }

  if (summary.savings.pairs > 0) {
    const s = summary.savings;
    lines.push("");
    lines.push(`Savings over ${plural(s.pairs, "pair", "pairs")}:`);
    lines.push(`  time:          ${fmtPct(s.wallMs.savedPercent, s.wallMs.interval)}`);
    lines.push(`  cost:          ${fmtPct(s.costUsd.savedPercent, s.costUsd.interval)} (${fmtUsd(s.costUsd.baseline)} -> ${fmtUsd(s.costUsd.lsp)})`);
    lines.push(`  input tokens:  ${fmtPct(s.inputTokens.savedPercent, s.inputTokens.interval)}`);
    lines.push(`  output tokens: ${fmtPct(s.outputTokens.savedPercent, s.outputTokens.interval)}`);
  }

  if (summary.serverUse) {
    const u = summary.serverUse;
    lines.push(`  server called: ${u.called}/${u.sessions} sessions (${u.answeredCalls} calls)`);
  }

  if (summary.taskTypes.length > 0) {
    lines.push("");
    lines.push("By task type:");
    for (const type of summary.taskTypes) {
      const cells = summary.arms.map((arm) => `${arm.id}:${type[arm.id].solved}/${type[arm.id].sessions}`).join("  ");
      const savedTime = type.savings.pairs > 0 ? `  time:${fmtPct(type.savings.wallMs.savedPercent)}` : "";
      lines.push(`  ${type.id.padEnd(24)} ${cells}${savedTime}`);
    }
  }

  return lines.join("\n");
}
