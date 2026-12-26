/**
 * Self-contained HTML report (Elm Studio L3 layout) rendered from a summary.json object.
 * Produces a single standalone document with zero external requests.
 */

import { savedPercent } from "./stats.mjs";

const SHORT_TASK_LABELS = {
  "rename-field": "Rename field",
  "add-variant": "Add variant",
  "remove-variant": "Remove variant",
  "move-function": "Move function",
  "rename-type": "Rename type",
  "rename-shared-function": "Rename shared fn",
};

const SHORT_ARM_LABELS = {
  baseline: "Baseline",
  lsp: "LSP",
};

function shortTaskLabel(id, title) {
  if (SHORT_TASK_LABELS[id]) return SHORT_TASK_LABELS[id];
  const raw = title && title.length <= 22 ? title : id.replace(/-/g, " ").replace(/^\w/, (ch) => ch.toUpperCase());
  return raw.length > 22 ? `${raw.slice(0, 21)}…` : raw;
}

const SAVED_METRICS = [
  ["wallMs", "Wall time"],
  ["costUsd", "Cost"],
  ["inputTokens", "Input tokens"],
  ["outputTokens", "Output tokens"],
];

function median(values) {
  const sorted = values.filter((value) => value !== null && value !== undefined).sort((a, b) => a - b);
  if (sorted.length === 0) return null;
  const middle = sorted.length >> 1;
  return sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}

const sum = (values) => values.reduce((total, value) => total + value, 0);
const round1 = (value) => (value === null || value === undefined ? null : Math.round(value * 10) / 10);
const roundPct = (value) => (value === null || value === undefined ? null : Math.round(value));
const isSolved = (run) => run.outcome === "passed";
const roundKey = (run) => `${run.task} #${run.repetition}`;

function pairedRuns(runs) {
  const lspByRound = new Map(runs.filter((run) => run.arm === "lsp").map((run) => [roundKey(run), run]));
  return runs
    .filter((run) => run.arm === "baseline" && lspByRound.has(roundKey(run)))
    .map((baseline) => ({ baseline, lsp: lspByRound.get(roundKey(baseline)) }));
}

function groupMetrics(runs, armIds, pairedSavings) {
  const arms = {};
  for (const arm of armIds) {
    const ofArm = runs.filter((run) => run.arm === arm);
    const medMs = median(ofArm.map((run) => run.wallMs));
    arms[arm] = {
      n: ofArm.length,
      solved: ofArm.filter(isSolved).length,
      medSec: medMs === null ? null : round1(medMs / 1000),
    };
  }
  let pairs = pairedSavings?.pairs ?? 0;
  let saved = pairedSavings?.wallMs?.savedPercent ?? null;
  if (pairedSavings === undefined && armIds.includes("baseline") && armIds.includes("lsp")) {
    const pairsList = pairedRuns(runs);
    pairs = pairsList.length;
    const bMs = sum(pairsList.map((pair) => pair.baseline.wallMs ?? 0));
    const lMs = sum(pairsList.map((pair) => pair.lsp.wallMs ?? 0));
    saved = savedPercent(bMs, lMs);
  }
  return { arms, pairs, saved: roundPct(saved) };
}

function prepareData(summary) {
  const runs = summary.runs ?? [];
  const armIds = (summary.arms ?? []).map((arm) => arm.id);
  const hasPair = armIds.includes("baseline") && armIds.includes("lsp") && (summary.savings?.pairs ?? 0) > 0;
  const targets = new Set(runs.map((run) => run.task)).size;

  const arms = (summary.arms ?? []).map((arm) => {
    const overall = summary.overall?.[arm.id] ?? {};
    const ofArm = runs.filter((run) => run.arm === arm.id);
    const knownCosts = ofArm.map((run) => run.costUsd).filter((value) => value !== null && value !== undefined);
    const pairedCost = hasPair && summary.savings?.costUsd?.pairs > 0 ? summary.savings.costUsd[arm.id] : null;
    const totalUsd = pairedCost !== null && pairedCost !== undefined ? pairedCost : knownCosts.length > 0 ? sum(knownCosts) : null;
    const totalSec = round1(sum(ofArm.map((run) => run.wallMs ?? 0)) / 1000);
    const sessions = overall.sessions ?? ofArm.length;
    const solved = overall.solved ?? ofArm.filter(isSolved).length;
    return {
      id: arm.id,
      title: arm.title,
      short: SHORT_ARM_LABELS[arm.id] ?? arm.title,
      sessions,
      solved,
      rate: sessions > 0 ? round1((100 * solved) / sessions) : null,
      medSec: overall.wallMs === null || overall.wallMs === undefined ? null : round1(overall.wallMs / 1000),
      medUsd: overall.costUsd ?? null,
      totalUsd,
      totalSec,
      medCalls: overall.toolCalls ?? null,
      medTurns: overall.turns ?? null,
      withoutCost: overall.withoutCost ?? 0,
    };
  });

  const sav = hasPair
    ? SAVED_METRICS.map(([k, label]) => {
        const metric = summary.savings?.[k] ?? {};
        const interval = Array.isArray(metric.interval) ? [roundPct(metric.interval[0]), roundPct(metric.interval[1])] : null;
        return {
          k,
          label,
          v: roundPct(metric.savedPercent),
          lo: interval ? interval[0] : null,
          hi: interval ? interval[1] : null,
          tasks: metric.tasks ?? 0,
          pairs: metric.pairs ?? 0,
          b: metric.baseline ?? null,
          l: metric.lsp ?? null,
        };
      })
    : [];

  const types = (summary.taskTypes ?? []).map((type) => {
    const byArm = {};
    for (const arm of armIds) {
      const m = type[arm];
      byArm[arm] = {
        n: m?.sessions ?? 0,
        solved: m?.solved ?? 0,
        medSec: m?.wallMs === null || m?.wallMs === undefined ? null : round1(m.wallMs / 1000),
      };
    }
    const wall = type.savings?.wallMs;
    return {
      id: type.id,
      label: shortTaskLabel(type.id, type.title),
      title: type.title ?? type.id,
      arms: byArm,
      pairs: type.savings?.pairs ?? 0,
      bSec: wall?.baseline !== undefined ? round1(wall.baseline / 1000) : null,
      lSec: wall?.lsp !== undefined ? round1(wall.lsp / 1000) : null,
      saved: roundPct(wall?.savedPercent),
    };
  });
  if (hasPair) {
    types.sort((a, b) => (b.saved ?? -Infinity) - (a.saved ?? -Infinity));
  }

  const levels = (summary.levels ?? []).map((entry) => {
    const ofLevel = runs.filter((run) => run.level === entry.level);
    return {
      id: entry.level,
      ...groupMetrics(ofLevel, armIds, entry.savings),
    };
  });

  const codebases = (summary.codebases ?? []).map((codebase) => {
    const ofCodebase = runs.filter((run) => run.codebase === codebase.label);
    return {
      id: codebase.label,
      modules: codebase.modules ?? null,
      lines: codebase.lines ?? null,
      ...groupMetrics(ofCodebase, armIds),
    };
  });

  const serverUse = summary.serverUse
    ? {
        sessions: summary.serverUse.sessions,
        called: summary.serverUse.called,
        answeredCalls: summary.serverUse.answeredCalls,
        perCalled: summary.serverUse.called > 0 ? round1(summary.serverUse.answeredCalls / summary.serverUse.called) : 0,
      }
    : null;

  return {
    meta: {
      model: summary.model || "unknown model",
      harness: summary.harness || "Claude Code",
      server: summary.languageServers?.length ? summary.languageServers.join(", ") : null,
      agent: summary.agentVersions?.length ? summary.agentVersions.join(", ") : null,
      efforts: (summary.efforts ?? []).filter(Boolean),
      pairs: summary.savings?.pairs ?? 0,
      sessions: runs.length,
      unpaired: summary.unpaired ?? 0,
      draws: summary.draws ?? 4000,
      targets,
      hasPair,
    },
    arms,
    sav,
    types,
    levels,
    codebases,
    serverUse,
  };
}

