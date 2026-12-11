/**
 * Tests of benchmarks/lib/report.mjs, which sums up the records of a run and
 * formats its terminal summary. They start no process and read no clock.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import { formatSummary, renderHtml, summarize } from "../benchmarks/lib/report.mjs";
import { DRAWS, generator, MIN_TASKS, quantile, savedInterval, SEED, signP, signTest } from "../benchmarks/lib/stats.mjs";

// `outcome` is one of the outcomes, or what stopped a failed session
const record = (arm, outcome, costUsd, wallMs, repetition = 1) => ({
  id: "private-id",
  task: "A/rename-type/10",
  codebase: "A",
  type: "rename-type",
  level: 10,
  files: 12,
  arm,
  repetition,
  model: "claude-haiku-5-5",
  agentVersion: "2.1.0",
  languageServer: "0.3.39 (abcdef0)",
  outcome: ["time-limit", "budget-limit", "error"].includes(outcome) ? "agent-failed" : outcome,
  failure: ["time-limit", "budget-limit", "error"].includes(outcome) ? outcome : null,
  problems: ["src/Secret.elm does not declare hiddenName"],
  changedFiles: 3,
  wallMs,
  costUsd,
  turns: 4,
  toolCalls: { Bash: 2, "mcp__elm-lsp__elm": arm === "lsp" ? 1 : 0 },
  lspCalls: arm === "lsp" ? 1 : 0,
  apiRetries: 0,
});

test("the summary counts and takes medians per arm, and leaves the codebase's names out", () => {
  const plan = { codebases: [{ label: "A", commit: "abc123", modules: 12, lines: 3400 }] };
  const summary = summarize(plan, [
    record("baseline", "passed", 0.2, 30000, 1),
    record("lsp", "passed", 0.1, 10000, 1),
    record("baseline", "does-not-compile", 0.6, 90000, 2),
    record("lsp", "passed", 0.3, 20000, 2),
    // Killed at its time limit, so it has a time and no cost
    record("baseline", "time-limit", null, 50000, 3),
    record("lsp", "passed", 0.5, 30000, 3),
    // The other arm has not done round 4 yet, so this session is in no figure
    record("baseline", "passed", 9, 999000, 4),
  ]);

  const endings = (counts) => ({
    passed: 0,
    "wrong-result": 0,
    "does-not-compile": 0,
    "time-limit": 0,
    "budget-limit": 0,
    error: 0,
    "server-failed": 0,
    ...counts,
  });
  assert.deepEqual(summary.overall, {
    baseline: {
      sessions: 3,
      solved: 1,
      endings: endings({ passed: 1, "does-not-compile": 1, "time-limit": 1 }),
      withoutCost: 1,
      costUsd: 0.4,
      wallMs: 50000,
      turns: 4,
      toolCalls: 2,
    },
    lsp: { sessions: 3, solved: 3, endings: endings({ passed: 3 }), withoutCost: 0, costUsd: 0.3, wallMs: 20000, turns: 4, toolCalls: 3 },
  });
  assert.equal(summary.unpaired, 1);
  assert.equal(summary.runs.length, 6);
  assert.deepEqual(summary.codebases, [{ label: "A", modules: 12, lines: 3400 }]);
  assert.equal(summary.taskTypes.length, 1);
  assert.equal(summary.taskTypes[0].lsp.solved, 3);

  const text = formatSummary(summary);
  assert.match(text, /Model: claude-haiku-5-5 \(Claude Code\)/);
  assert.match(text, /baseline\s+solved 1\/3\s+median 50s\s+\$0\.40\s+2 tool calls/);
  assert.match(text, /lsp\s+solved 3\/3\s+median 20s\s+\$0\.30\s+3 tool calls/);
  assert.match(text, /rename-type\s+baseline:1\/3\s+lsp:3\/3/);

  for (const secret of ["Secret", "hiddenName", "private-id", "abc123"]) {
    assert.ok(!(JSON.stringify(summary) + text).includes(secret), `${secret} stays out of the summary and terminal output`);
  }

  // Both arms were asked for and only one has run so far: its session waits, and no figure counts it
  const waiting = summarize(plan, [record("baseline", "passed", 0.2, 30000, 1)], ["baseline", "lsp"]);
  assert.deepEqual(
    [waiting.unpaired, waiting.runs.length, waiting.arms.map((arm) => arm.id), waiting.overall.lsp.sessions],
    [1, 0, ["baseline", "lsp"], 0]
  );
  // One arm alone was asked for
  const alone = summarize(plan, [record("baseline", "passed", 0.2, 30000, 1)], ["baseline"]);
  assert.deepEqual([alone.unpaired, alone.runs.length, alone.serverUse], [0, 1, null]);
  assert.ok(!formatSummary(alone).includes("Savings over"));
});

test("the summary gives the figures of each task type per level and arm, with the files of each target", () => {
  const plan = { codebases: [{ label: "A", modules: 12, lines: 3400 }, { label: "B", modules: 30, lines: 9000 }] };
  const at = (codebase, level, files, arm, costUsd, wallMs, outcome = "passed") => ({
    ...record(arm, outcome, costUsd, wallMs),
    task: `${codebase}/rename-type/${level}`,
    codebase,
    level,
    files,
  });
  const summary = summarize(plan, [
    at("B", 50, 51, "baseline", 0.6, 120000),
    at("B", 50, 51, "lsp", 0.3, 60000),
    at("A", 10, 10, "baseline", 0.2, 30000),
    at("A", 10, 10, "lsp", 0.2, 20000),
    at("A", 50, 45, "baseline", 0.8, 180000, "wrong-result"),
    at("A", 50, 45, "lsp", 0.4, 90000),
  ]);
  const [type] = summary.taskTypes;
  assert.deepEqual(
    type.levels.map(({ level, targets, baseline, lsp }) => [level, targets, baseline.solved, baseline.sessions, baseline.costUsd, lsp.costUsd, lsp.wallMs]),
    [
      [10, [{ codebase: "A", files: 10 }], 1, 1, 0.2, 0.2, 20000],
      [50, [{ codebase: "A", files: 45 }, { codebase: "B", files: 51 }], 1, 2, 0.7, 0.35, 75000],
    ]
  );
  assert.equal(type.baseline.sessions, 3);
  assert.deepEqual(summary.runs.map(({ level, files }) => [level, files]), [[50, 51], [50, 51], [10, 10], [10, 10], [50, 45], [50, 45]]);

  // A record written before plans had levels has none
  const { level, files, ...unlevelled } = record("baseline", "passed", 0.2, 30000);
  const old = summarize(plan, [unlevelled, { ...unlevelled, arm: "lsp" }]);
  assert.deepEqual(old.taskTypes[0].levels.map(({ level, targets }) => [level, targets]), [[null, [{ codebase: "A", files: null }]]]);
});

const session = (task, arm, repetition, { outcome = "passed", wallS, costUsd, inputTokens, outputTokens, replies = 10, toolCalls, lspCalls, problems = [] }) => {
  const [, type, level] = task.split("/");
  const failed = ["time-limit", "budget-limit", "error"].includes(outcome);
  return {
    ...record(arm, outcome, costUsd, wallS * 1000, repetition),
    task,
    type,
    level: Number(level),
    outcome: failed ? "agent-failed" : outcome,
    failure: failed ? outcome : null,
    problems,
    inputTokens,
    outputTokens,
    replies,
    toolCalls,
    lspCalls: lspCalls ?? Object.entries(toolCalls).filter(([name]) => name.startsWith("mcp__elm-lsp__")).reduce((total, [, calls]) => total + calls, 0),
  };
};

const RENAME = "A/rename-type/10";
const WIDER = "A/rename-type/50";
const MOVE = "A/move-function/10";
const BASELINE_TOOLS = { Bash: 3, Read: 1 };
const SAVINGS_RECORDS = [
  session(RENAME, "baseline", 1, { wallS: 100, costUsd: 1, inputTokens: 1000, outputTokens: 100, toolCalls: BASELINE_TOOLS }),
  session(RENAME, "lsp", 1, { wallS: 50, costUsd: 0.5, inputTokens: 800, outputTokens: 50, replies: 4, toolCalls: { "mcp__elm-lsp__elm": 1, Bash: 1 } }),
  { ...session(RENAME, "baseline", 2, { outcome: "time-limit", wallS: 120, costUsd: null, inputTokens: 0, outputTokens: 0, toolCalls: BASELINE_TOOLS }), finished: false },
  session(RENAME, "lsp", 2, { wallS: 60, costUsd: 0.6, inputTokens: 900, outputTokens: 60, replies: 6, toolCalls: { "mcp__elm-lsp__elm": 2, Bash: 2 } }),
  session(WIDER, "baseline", 1, {
    outcome: "wrong-result",
    wallS: 200,
    costUsd: 2,
    inputTokens: 2000,
    outputTokens: 200,
    toolCalls: BASELINE_TOOLS,
    problems: ['src/Secret.elm changed in more than the name: "hiddenName" became "hiddenNameRenamed"'],
  }),
  session(WIDER, "lsp", 1, {
    wallS: 100,
    costUsd: 1,
    inputTokens: 1000,
    outputTokens: 100,
    replies: 8,
    toolCalls: { "mcp__elm-lsp__elm": 2, Read: 1 },
  }),
  session(MOVE, "baseline", 1, { wallS: 80, costUsd: 0.8, inputTokens: 500, outputTokens: 80, toolCalls: BASELINE_TOOLS }),
  // This one tried the server once, and the call failed, so the server answered none. Its result does not compile.
  session(MOVE, "lsp", 1, {
    outcome: "does-not-compile",
    wallS: 100,
    costUsd: 1.2,
    inputTokens: 700,
    outputTokens: 90,
    replies: 10,
    toolCalls: { Bash: 5, "mcp__elm-lsp__elm": 1 },
    lspCalls: 0,
    problems: ["the check command fails: -- NAMING ERROR in src/Secret.elm", "src/Secret.elm does not declare hiddenName"],
  }),
];
const PLAN = { codebases: [{ label: "A", commit: "abc123", modules: 12, lines: 3400 }] };

test("the summary says how much the server saved, on the rounds that both arms did", () => {
  const summary = summarize(PLAN, SAVINGS_RECORDS);
  const { savings } = summary;
  const point = (figure) => [savings[figure].pairs, savings[figure].baseline, savings[figure].lsp, savings[figure].savedPercent];
  assert.equal(savings.pairs, 4);
  assert.deepEqual(point("wallMs"), [4, 500000, 310000, 38]);
  assert.deepEqual(point("costUsd").slice(0, 3), [3, 3.8, 2.7]);
  assert.ok(Math.abs(savings.costUsd.savedPercent - (100 * 1.1) / 3.8) < 1e-9);
  assert.deepEqual(point("inputTokens").slice(0, 3), [3, 3500, 2500]);
  assert.ok(Math.abs(savings.inputTokens.savedPercent - (100 * 1000) / 3500) < 1e-9);
  assert.deepEqual(point("outputTokens").slice(0, 3), [3, 380, 240]);
  assert.ok(Math.abs(savings.outputTokens.savedPercent - (100 * 140) / 380) < 1e-9);
  const nulls = SAVINGS_RECORDS.map((each) => (each.costUsd === null ? { ...each, inputTokens: null, outputTokens: null } : each));
  assert.deepEqual(summarize(PLAN, nulls).savings, savings);
  assert.deepEqual(savings.solved, { both: 1, baselineOnly: 1, lspOnly: 2, neither: 0, tasks: { baselineMore: 1, lspMore: 2, tied: 0 }, signP: 1 });
  for (const figure of ["wallMs", "costUsd", "inputTokens", "outputTokens"]) assert.deepEqual([savings[figure].tasks, savings[figure].interval], [3, null], figure);
  assert.equal(summary.draws, 4000);

  const [rename, move] = summary.taskTypes;
  assert.deepEqual([rename.savings.pairs, rename.savings.wallMs.savedPercent, rename.savings.costUsd.pairs, rename.savings.costUsd.savedPercent], [3, 50, 2, 50]);
  assert.equal(rename.savings.wallMs.interval, undefined);
  assert.deepEqual([move.savings.pairs, move.savings.wallMs.savedPercent, move.savings.solved.baselineOnly], [1, -25, 1]);
  assert.deepEqual(rename.levels.map(({ level, savings }) => [level, savings.pairs, savings.wallMs.savedPercent]), [[10, 2, 50], [50, 1, 50]]);
  assert.deepEqual(summary.levels.map(({ level, savings }) => [level, savings.pairs, savings.wallMs.savedPercent]), [[10, 3, 30], [50, 1, 50]]);

  const text = formatSummary(summary);
  assert.match(text, /Savings over 4 pairs:/);
  assert.match(text, /time:\s+38%/);
  assert.match(text, /cost:\s+29% \(\$3\.80 -> \$2\.70\)/);
  assert.match(text, /input tokens:\s+29%/);
  assert.match(text, /output tokens:\s+37%/);
  assert.match(text, /server called: 3\/4 sessions \(5 calls\)/);
  for (const secret of ["Secret", "hiddenName", "NAMING ERROR"]) assert.ok(!(JSON.stringify(summary) + text).includes(secret), secret);
});

const TWELVE = Array.from({ length: 12 }, (_, at) => `A/rename-type/${10 * (at + 1)}`).flatMap((task, at) =>
  [1, 2].flatMap((repetition) => [
    session(task, "baseline", repetition, { outcome: "wrong-result", wallS: 100 + 10 * at, costUsd: 1, inputTokens: 100, outputTokens: 10, toolCalls: {} }),
    session(task, "lsp", repetition, { wallS: 40 + 13 * ((at * 5 + repetition) % 12), costUsd: 1, inputTokens: 100, outputTokens: 10, toolCalls: {} }),
  ])
);

function intervalByHand(records) {
  const sums = new Map();
  for (const { task, arm, wallMs } of records) {
    const [without, withIt] = sums.get(task) ?? [0, 0];
    sums.set(task, arm === "baseline" ? [without + wallMs, withIt] : [without, withIt + wallMs]);
  }
  const tasks = [...sums.keys()].sort().map((task) => sums.get(task));
  const random = generator(SEED);
  const shares = [];
  for (let draw = 0; draw < DRAWS; draw++) {
    let [without, withIt] = [0, 0];
    for (let pick = 0; pick < tasks.length; pick++) {
      const [one, other] = tasks[Math.floor(random() * tasks.length)];
      without += one;
      withIt += other;
    }
    shares.push((100 * (without - withIt)) / without);
  }
  shares.sort((a, b) => a - b);
  return [quantile(shares, 0.025), quantile(shares, 0.975)];
}

test("the interval draws tasks, the same ones from the same records in any order, and takes the middle 95%", () => {
  const { savings } = summarize(PLAN, TWELVE);
  assert.equal(savings.wallMs.tasks, 12);
  assert.deepEqual(savings.wallMs.interval, intervalByHand(TWELVE));
  assert.equal(quantile([0, 10, 20, 30, 40], 0.025), 0.4 * 0.25 * 10);
  const [low, high] = savings.wallMs.interval;
  assert.ok(low < savings.wallMs.savedPercent && savings.wallMs.savedPercent < high);
  const twice = [summarize(PLAN, TWELVE), summarize(PLAN, [...TWELVE].reverse())].map(({ savings }) => savings);
  assert.deepEqual(twice[0], twice[1]);
  const random = generator(SEED);
  assert.deepEqual([random(), random()], [0.6270739405881613, 0.002735721180215478]);

  const evened = TWELVE.map((record) =>
    record.arm === "baseline" ? { ...record, wallMs: 100000 } : { ...record, wallMs: record.repetition === 1 ? 20000 : 180000 }
  );
  assert.deepEqual(summarize(PLAN, evened).savings.wallMs.interval, [0, 0]);
  assert.match(formatSummary(summarize(PLAN, TWELVE)), /95% CI \d+%..\d+%/);
});

test("no interval where too few tasks carry a saving, or where a draw has nothing to save from", () => {
  const even = Array.from({ length: MIN_TASKS }, () => [100, 60]);
  assert.deepEqual(savedInterval(even).map((bound) => Math.round(bound * 1e9) / 1e9), [40, 40]);
  assert.equal(savedInterval(even.slice(1)), null);
  assert.equal(savedInterval([...Array(9).fill([0, 5]), [100, 50]]), null);
});

test("the sign test gives the p-values worked out by hand, and counts each task once", () => {
  assert.ok(Math.abs(signP(0, 6) - 2 / 64) < 1e-12);
  assert.ok(Math.abs(signP(10, 2) - (2 * 79) / 4096) < 1e-12);
  assert.equal(signP(0, 0), 1);
  assert.deepEqual(signTest([[3, 1], [2, 2], [0, 1], [3, 0]]), { firstMore: 2, secondMore: 1, tied: 1, signP: 1 });
  assert.deepEqual(signTest([]), { firstMore: 0, secondMore: 0, tied: 0, signP: null });
});

test("which arm solved a task more often does not depend on how the repetitions are numbered", () => {
  const tasks = [10, 20, 30, 40, 50, 60].map((level) => `A/rename-type/${level}`);
  const run = (lspSolved) =>
    tasks.flatMap((task) =>
      [1, 2, 3].flatMap((repetition) => [
        session(task, "baseline", repetition, { outcome: repetition === 1 ? "passed" : "wrong-result", wallS: 10, costUsd: 1, inputTokens: 1, outputTokens: 1, toolCalls: {} }),
        session(task, "lsp", repetition, { outcome: lspSolved.includes(repetition) ? "passed" : "wrong-result", wallS: 10, costUsd: 1, inputTokens: 1, outputTokens: 1, toolCalls: {} }),
      ])
    );
  const [apart, together] = [run([2, 3]), run([1, 2])].map((records) => summarize(PLAN, records).savings.solved);
  assert.deepEqual([apart.baselineOnly, apart.lspOnly, together.baselineOnly, together.lspOnly], [6, 12, 0, 6]);
  for (const solved of [apart, together]) {
    assert.deepEqual(solved.tasks, { baselineMore: 0, lspMore: 6, tied: 0 });
    assert.ok(Math.abs(solved.signP - 2 / 64) < 1e-12);
  }
});

test("the summary says what the sessions did, and why they failed, by kind", () => {
  const summary = summarize(PLAN, SAVINGS_RECORDS);
  const { baseline, lsp } = summary.activity;
  assert.deepEqual([baseline.toolCalls, lsp.toolCalls], [{ mean: 4, median: 4 }, { mean: 3.75, median: 3.5 }]);
  assert.deepEqual([baseline.replies, lsp.replies], [{ mean: 10, median: 10 }, { mean: 7, median: 7 }]);
  assert.deepEqual([baseline.outputTokens.mean, baseline.outputTokens.median, lsp.outputTokens], [380 / 3, 100, { mean: 75, median: 75 }]);
  assert.deepEqual([baseline.withoutTokens, lsp.withoutTokens], [1, 0]);
  assert.deepEqual(baseline.tools, [
    { tool: "language server", calls: 0, perSession: 0 },
    { tool: "Bash", calls: 12, perSession: 3 },
    { tool: "Read", calls: 4, perSession: 1 },
  ]);
  assert.deepEqual(lsp.tools, [
    { tool: "language server", calls: 6, perSession: 1.5 },
    { tool: "Bash", calls: 8, perSession: 2 },
    { tool: "Read", calls: 1, perSession: 0.25 },
  ]);
  assert.deepEqual(summary.serverUse, {
    sessions: 4,
    called: 3,
    answeredCalls: 5,
    calledSolved: 3,
    notCalledSolved: 0,
    calledWallMs: 60000,
    notCalledWallMs: 100000,
    taskTypes: [
      { id: "rename-type", sessions: 3, called: 3 },
      { id: "move-function", sessions: 1, called: 0 },
    ],
    tools: [{ tool: "elm", calls: 6 }],
  });
  assert.deepEqual(summary.failures, [
    { id: "does-not-compile", title: "Does not compile", baseline: 0, lsp: 1, calledServer: 0, notCalledServer: 1 },
    { id: "inside-string", title: "Changed a string literal", baseline: 1, lsp: 0, calledServer: 0, notCalledServer: 0 },
    { id: "time-limit", title: "Out of time", baseline: 1, lsp: 0, calledServer: 0, notCalledServer: 0 },
  ]);
  assert.deepEqual(summary.runs.map((run) => run.failureKind), [null, null, "time-limit", null, "inside-string", null, null, "does-not-compile"]);
});

test("a session has one name for how it failed, from the kind its record keeps beside the problem", () => {
  const failed = (arm, repetition, outcome, problems, problemKinds) => ({
    ...session(RENAME, arm, repetition, { outcome, wallS: 10, costUsd: 1, inputTokens: 1, outputTokens: 1, toolCalls: {}, problems }),
    ...(problemKinds ? { problemKinds } : {}),
  });
  const records = [
    failed("baseline", 1, "does-not-compile", ["the result could not be judged: fatal: not a git repository"], ["not-judged"]),
    failed("lsp", 1, "passed", []),
    failed("baseline", 2, "wrong-result", ['src/Secret.elm changed in more than the name: "hiddenName" became "x"'], ["code-beyond-task"]),
    failed("lsp", 2, "passed", []),
    failed("baseline", 3, "wrong-result", []),
    failed("lsp", 3, "passed", []),
  ];
  const summary = summarize(PLAN, records);
  assert.deepEqual(summary.runs.filter(({ arm }) => arm === "baseline").map(({ ending, failureKind }) => [ending, failureKind]), [
    ["not-judged", "not-judged"],
    ["wrong-result", "code-beyond-task"],
    ["wrong-result", "unstated"],
  ]);
  assert.deepEqual(summary.overall.baseline.endings["not-judged"], 1);
  assert.deepEqual(summary.overall.baseline.endings["does-not-compile"], 0);
});

const extractEmbedded = (html) => {
  const match = html.match(/<script>const D=([\s\S]*?);\n([\s\S]*?)<\/script>/);
  assert.ok(match, "HTML report embeds D and client script");
  return { data: JSON.parse(match[1]), script: match[2] };
};

test("renderHtml produces a self-contained Elm Studio L3 document with valid JS and no external URLs", () => {
  const summary = summarize(PLAN, SAVINGS_RECORDS);
  const html = renderHtml(summary);
  assert.match(html, /^<!doctype html>/);
  assert.ok(!/https?:\/\//.test(html), "report makes no external requests");
  const { data, script } = extractEmbedded(html);
  // Syntax-check the embedded client runtime
  new Function("D", script);

  assert.equal(data.meta.hasPair, true);
  assert.equal(data.meta.pairs, 4);
  assert.equal(data.meta.sessions, 8);
  assert.equal(data.arms.length, 2);
  assert.equal(data.sav.length, 4);
  assert.equal(data.sav[0].v, 38);
  assert.equal(data.sav[0].lo, null);
  assert.equal(data.types.length, 2);
  // Sorted descending by saved percent: rename-type (50%) before move-function (-25%)
  assert.deepEqual(
    data.types.map((t) => [t.id, t.saved]),
    [
      ["rename-type", 50],
      ["move-function", -25],
    ]
  );
  assert.equal(data.levels.length, 2);
  assert.equal(data.codebases.length, 1);
  assert.equal(data.codebases[0].saved, 38);
  for (const secret of ["Secret", "hiddenName", "NAMING ERROR"]) {
    assert.ok(!html.includes(secret), `${secret} stays out of HTML report`);
  }
});

test("renderHtml handles intervals, single-arm runs, zero wall time, and escapes hostile metadata", () => {
  const withCi = renderHtml(summarize(PLAN, TWELVE));
  const { data: ciData } = extractEmbedded(withCi);
  assert.equal(ciData.sav[0].lo !== null && ciData.sav[0].hi !== null, true);

  // Single-arm run (--arms lsp)
  const alone = summarize(PLAN, [record("lsp", "passed", 0.002, 0, 1)], ["lsp"]);
  const singleHtml = renderHtml(alone);
  const { data: singleData, script: singleScript } = extractEmbedded(singleHtml);
  new Function("D", singleScript);
  assert.equal(singleData.meta.hasPair, false);
  assert.equal(singleData.arms.length, 1);
  assert.equal(singleData.sav.length, 0);
  assert.equal(singleData.arms[0].medSec, 0);

  // Waiting run where both arms were requested and no pair is complete yet
  const waiting = summarize(PLAN, [record("baseline", "passed", 0.2, 30000, 1)], ["baseline", "lsp"]);
  const waitingHtml = renderHtml(waiting);
  const { data: waitingData } = extractEmbedded(waitingHtml);
  assert.equal(waitingData.meta.hasPair, false);
  assert.equal(waitingData.meta.unpaired, 1);

  // Hostile strings cannot break out of <title> or <script>
  const hostile = {
    ...summarize(PLAN, SAVINGS_RECORDS),
    model: '</script><img src=x onerror=alert(1)>',
    languageServers: ['1.0.0</script>'],
  };
  const safeHtml = renderHtml(hostile);
  assert.equal(safeHtml.match(/<\/script>/g)?.length, 1, "only the closing script tag appears");
  assert.ok(!safeHtml.includes("<img src=x"), "title escapes angle brackets");
});