const CSS = `
html,body{margin:0;padding:0}
.dz{position:relative;container-type:inline-size;box-sizing:border-box;-webkit-font-smoothing:antialiased;text-size-adjust:100%}
.dz[data-theme=light]{color-scheme:light}
.dz[data-theme=dark]{color-scheme:dark}
.dz *,.dz *::before,.dz *::after{box-sizing:inherit}
.dz svg{display:block;overflow:visible;max-width:100%;height:auto}
.dz button{font:inherit;color:inherit;cursor:pointer}
.dz :focus-visible{outline:2px solid var(--focus,currentColor);outline-offset:2px}
.dz-tip{position:absolute;left:0;top:0;z-index:9;pointer-events:none;max-width:260px;padding:6px 9px;font:500 12px/1.35 var(--tip-font,system-ui,sans-serif);color:var(--tip-fg,#fff);background:var(--tip-bg,#111);border-radius:var(--tip-radius,10px);box-shadow:0 4px 16px rgb(0 0 0/.18);white-space:pre-line}
.dz-tip[hidden]{display:none}
.dz [data-tip]{cursor:default}
.dz [data-tip]:focus{outline:none}
.dz [data-tip]:focus-visible{outline:2px solid var(--focus,currentColor);outline-offset:1px}
.dz .scroll{overflow-x:auto;-webkit-overflow-scrolling:touch}
@media (prefers-reduced-motion:reduce){.dz *{transition:none!important;animation:none!important}}

.d-studio{
  --sans:"Avenir Next","Avenir","Nunito Sans",system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;
  --mono:ui-monospace,"SF Mono",Menlo,Consolas,monospace;
  --bg:#f3efe7;--card:#fffdf9;--soft:#f7f2e9;--ink:#2a2925;--muted:#6d675c;--hair:#e6dfd2;
  --b:#d4553b;--l:#009688;--s:#b77d00;--bt:#b33a22;--lt:#00756a;--st:#8a5d00;
  --b-soft:rgb(212 85 59/.11);--l-soft:rgb(0 150 136/.12);--s-soft:rgb(183 125 0/.13);
  --tip-bg:var(--ink);--tip-fg:var(--card);--tip-font:var(--sans);--tip-radius:10px;--focus:var(--lt);
  background:var(--bg);color:var(--ink);font:15px/1.5 var(--sans);font-variant-numeric:tabular-nums;
}
.d-studio[data-theme=dark]{
  --bg:#1a1f26;--card:#232a33;--soft:#29313b;--ink:#ebe8e2;--muted:#9da5af;--hair:#36404b;
  --b:#e8735c;--l:#22a99d;--s:#cc9215;--bt:#f0927c;--lt:#2fbfb2;--st:#e0a93a;
  --b-soft:rgb(232 115 92/.14);--l-soft:rgb(34 169 157/.15);--s-soft:rgb(204 146 21/.16);
}
.d-studio .wrap{max-width:1176px;margin:0 auto;padding:28px;display:grid;gap:20px}
.d-studio h1,.d-studio h2,.d-studio h3,.d-studio p{margin:0}

.d-studio .top{display:grid;grid-template-columns:1fr auto;gap:14px 16px;align-items:start}
.d-studio .eyebrow{display:flex;align-items:center;gap:5px;font-size:12.5px;font-weight:600;color:var(--muted);letter-spacing:.02em}
.d-studio .eyebrow i{width:9px;height:9px;border-radius:3px;background:var(--l)}
.d-studio .eyebrow i:nth-child(2){background:var(--s)}
.d-studio .eyebrow i:nth-child(3){background:var(--b);margin-right:6px}
.d-studio h1{margin-top:6px;font-size:30px;line-height:1.15;font-weight:650;letter-spacing:-.015em;max-width:26ch}
.d-studio .mode{padding:7px 14px;font-size:13px;font-weight:600;background:var(--card);border:1px solid var(--hair);border-radius:999px}
.d-studio .mode:hover{border-color:var(--muted)}
.d-studio .meta{grid-column:1/-1;display:flex;flex-wrap:wrap;gap:6px}
.d-studio .meta span{padding:3px 10px;font-size:12px;color:var(--muted);background:var(--soft);border:1px solid var(--hair);border-radius:999px;overflow-wrap:anywhere}

.d-studio .card{min-width:0;padding:24px;background:var(--card);border:1px solid var(--hair);border-radius:22px;display:grid;gap:14px;align-content:start}
.d-studio .card h2{font-size:17px;font-weight:650;letter-spacing:-.005em}
.d-studio .card .sub{margin-top:-10px;font-size:13px;color:var(--muted);max-width:68ch}
.d-studio .pair{display:grid;gap:20px;align-items:start}
.d-studio .note{padding:14px 16px;background:var(--s-soft);border-radius:14px}
.d-studio .note b{display:block;font-size:12px;letter-spacing:.04em;text-transform:uppercase;color:var(--st)}
.d-studio .note p{margin-top:2px;font-size:14px}
.d-studio .key{display:flex;flex-wrap:wrap;gap:6px 16px;font-size:12.5px;color:var(--muted)}
.d-studio .key span{display:inline-flex;align-items:center;gap:6px}
.d-studio .key i,.d-studio .sw{display:inline-block;width:10px;height:10px;border-radius:50%;background:var(--c)}
.d-studio .b{--c:var(--b)}.d-studio .l{--c:var(--l)}.d-studio .s{--c:var(--s)}

.d-studio .hero{background:linear-gradient(160deg,var(--l-soft),transparent 55%),var(--card)}
.d-studio .verdict{font-size:21px;line-height:1.35;font-weight:500;max-width:48ch}
.d-studio .verdict b{color:var(--lt)}
.d-studio .metrics{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:10px}
.d-studio .metric{padding:14px 16px;background:var(--card);border:1px solid var(--hair);border-radius:16px;display:grid}
.d-studio .metric span{font-size:12.5px;font-weight:600;color:var(--muted)}
.d-studio .metric strong{font-size:34px;line-height:1.15;font-weight:650;letter-spacing:-.02em}
.d-studio .metric strong.worse{color:var(--bt)}
.d-studio .metric small{font-size:12px;color:var(--muted)}
.d-studio .shift{display:flex;flex-wrap:wrap;gap:8px}
.d-studio .shift span{padding:6px 12px;font-size:13px;color:var(--muted);background:var(--soft);border-radius:999px}
.d-studio .shift b{color:var(--ink)}

.d-studio svg text{fill:var(--ink);font-family:var(--sans)}
.d-studio .lb{font-size:12.5px}
.d-studio .strong{font-weight:650}
.d-studio .mut,.d-studio .ax{fill:var(--muted)}
.d-studio .mut{font-size:11px}
.d-studio .ax{font-size:10.5px}
.d-studio .val{font-size:12px}
.d-studio .g{stroke:var(--hair);stroke-width:1}
.d-studio .zero{stroke:var(--muted);stroke-width:1.25;stroke-dasharray:3 3;opacity:.65}
.d-studio rect.b,.d-studio circle.b{fill:var(--b)}
.d-studio rect.l,.d-studio circle.l{fill:var(--l)}
.d-studio rect.s{fill:var(--s)}
.d-studio .dot{stroke:var(--card);stroke-width:2}
.d-studio .conn{stroke:var(--muted);stroke-width:1;opacity:.5}
.d-studio .stem{stroke:var(--l);stroke-width:2}
.d-studio .stem.worse{stroke:var(--b)}
.d-studio .ci{stroke:var(--l);stroke-width:2;fill:none;opacity:.65}
.d-studio .ci.worse{stroke:var(--b)}
.d-studio .span{stroke:var(--muted);stroke-width:2;opacity:.35}
.d-studio [data-tip]:hover{filter:brightness(1.08)}

.d-studio .grp{display:grid;gap:4px;padding-top:12px;border-top:1px solid var(--hair)}
.d-studio .grp:first-of-type{border-top:0;padding-top:0}
.d-studio .grp-top{display:flex;justify-content:space-between;align-items:baseline;gap:12px}
.d-studio .grp-top b{display:block;font-size:14.5px}
.d-studio .grp-top span{font-size:12px;color:var(--muted)}
.d-studio .grp-top strong{font-size:24px;font-weight:650;color:var(--lt);white-space:nowrap}
.d-studio .grp-top strong.worse{color:var(--bt)}

.d-studio table{width:100%;border-collapse:collapse;font-size:13.5px}
.d-studio th,.d-studio td{padding:8px 10px;text-align:left;vertical-align:middle}
.d-studio thead th{font-size:12px;font-weight:600;color:var(--muted);white-space:nowrap}
.d-studio small{color:var(--muted);font-size:11.5px}
.d-studio .none{color:var(--muted)}
.d-studio .arms th:first-child{font-weight:500;color:var(--muted);white-space:nowrap}
.d-studio .arms tbody tr+tr>*{border-top:1px solid var(--hair)}
.d-studio .arms td small{display:block;line-height:1.2}
.d-studio .arms td b{color:var(--lt)}
.d-studio .arms td b.worse{color:var(--bt)}
.d-studio .arms .sw{margin-right:6px;vertical-align:-1px}
.d-studio .empty{padding:20px 0;color:var(--muted);font-size:14px}

@container (min-width:640px){
  .d-studio .metrics{grid-template-columns:repeat(4,minmax(0,1fr))}
}
@container (min-width:960px){
  .d-studio .pair{grid-template-columns:repeat(2,minmax(0,1fr))}
  .d-studio h1{font-size:36px}
}
@container (max-width:559px){
  .d-studio .wrap{padding:16px;gap:14px}
  .d-studio .card{padding:16px;border-radius:18px}
  .d-studio h1{font-size:24px}
  .d-studio .verdict{font-size:18px}
  .d-studio .metric{padding:12px}
  .d-studio .metric strong{font-size:28px}
  .d-studio .arms{font-size:12px}
  .d-studio .arms th,.d-studio .arms td{padding:6px 4px}
  .d-studio .arms th:first-child,.d-studio .arms thead th{white-space:normal}
}
`.trim();

const CLIENT_SCRIPT = `
(() => {
  const esc = (s) => String(s).replace(/[&<>"]/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[ch]);
  const sum = (xs) => xs.reduce((t, x) => t + x, 0);
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many);
  const sec = (v) => (v === null || v === undefined ? "n/a" : Math.round(v) + "s");
  const dur = (s) => (s === null || s === undefined ? "n/a" : Math.abs(s) >= 60 ? (s / 60).toFixed(1) + " min" : Math.round(s) + "s");
  const usd = (v) => {
    if (v === null || v === undefined) return "n/a";
    if (v === 0) return "$0.00";
    return v < 0.005 ? "<$0.01" : "$" + v.toFixed(2);
  };
  const fmtNum = (v) => (v === null || v === undefined ? "n/a" : Number.isInteger(v) ? String(v) : v.toFixed(1));
  const pct = (v) => (v === null || v === undefined ? "n/a" : (v < 0 ? "\\u2212" + Math.abs(v) : String(v)) + "%");
  const savFmt = (v) => {
    if (v === null || v === undefined) return "n/a";
    if (v > 0) return "\\u2212" + v + "%";
    if (v < 0) return "+" + Math.abs(v) + "%";
    return "0%";
  };
  const scale = (d0, d1, r0, r1) => (v) => (d1 === d0 ? (r0 + r1) / 2 : r0 + ((v - d0) / (d1 - d0)) * (r1 - r0));
  const topVal = (max, step) => Math.max(step, Math.ceil((max * 1.05) / step) * step);
  const range = (from, to, step) => {
    const out = [];
    for (let v = from; v <= to + step * 0.001; v += step) out.push(Math.round(v * 1000) / 1000);
    return out;
  };
  const niceTimeStep = (maxSec, targetTicks) => {
    const steps = [5, 10, 15, 30, 60, 120, 300, 600, 900, 1200, 1800, 3600];
    const rough = maxSec / Math.max(2, targetTicks);
    return steps.find((s) => s >= rough) || Math.ceil(rough / 600) * 600;
  };
  const fmtAxisTime = (v) => (v === 0 ? "0" : v >= 60 ? (v % 60 === 0 ? v / 60 + "m" : (v / 60).toFixed(1) + "m") : v + "s");
  const T = (x, y, s, cls, anchor = "start") =>
    '<text x="' + x + '" y="' + y + '" class="' + cls + '" text-anchor="' + anchor + '">' + esc(s) + "</text>";
  const ticks = (x, values, top, bottom, fmt) =>
    values
      .map((v) => '<line class="g" x1="' + x(v) + '" x2="' + x(v) + '" y1="' + top + '" y2="' + bottom + '"/>' + T(x(v), bottom + 14, fmt(v), "ax", "middle"))
      .join("");
  const svg = (w, h, body, cls = "", label = "") =>
    '<svg class="' + cls + '" width="' + w + '" height="' + h + '" viewBox="0 0 ' + w + " " + h + '"' +
    (label ? ' role="' + (body.includes("data-tip") ? "group" : "img") + '" aria-label="' + esc(label) + '"' : ' aria-hidden="true"') +
    ">" + body + "</svg>";
  const tip = (text) => ' tabindex="0" data-tip="' + esc(text) + '"';
  const card = (title, sub, body) =>
    '<section class="card"><h2>' + esc(title) + "</h2>" + (sub ? '<p class="sub">' + sub + "</p>" : "") + body + "</section>";
  const note = (text) => '<aside class="note"><b>What this means</b><p>' + esc(text) + "</p></aside>";
  const key = (items) =>
    '<p class="key">' + items.map(([cls, label]) => '<span><i class="' + cls + '"></i>' + esc(label) + "</span>").join("") + "</p>";

  const armById = Object.fromEntries(D.arms.map((a) => [a.id, a]));
  const B = armById.baseline || null;
  const L = armById.lsp || null;
  const hasPair = D.meta.hasPair && B && L;
  const solvedSpan = (arms) =>
    hasPair
      ? "solved " + arms.baseline.solved + "/" + arms.baseline.n + " \\u2192 " + arms.lsp.solved + "/" + arms.lsp.n
      : D.arms.map((a) => "solved " + (arms[a.id]?.solved ?? 0) + "/" + (arms[a.id]?.n ?? 0)).join(" \\u00b7 ");
  const savByKey = Object.fromEntries(D.sav.map((s) => [s.k, s]));

  function waterfall(w) {
    const narrow = w < 440;
    const bTot = sum(D.types.map((t) => t.bSec ?? 0));
    const lTot = sum(D.types.map((t) => t.lSec ?? 0));
    let run = bTot;
    let peak = Math.max(bTot, lTot, 1);
    const stepRows = D.types.map((t) => {
      const bSec = t.bSec ?? 0;
      const lSec = t.lSec ?? 0;
      const delta = bSec - lSec;
      const next = Math.max(0, run - delta);
      const a = Math.min(run, next);
      const b = Math.max(run, next);
      peak = Math.max(peak, b);
      run = next;
      const deltaTip = delta >= 0 ? Math.round(delta).toLocaleString("en-US") + "s saved" : Math.round(-delta).toLocaleString("en-US") + "s slower";
      return {
        name: t.label,
        a,
        b,
        edgeVal: next,
        delta,
        k: delta >= 0 ? "s" : "b",
        tip: t.title + ": " + deltaTip + "\\n" + sec(bSec) + " \\u2192 " + sec(lSec) + " (" + savFmt(t.saved) + ")",
      };
    });
    const rows = [
      { name: "Baseline total", a: 0, b: bTot, edgeVal: bTot, delta: null, k: "b", tip: "Without the server: " + Math.round(bTot).toLocaleString("en-US") + "s over " + plural(D.meta.pairs, "pair", "pairs") },
      ...stepRows,
      { name: "With the server", a: 0, b: lTot, edgeVal: lTot, delta: null, k: "l", tip: "With the server: " + Math.round(lTot).toLocaleString("en-US") + "s over " + plural(D.meta.pairs, "pair", "pairs") },
    ];
    const step = niceTimeStep(peak, narrow ? 3 : 6);
    const domainMax = Math.ceil(peak / step) * step;
    const x = scale(0, domainMax, narrow ? 116 : 156, w - 78);
    const rowH = 30;
    const bottom = rows.length * rowH;
    const body = rows
      .map((r, i) => {
        const y = i * rowH + 8;
        const edge = x(r.edgeVal);
        const next = i < rows.length - 1 ? '<line class="conn" x1="' + edge + '" x2="' + edge + '" y1="' + (y + 14) + '" y2="' + (y + rowH) + '"/>' : "";
        const rw = Math.max(2, x(r.b) - x(r.a));
        const valText = r.delta === null ? dur(r.b - r.a) : (r.delta > 0 ? "\\u2212" : r.delta < 0 ? "+" : "") + dur(Math.abs(r.delta));
        return (
          T(0, y + 11, r.name, r.delta === null ? "lb strong" : "lb") +
          '<rect class="' + r.k + '" x="' + x(r.a) + '" y="' + y + '" width="' + rw + '" height="14" rx="4"' + tip(r.tip) + "/>" +
          next +
          T(x(r.b) + 7, y + 11, valText, r.delta === null ? "val strong" : "val")
        );
      })
      .join("");
    const label = "Wall time summed over " + plural(D.meta.pairs, "pair", "pairs") + ": " + dur(bTot) + " without the server, " + dur(lTot) + " with it.";
    return {
      hasSlower: stepRows.some((r) => r.delta < 0),
      bTot,
      lTot,
      svg: svg(w, bottom + 26, ticks(x, range(0, domainMax, step), 0, bottom + 4, fmtAxisTime) + body, "", label),
    };
  }

  function lollipops(w) {
    const vals = D.types.map((t) => t.saved).filter((v) => v !== null);
    const minVal = vals.length ? Math.min(0, ...vals) : 0;
    const maxVal = vals.length ? Math.max(100, ...vals) : 100;
    const from = Math.floor(minVal / 25) * 25;
    const to = Math.ceil(maxVal / 25) * 25;
    const step = to - from > 150 || (w < 440 && to - from > 100) ? 50 : 25;
    const axisFrom = Math.floor(from / step) * step;
    const axisTo = Math.ceil(to / step) * step;
    const x = scale(axisFrom, axisTo, w < 440 ? 128 : 172, w - 52);
    const rowH = 46;
    const bottom = D.types.length * rowH;
    const zeroLine = axisFrom < 0 ? '<line class="zero" x1="' + x(0) + '" x2="' + x(0) + '" y1="0" y2="' + bottom + '"/>' : "";
    const body = D.types
      .map((t, i) => {
        const cy = i * rowH + 20;
        const head = T(0, cy + 1, t.label, "lb strong") + T(0, cy + 17, solvedSpan(t.arms), "mut");
        if (t.saved === null) return head + T(x(0) + 8, cy + 4, "n/a", "mut");
        const worse = t.saved < 0;
        const valX = worse ? x(0) + 10 : x(t.saved) + 12;
        const tipText = t.title + ": " + (worse ? Math.abs(t.saved) + "% more wall time" : t.saved + "% less wall time") + "\\n" + solvedSpan(t.arms);
        return (
          head +
          '<line class="stem' + (worse ? " worse" : "") + '" x1="' + x(0) + '" x2="' + x(t.saved) + '" y1="' + cy + '" y2="' + cy + '"/>' +
          '<circle class="' + (worse ? "b" : "l") + ' dot" cx="' + x(t.saved) + '" cy="' + cy + '" r="6"' + tip(tipText) + "/>" +
          T(valX, cy + 4, pct(t.saved), "val strong")
        );
      })
      .join("");
    const label = "Share of wall time saved by task type: " + D.types.map((t) => t.label.toLowerCase() + " " + pct(t.saved)).join(", ") + ".";
    return svg(w, bottom + 22, ticks(x, range(axisFrom, axisTo, step), 0, bottom, pct) + zeroLine + body, "", label);
  }

  function singleArmTypes(w, arm) {
    const vals = D.types.map((t) => t.arms[arm.id]?.medSec ?? 0);
    const max = topVal(Math.max(10, ...vals), 10);
    const step = niceTimeStep(max, w < 440 ? 3 : 5);
    const domainMax = Math.ceil(max / step) * step;
    const x = scale(0, domainMax, w < 440 ? 128 : 172, w - 52);
    const rowH = 44;
    const bottom = D.types.length * rowH;
    const cls = arm.id === "lsp" ? "l" : "b";
    const body = D.types
      .map((t, i) => {
        const m = t.arms[arm.id] || { n: 0, solved: 0, medSec: null };
        const cy = i * rowH + 18;
        const head = T(0, cy + 1, t.label, "lb strong") + T(0, cy + 16, "solved " + m.solved + "/" + m.n, "mut");
        if (m.medSec === null) return head + T(x(0) + 8, cy + 4, "n/a", "mut");
        const rw = Math.max(2, x(m.medSec) - x(0));
        return (
          head +
          '<rect class="' + cls + '" x="' + x(0) + '" y="' + (cy - 7) + '" width="' + rw + '" height="14" rx="4"' + tip(t.title + ": median " + sec(m.medSec) + "\\nsolved " + m.solved + "/" + m.n) + "/>" +
          T(x(m.medSec) + 8, cy + 4, sec(m.medSec), "val strong")
        );
      })
      .join("");
    return svg(w, bottom + 22, ticks(x, range(0, domainMax, step), 0, bottom, fmtAxisTime) + body, "", "Median wall time by task type.");
  }

  function intervals(w) {
    const nums = D.sav.flatMap((s) => [s.v, s.lo, s.hi]).filter((v) => v !== null);
    const minV = nums.length ? Math.min(...nums) : 0;
    const maxV = nums.length ? Math.max(...nums) : 100;
    const span = maxV - minV;
    let step = span > 100 ? 25 : span > 45 ? 15 : 10;
    let from = Math.floor((minV - step * 0.4) / step) * step;
    let to = Math.ceil((maxV + step * 0.4) / step) * step;
    if (w < 440 && (to - from) / step > 4) {
      step = step * 2;
      from = Math.floor((minV - step * 0.25) / step) * step;
      to = Math.ceil((maxV + step * 0.25) / step) * step;
    }
    if (from === to) {
      from -= step;
      to += step;
    }
    const x = scale(from, to, w < 440 ? 114 : 156, w - 20);
    const rowH = 52;
    const bottom = D.sav.length * rowH + 8;
    const zeroLine = from <= 0 && to >= 0 ? '<line class="zero" x1="' + x(0) + '" x2="' + x(0) + '" y1="8" y2="' + bottom + '"/>' : "";
    const body = D.sav
      .map((s, i) => {
        const cy = i * rowH + 30;
        const subText = s.v === null ? "unavailable" : s.lo !== null && s.hi !== null ? s.lo + " to " + s.hi + "%" : "point estimate";
        const head = T(0, cy - 1, s.label, "lb strong") + T(0, cy + 15, subText, "mut");
        if (s.v === null) return head + T(x((from + to) / 2), cy + 4, "n/a", "mut", "middle");
        const worse = s.v < 0;
        const whisker =
          s.lo !== null && s.hi !== null
            ? '<line class="ci' + (worse ? " worse" : "") + '" x1="' + x(s.lo) + '" x2="' + x(s.hi) + '" y1="' + cy + '" y2="' + cy + '"/>' +
              '<path class="ci' + (worse ? " worse" : "") + '" d="M' + x(s.lo) + " " + (cy - 6) + "v12M" + x(s.hi) + " " + (cy - 6) + 'v12"/>'
            : "";
        const tipText = s.label + ": " + s.v + "% saved" + (s.lo !== null && s.hi !== null ? "\\n95% CI " + s.lo + " to " + s.hi + "%" : "\\nFewer than 10 tasks; no 95% CI");
        return (
          head +
          whisker +
          '<circle class="' + (worse ? "b" : "l") + ' dot" cx="' + x(s.v) + '" cy="' + cy + '" r="6"' + tip(tipText) + "/>" +
          T(x(s.v), cy - 12, pct(s.v), "val strong", "middle")
        );
      })
      .join("");
    const label =
      "Share saved with 95% intervals: " +
      D.sav.map((s) => s.label.toLowerCase() + " " + (s.v === null ? "n/a" : pct(s.v) + (s.lo !== null ? " (" + s.lo + " to " + s.hi + "%)" : ""))).join(", ") +
      ".";
    return svg(w, bottom + 22, ticks(x, range(from, to, step), 8, bottom, pct) + zeroLine + body, "", label);
  }

  function groups(items, titleOf, subOf, w, max) {
    const x = scale(0, max, 18, w - 18);
    return items
      .map((g) => {
        const title = titleOf(g);
        const sub = subOf(g);
        let chart = "";
        let badge = "";
        if (hasPair) {
          const bMed = g.arms.baseline?.medSec;
          const lMed = g.arms.lsp?.medSec;
          const b = bMed !== null ? x(bMed) : null;
          const l = lMed !== null ? x(lMed) : null;
          const spanLine = b !== null && l !== null ? '<line class="span" x1="' + Math.min(b, l) + '" x2="' + Math.max(b, l) + '" y1="12" y2="12"/>' : "";
          const dots =
            (b !== null ? '<circle class="b dot" cx="' + b + '" cy="12" r="6"' + tip("Baseline median " + sec(bMed)) + "/>" : "") +
            (l !== null ? '<circle class="l dot" cx="' + l + '" cy="12" r="6"' + tip("LSP median " + sec(lMed)) + "/>" : "");
          let labels = "";
          if (b !== null && l !== null) {
            if (Math.abs(b - l) < 34) {
              if (Math.round(bMed) === Math.round(lMed)) {
                labels = T(b, 34, sec(bMed), "ax", "middle");
              } else {
                const leftIsB = b < l;
                labels =
                  T(Math.min(b, l) - 4, 34, sec(leftIsB ? bMed : lMed), "ax", "end") +
                  T(Math.max(b, l) + 4, 34, sec(leftIsB ? lMed : bMed), "ax", "start");
              }
            } else {
              labels = T(b, 34, sec(bMed), "ax", "middle") + T(l, 34, sec(lMed), "ax", "middle");
            }
          } else if (b !== null) {
            labels = T(b, 34, sec(bMed), "ax", "middle");
          } else if (l !== null) {
            labels = T(l, 34, sec(lMed), "ax", "middle");
          }
          chart = svg(w, 40, '<line class="g" x1="' + x(0) + '" x2="' + x(max) + '" y1="12" y2="12"/>' + spanLine + dots + labels, "", title + ": median " + sec(bMed) + " baseline, " + sec(lMed) + " with LSP");
          const worse = g.saved !== null && g.saved < 0;
          badge = '<strong' + (worse ? ' class="worse"' : "") + ">" + esc(savFmt(g.saved)) + "</strong>";
        } else {
          const arm = D.arms[0];
          const med = g.arms[arm.id]?.medSec;
          const cx = med !== null ? x(med) : null;
          const cls = arm.id === "lsp" ? "l" : "b";
          const dot = cx !== null ? '<circle class="' + cls + ' dot" cx="' + cx + '" cy="12" r="6"' + tip(arm.title + " median " + sec(med)) + "/>" + T(cx, 34, sec(med), "ax", "middle") : "";
          chart = svg(w, 40, '<line class="g" x1="' + x(0) + '" x2="' + x(max) + '" y1="12" y2="12"/>' + dot, "", title + ": median " + sec(med));
          badge = "<strong>" + esc(sec(med)) + "</strong>";
        }
        return '<div class="grp"><div class="grp-top"><div><b>' + esc(title) + "</b><span>" + esc(sub) + "</span></div>" + badge + "</div>" + chart + "</div>";
      })
      .join("");
  }

  function armTable() {
    const none = '<span class="none">n/a</span>';
    const row = (name, cells) => '<tr><th scope="row">' + esc(name) + "</th>" + cells.map((v) => "<td>" + v + "</td>").join("") + "</tr>";
    const head = D.arms
      .map((a) => '<th scope="col" title="' + esc(a.title) + '"><i class="sw ' + (a.id === "lsp" ? "l" : "b") + '"></i>' + esc(a.short) + "</th>")
      .join("");
    const emph = (a, text, worse = false) => (a.id === "lsp" && hasPair ? "<b" + (worse ? ' class="worse"' : "") + ">" + text + "</b>" : text);
    const body = [
      row(hasPair ? "Paired sessions" : "Sessions", D.arms.map((a) => String(a.sessions))),
      row("Solved", D.arms.map((a) => emph(a, a.solved + "/" + a.sessions) + (a.rate !== null ? "<small>" + a.rate + "%</small>" : ""))),
      row("Median time", D.arms.map((a) => emph(a, sec(a.medSec)))),
      row("Median tool calls", D.arms.map((a) => emph(a, fmtNum(a.medCalls)))),
      row("Median turns", D.arms.map((a) => emph(a, fmtNum(a.medTurns)))),
      row("Median cost", D.arms.map((a) => emph(a, usd(a.medUsd)))),
      row(
        "Total cost",
        D.arms.map((a) => emph(a, usd(a.totalUsd)) + (a.withoutCost > 0 ? "<small>" + a.withoutCost + " without cost</small>" : ""))
      ),
    ];
    if (D.serverUse) {
      const u = D.serverUse;
      body.push(
        row(
          "Server called",
          D.arms.map((a) =>
            a.id === "lsp" ? emph(a, u.called + "/" + u.sessions) + "<small>" + u.answeredCalls + " calls</small>" : none
          )
        )
      );
    }
    if (hasPair) {
      for (const s of D.sav) {
        body.push(
          row(
            s.label + " saved",
            D.arms.map((a) => {
              if (a.id !== "lsp") return none;
              if (s.v === null) return none;
              return emph(a, s.v + "%", s.v < 0);
            })
          )
        );
      }
    }
    return '<div class="scroll"><table class="arms"><thead><tr><th></th>' + head + "</tr></thead><tbody>" + body.join("") + "</tbody></table></div>";
  }

  function heroVerdict() {
    if (!hasPair) {
      if (D.arms.length === 0) return "No completed sessions were recorded in this run.";
      const a = D.arms[0];
      const lead =
        a.id === "lsp"
          ? "With the language server"
          : a.id === "baseline"
            ? "Without the language server"
            : "In the " + esc(a.short) + " arm";
      return lead + ", the agent solved <b>" + a.solved + " of " + a.sessions + "</b> refactors, with a median session of <b>" + esc(sec(a.medSec)) + "</b>.";
    }
    let solvePart;
    if (L.solved > B.solved) solvePart = "With the server, the agent solved <b>" + L.solved + " of " + L.sessions + "</b> refactors instead of " + B.solved;
    else if (L.solved === B.solved) solvePart = "Both arms solved <b>" + L.solved + " of " + L.sessions + "</b> refactors";
    else solvePart = "With the server, the agent solved <b>" + L.solved + " of " + L.sessions + "</b> refactors compared with " + B.solved + " without it";
    let speedPart = ".";
    if (B.medSec > 0 && L.medSec > 0) {
      if (B.medSec > L.medSec) speedPart = ", and the median session was <b>" + (B.medSec / L.medSec).toFixed(1) + "\\u00d7 shorter</b>.";
      else if (L.medSec > B.medSec) speedPart = ", and the median session was <b>" + (L.medSec / B.medSec).toFixed(1) + "\\u00d7 longer</b>.";
      else speedPart = ", with the same median session time.";
    }
    return solvePart + speedPart;
  }

  function typeNote() {
    const ranked = D.types.filter((t) => t.saved !== null);
    if (ranked.length === 0) return "No paired wall-time figures are available per task type.";
    const fastest = ranked[0];
    const slowest = ranked[ranked.length - 1];
    const faster = ranked.filter((t) => t.saved > 0);
    const slower = ranked.filter((t) => t.saved < 0);
    let text;
    if (slower.length === 0 && faster.length === ranked.length) {
      text =
        ranked.length === 1
          ? fastest.label + " ran " + fastest.saved + "% faster with the server."
          : "Every task type ran faster with the server, from " + slowest.saved + "% for " + slowest.label.toLowerCase() + " up to " + fastest.saved + "% for " + fastest.label.toLowerCase() + ".";
    } else if (faster.length === 0) {
      text = "None of the task types ran faster with the server in this run; " + slowest.label.toLowerCase() + " took " + Math.abs(slowest.saved) + "% more time.";
    } else {
      text =
        fastest.label + " gained the most (" + fastest.saved + "% less wall time), while " + slower.map((t) => t.label.toLowerCase() + " took " + Math.abs(t.saved) + "% more time").join(", ") + ".";
    }
    const rescued = D.types.filter((t) => (t.arms.lsp?.solved ?? 0) > (t.arms.baseline?.solved ?? 0));
    const regressed = D.types.filter((t) => (t.arms.lsp?.solved ?? 0) < (t.arms.baseline?.solved ?? 0));
    if (rescued.length) {
      text += " The server solved more sessions on " + rescued.map((t) => t.label.toLowerCase() + " (" + t.arms.baseline.solved + "/" + t.arms.baseline.n + " to " + t.arms.lsp.solved + "/" + t.arms.lsp.n + ")").join(", ") + ".";
    }
    if (regressed.length) {
      text += " Baseline solved more on " + regressed.map((t) => t.label.toLowerCase() + " (" + t.arms.baseline.solved + "/" + t.arms.baseline.n + " vs " + t.arms.lsp.solved + "/" + t.arms.lsp.n + ")").join(", ") + ".";
    }
    return text;
  }

  function intervalNote() {
    const withCi = D.sav.filter((s) => s.lo !== null && s.hi !== null);
    if (withCi.length === 0) {
      return "Fewer than 10 tasks carry paired totals, so this run shows point estimates without 95% bootstrap intervals.";
    }
    const allPositive = withCi.every((s) => s.lo > 0);
    if (allPositive) {
      const lowest = withCi.reduce((a, s) => (s.lo < a.lo ? s : a));
      return "Every interval sits above zero. The lowest lower bound is " + lowest.lo + "%, for " + lowest.label.toLowerCase() + ".";
    }
    const below = withCi.filter((s) => s.hi < 0);
    const crossing = withCi.filter((s) => s.lo <= 0 && s.hi >= 0);
    const parts = [];
    if (crossing.length) parts.push(crossing.map((s) => s.label.toLowerCase()).join(", ") + (crossing.length === 1 ? " crosses zero" : " cross zero"));
    if (below.length) parts.push(below.map((s) => s.label.toLowerCase()).join(", ") + (below.length === 1 ? " sits below zero" : " sit below zero"));
    return "Not every interval is clear of zero: " + parts.join("; ") + ".";
  }

  function render(root, theme) {
    const w = Math.max(root.clientWidth, 320);
    const [pad, cp] = w < 560 ? [16, 16] : [28, 24];
    const cw = Math.min(w, 1176) - 2 * pad;
    const inner = cw - 2 * cp - 2;
    const half = w >= 960 ? Math.floor((cw - 20) / 2) - 2 * cp - 2 : inner;
    const metric = (label, value, sub, worse = false) =>
      '<div class="metric"><span>' + esc(label) + "</span><strong" + (worse ? ' class="worse"' : "") + ">" + esc(value) + "</strong><small>" + esc(sub) + "</small></div>";

    const meta = [D.meta.model + " in " + D.meta.harness];
    if (D.meta.server) meta.push("server " + D.meta.server);
    if (D.meta.efforts.length) meta.push("effort " + D.meta.efforts.join(", "));
    meta.push(hasPair ? plural(D.meta.pairs, "pair", "pairs") + " \\u00b7 " + plural(D.meta.sessions, "session", "sessions") : plural(D.meta.sessions, "session", "sessions"));
    if (D.meta.unpaired > 0) meta.push(D.meta.unpaired + " unpaired excluded");
    const levelLabels = D.levels.map((g) => g.id).filter((id) => id !== null);
    meta.push(
      plural(D.codebases.length, "codebase", "codebases") +
        " \\u00b7 " +
        plural(D.types.length, "task type", "task types") +
        (levelLabels.length ? " \\u00b7 levels " + levelLabels.join(", ") : "")
    );

    const title = hasPair ? "Elm refactors with and without the language server" : "Elm refactoring benchmark";
    const out = [
      '<header class="top"><div class="title"><p class="eyebrow"><i></i><i></i><i></i>elm-lsp-rust refactoring benchmark</p><h1>' +
        esc(title) +
        '</h1></div><button type="button" class="mode" data-theme-toggle>' +
        (theme === "dark" ? "Light mode" : "Dark mode") +
        '</button><p class="meta">' +
        meta.map((m) => "<span>" + esc(m) + "</span>").join("") +
        "</p></header>",
    ];

    if (hasPair) {
      const wt = savByKey.wallMs;
      const cs = savByKey.costUsd;
      const it = savByKey.inputTokens;
      const ciSub = (s) => (s.lo !== null && s.hi !== null ? "95% CI " + s.lo + " to " + s.hi + "%" : "across " + plural(s.pairs, "pair", "pairs"));
      const costSub = cs.b !== null && cs.l !== null && cs.pairs > 0 ? usd(cs.b) + " \\u2192 " + usd(cs.l) + " in total" : "cost unavailable";
      const shifts = [
        "<span>Median session <b>" + esc(sec(B.medSec)) + " \\u2192 " + esc(sec(L.medSec)) + "</b></span>",
        "<span>Median tool calls <b>" + esc(fmtNum(B.medCalls)) + " \\u2192 " + esc(fmtNum(L.medCalls)) + "</b></span>",
      ];
      if (D.serverUse) {
        shifts.push("<span>Server called <b>" + D.serverUse.called + "/" + D.serverUse.sessions + "</b> sessions (" + D.serverUse.answeredCalls + " calls)</span>");
      }
      out.push(
        '<section class="card hero"><p class="verdict">' +
          heroVerdict() +
          '</p><div class="metrics">' +
          metric("Wall time", savFmt(wt.v), ciSub(wt), wt.v !== null && wt.v < 0) +
          metric("Cost", savFmt(cs.v), costSub, cs.v !== null && cs.v < 0) +
          metric("Input tokens", savFmt(it.v), ciSub(it), it.v !== null && it.v < 0) +
          metric("Solve rate", L.rate === null ? "n/a" : L.rate + "%", "vs " + (B.rate === null ? "n/a" : B.rate + "%") + " baseline", L.rate !== null && B.rate !== null && L.rate < B.rate) +
          '</div><p class="shift">' +
          shifts.join("") +
          "</p></section>"
      );

      if (D.types.length > 0) {
        const wf = waterfall(inner);
        const legend = wf.hasSlower
          ? [["b", "Baseline / extra time"], ["s", "Time saved"], ["l", "With server"]]
          : [["b", "Baseline"], ["s", "Time saved"], ["l", "With server"]];
        const fastest = D.types.filter((t) => t.saved !== null && t.saved > 0).slice(0, 2);
        const wfNote =
          wf.bTot >= wf.lTot
            ? "The agent spent " + dur(wf.bTot) + " on these " + plural(D.meta.pairs, "refactor", "refactors") + " without the server and " + dur(wf.lTot) + " with it." +
              (fastest.length === 2
                ? " " + fastest[0].label + " and " + fastest[1].label.toLowerCase() + " shrank the most, by " + fastest[0].saved + "% and " + fastest[1].saved + "%."
                : fastest.length === 1
                  ? " " + fastest[0].label + " shrank the most, by " + fastest[0].saved + "%."
                  : "")
            : "The agent spent " + dur(wf.bTot) + " without the server and " + dur(wf.lTot) + " with it across " + plural(D.meta.pairs, "pair", "pairs") + ".";
        out.push(
          card(
            "Where the time went",
            "Wall time summed over the " + esc(plural(D.meta.pairs, "pair", "pairs")) + ", stepping by each task type's difference.",
            key(legend) + wf.svg + note(wfNote)
          )
        );
      }

      out.push(
        '<div class="pair">' +
          card("Two arms side by side", "Baseline and LSP share the same " + esc(plural(D.meta.pairs, "pair", "pairs")) + ".", armTable()) +
          card(
            "Time saved by task type",
            "Share of baseline wall time saved, with solved counts for baseline \\u2192 LSP.",
            (D.types.length ? lollipops(half) + note(typeNote()) : '<p class="empty">No task types recorded.</p>')
          ) +
          "</div>"
      );

      const hasAnyCi = D.sav.some((s) => s.lo !== null && s.hi !== null);
      const hasAnyWorse = D.sav.some((s) => s.v !== null && s.v < 0);
      const ciSubtitle = hasAnyCi
        ? "Point estimate and 95% bootstrap interval (" + D.meta.draws.toLocaleString("en-US") + " draws resampling the " + esc(plural(D.meta.targets, "task", "tasks")) + ")."
        : "Point estimates across " + esc(plural(D.meta.targets, "task", "tasks")) + " (95% bootstrap intervals require at least 10 tasks).";
      out.push(
        card(
          "How sure are the savings?",
          ciSubtitle,
          key(hasAnyWorse ? [["l", "Saving"], ["b", "Increase"]] : [["l", "Saving"]]) + intervals(inner) + note(intervalNote())
        )
      );
    } else {
      const a = D.arms[0];
      const shifts = [];
      if (D.serverUse) {
        shifts.push("<span>Server called <b>" + D.serverUse.called + "/" + D.serverUse.sessions + "</b> sessions (" + D.serverUse.answeredCalls + " calls)</span>");
      }
      if (a) {
        out.push(
          '<section class="card hero"><p class="verdict">' +
            heroVerdict() +
            '</p><div class="metrics">' +
            metric("Solve rate", a.rate === null ? "n/a" : a.rate + "%", a.solved + " of " + a.sessions + " solved") +
            metric("Median time", sec(a.medSec), dur(a.totalSec) + " total") +
            metric("Median cost", usd(a.medUsd), usd(a.totalUsd) + " total") +
            metric("Median tool calls", fmtNum(a.medCalls), fmtNum(a.medTurns) + " median turns") +
            "</div>" +
            (shifts.length ? '<p class="shift">' + shifts.join("") + "</p>" : "") +
            "</section>"
        );
        out.push(
          '<div class="pair">' +
            card("Arm summary", "Single-arm run (" + esc(a.title) + "). Run both arms for paired savings.", armTable()) +
            card("Median time by task type", "Median wall time per session and solved count.", D.types.length ? singleArmTypes(half, a) : '<p class="empty">No task types recorded.</p>') +
            "</div>"
        );
      } else {
        out.push('<section class="card hero"><p class="verdict">' + heroVerdict() + "</p></section>");
      }
    }

    const groupMeds = D.levels.concat(D.codebases).flatMap((g) => Object.values(g.arms).map((m) => m.medSec)).filter((v) => v !== null);
    const maxMed = topVal(Math.max(10, ...groupMeds), 10);
    const legendDots = hasPair ? key([["b", "Baseline median"], ["l", "LSP median"]]) : "";
    const groupW = D.levels.length > 0 && D.codebases.length > 0 ? half : inner;
    const breakdownCards = [];
    if (D.levels.length > 0) {
      breakdownCards.push(
        card(
          "By level",
          hasPair ? "Median wall time per session, baseline to LSP." : "Median wall time per session.",
          legendDots +
            groups(
              D.levels,
              (g) => (g.id === null ? "All targets" : g.id + "-file targets"),
              (g) => (hasPair ? plural(g.pairs, "pair", "pairs") + " \\u00b7 " : "") + solvedSpan(g.arms),
              groupW,
              maxMed
            )
        )
      );
    }
    if (D.codebases.length > 0) {
      breakdownCards.push(
        card(
          "By codebase",
          "Same measure across " + esc(plural(D.codebases.length, "Elm codebase", "Elm codebases")) + ".",
          groups(
            D.codebases,
            (g) => "Codebase " + g.id,
            (g) => {
              const parts = [];
              if (g.modules !== null) parts.push(g.modules + " modules");
              if (hasPair) parts.push(plural(g.pairs, "pair", "pairs"));
              parts.push(solvedSpan(g.arms));
              return parts.join(" \\u00b7 ");
            },
            groupW,
            maxMed
          )
        )
      );
    }
    if (breakdownCards.length === 2) {
      out.push('<div class="pair">' + breakdownCards.join("") + "</div>");
    } else if (breakdownCards.length === 1) {
      out.push(breakdownCards[0]);
    }

    return '<div class="wrap">' + out.join("") + "</div>";
  }

  const root = document.getElementById("app");
  const dark = matchMedia("(prefers-color-scheme: dark)");
  let forcedTheme = null;
  let width = 0;
  const tipEl = document.createElement("div");
  tipEl.className = "dz-tip";
  tipEl.id = "dz-tip";
  tipEl.setAttribute("role", "tooltip");
  tipEl.hidden = true;

  const theme = () => forcedTheme || (dark.matches ? "dark" : "light");
  const hide = () => {
    tipEl.hidden = true;
  };
  const show = (el, x, above, below) => {
    tipEl.textContent = el.dataset.tip;
    tipEl.hidden = false;
    const box = root.getBoundingClientRect();
    const left = Math.max(4, Math.min(x - box.left + 12, box.width - tipEl.offsetWidth - 4));
    const top = above - box.top - tipEl.offsetHeight - 10;
    tipEl.style.transform = "translate(" + left + "px, " + (top < 4 ? below - box.top + 14 : top) + "px)";
  };
  const showAt = (el) => {
    const r = el.getBoundingClientRect();
    show(el, r.left + r.width / 2 - 12, r.top, r.bottom);
  };

  function draw() {
    const refocusToggle = document.activeElement && document.activeElement.hasAttribute("data-theme-toggle");
    width = Math.max(root.clientWidth, 320);
    const current = theme();
    root.dataset.theme = current;
    root.innerHTML = render(root, current);
    root.append(tipEl);
    document.body.style.background = getComputedStyle(root).backgroundColor;
    hide();
    if (refocusToggle) root.querySelector("[data-theme-toggle]")?.focus();
  }

  root.addEventListener("click", (e) => {
    const toggle = e.target.closest("[data-theme-toggle]");
    if (toggle) {
      forcedTheme = theme() === "dark" ? "light" : "dark";
      return draw();
    }
    const mark = e.target.closest("[data-tip]");
    if (mark) showAt(mark);
    else hide();
  });
  root.addEventListener("pointermove", (e) => {
    if (e.pointerType === "touch") return;
    const el = e.target.closest("[data-tip]");
    if (el) show(el, e.clientX, e.clientY, e.clientY);
    else hide();
  });
  root.addEventListener("pointerleave", hide);
  root.addEventListener("focusin", (e) => {
    const el = e.target.closest("[data-tip]");
    if (!el) return hide();
    el.setAttribute("aria-describedby", tipEl.id);
    showAt(el);
  });
  root.addEventListener("focusout", hide);
  root.addEventListener("keydown", (e) => {
    if (e.key === "Escape") hide();
  });

  dark.addEventListener("change", () => {
    if (!forcedTheme) draw();
  });
  new ResizeObserver(() => {
    if (Math.abs(root.clientWidth - width) > 4) draw();
  }).observe(root);

  draw();
})();
`.trim();

const escapeHtml = (text) => String(text).replace(/[&<>"]/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[ch]);

/**
 * Render a standalone Elm Studio L3 HTML report from the object returned by summarize().
 * @param {object} summary
 * @returns {string}
 */
export function renderHtml(summary) {
  const data = prepareData(summary);
  const title = `elm-lsp-rust benchmark: ${data.meta.model}`;
  const embedded = JSON.stringify(data).replace(/</g, "\\u003c").replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029");
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>${escapeHtml(title)}</title>
<style>${CSS}</style>
</head>
<body>
<main id="app" class="dz d-studio"></main>
<script>const D=${embedded};
${CLIENT_SCRIPT}</script>
</body>
</html>
`;
}
