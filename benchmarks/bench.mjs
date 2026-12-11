#!/usr/bin/env node
/**
 * Minimal Elm refactoring benchmark for Claude Code (baseline vs lsp).
 * See benchmarks/README.md.
 */

import { existsSync, linkSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync, writeSync } from "fs";
import { join, resolve } from "path";
import { runChecks } from "../mcp-wrapper/doctor.mjs";
import { RUST_LSP_PATH } from "../mcp-wrapper/lsp-client.mjs";
import { assertMcpServer, benchmarkVersion, languageServerBuilt, languageServerVersion, serverBuild } from "./lib/agent.mjs";
import { ARMS } from "./lib/arms.mjs";
import { agentName, claudeEnvironment, DEFAULT_MODEL, EFFORTS } from "./lib/claude.mjs";
import { loadConfig } from "./lib/config.mjs";
import { widenCheck } from "./lib/entries.mjs";
import { assertIsolated } from "./lib/isolation.mjs";
import { DEFAULT_LEVELS } from "./lib/levels.mjs";
import { planCodebase, shortfallLines } from "./lib/plan.mjs";
import { assertProcessesVisible, Interrupted, isStopped, LONGEST_TIMEOUT_MS, stopAll } from "./lib/process.mjs";
import { formatSummary, renderHtml, summarize } from "./lib/report.mjs";
import { executeRun, runId } from "./lib/run.mjs";
import { closeLeftovers } from "./lib/sandbox.mjs";
import { plural, TASK_TYPES, triedTargets } from "./lib/tasks.mjs";

const USAGE = `Usage: node benchmarks/bench.mjs <command> --out <dir> [options]

  plan     Pick one target per task type and level in each codebase and write <out>/plan.json
  run      Run every planned task in every arm in Claude Code and write records to <out>/runs/
  report   Summarize the records into <out>/summary.json and <out>/report.html, and print a terminal table
  entries  Print a check command for each codebase that also compiles modules nothing imports

Options
  --out <dir>            Where the plan, records, and summary go
  --config <file>        The codebases to run on (plan, run, entries)
  --min-files <n>        Fewest files a target must involve (plan, default 5)
  --levels <list>        Target file counts (plan, default ${DEFAULT_LEVELS.join(",")}; or filter for run)
  --model <id>           Claude model for every session (run, default ${DEFAULT_MODEL})
  --effort <level>       Effort level: ${EFFORTS.join(", ")} (run, default model's own)
  --arms <list>          Arms to run (run, default ${Object.keys(ARMS).join(",")})
  --repeat <n>           Sessions per task and arm (run, default 1)
  --concurrency <n>      Parallel sessions (run, default 1)
  --only <text>          Only tasks whose id contains this text (run)
  --max-budget-usd <n>   Spending limit per session (run, default 5)
  --timeout-min <n>      Time limit per session (run, default 20)
  --agent <path>         Claude Code executable (run, default claude)

A run stopped with Ctrl-C resumes from its last finished session when run again.`;

class UsageError extends Error {}

function parseOptions(argv, known) {
  const options = {};
  for (let i = 0; i < argv.length; i += 2) {
    const name = argv[i].replace(/^--/, "");
    if (!argv[i].startsWith("--") || argv[i + 1] === undefined) {
      throw new UsageError(`Expected --<option> <value>, got "${argv.slice(i, i + 2).join(" ")}"`);
    }
    if (!known.includes(name)) {
      throw new UsageError(`Unknown option --${name}. This command takes: ${known.map((option) => `--${option}`).join(", ")}`);
    }
    options[name] = argv[i + 1];
  }
  return options;
}

function required(options, name) {
  if (options[name] === undefined) throw new UsageError(`--${name} is required`);
  return options[name];
}

function positiveNumber(options, name, fallback) {
  const value = Number(options[name] ?? fallback);
  if (!(Number.isFinite(value) && value > 0)) throw new UsageError(`--${name} must be a positive number`);
  return value;
}

function timeLimit(options) {
  const minutes = positiveNumber(options, "timeout-min", 20);
  const longest = Math.floor(LONGEST_TIMEOUT_MS / 60000);
  if (minutes > longest) throw new UsageError(`--timeout-min must be at most ${longest}, the longest that a timer of Node.js waits`);
  return minutes;
}

function wholeNumber(options, name, fallback) {
  const value = options[name] ?? String(fallback);
  if (!/^[1-9]\d*$/.test(value)) throw new UsageError(`--${name} must be a whole number of 1 or more`);
  return Number(value);
}

function levelList(options) {
  const words = options.levels.split(",");
  if (!words.every((word) => /^[1-9]\d*$/.test(word))) {
    throw new UsageError(`--levels must be whole numbers of 1 or more, separated by commas, as in ${DEFAULT_LEVELS.join(",")}`);
  }
  return [...new Set(words.map(Number))].sort((a, b) => a - b);
}

const hasRecords = (runsDir) => existsSync(runsDir) && readdirSync(runsDir).some((file) => file.endsWith(".json"));

function readJson(path) {
  try {
    return JSON.parse(readFileSync(path, "utf-8"));
  } catch (error) {
    throw new Error(`${path} cannot be read: ${error.message}`);
  }
}

const readRecords = (runsDir) =>
  existsSync(runsDir)
    ? readdirSync(runsDir)
        .filter((file) => file.endsWith(".json"))
        .sort()
        .map((file) => readJson(join(runsDir, file)))
    : [];

function writeText(path, text) {
  const unfinished = `${path}.part`;
  writeFileSync(unfinished, text);
  renameSync(unfinished, path);
}

const writeJson = (path, value) => writeText(path, `${JSON.stringify(value, null, 2)}\n`);

function isRunning(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}

function takeOutputDirectory(out) {
  const lock = join(out, "lock");
  const taken = (holder) =>
    new Error(
      `Another benchmark, process ${holder}, is working in ${out}. Wait for it, or use another --out. ` +
        `If no benchmark is running there, delete ${lock}.`
    );
  const holderOf = (file) => {
    try {
      const pid = Number(readFileSync(file, "utf-8"));
      return Number.isSafeInteger(pid) && pid > 0 ? pid : null;
    } catch {
      return null;
    }
  };
  mkdirSync(out, { recursive: true });
  const own = `${lock}.${process.pid}.holder`;
  writeFileSync(own, String(process.pid));
  try {
    for (let attempt = 0; attempt < 5; attempt++) {
      try {
        linkSync(own, lock);
        process.on("exit", () => rmSync(lock, { force: true }));
        return;
      } catch (error) {
        if (["EPERM", "ENOTSUP", "EXDEV"].includes(error.code)) {
          throw new Error(`The file system of ${out} takes no hard links, so it cannot hold the lock of the benchmark. Use another --out.`);
        }
        if (error.code !== "EEXIST") throw error;
      }
      const holder = holderOf(lock);
      if (holder !== null && holder !== process.pid && isRunning(holder)) throw taken(holder);

      const aside = `${lock}.${process.pid}`;
      try {
        renameSync(lock, aside);
      } catch {
        continue;
      }
      const moved = holderOf(aside);
      if (moved !== holder && isRunning(moved)) {
        try {
          linkSync(aside, lock);
        } catch {
          // Another process took the lock
        }
        rmSync(aside, { force: true });
        throw taken(moved);
      }
      rmSync(aside, { force: true });
    }
    throw new Error(`Could not take ${lock}. Other benchmarks keep taking it.`);
  } finally {
    rmSync(own, { force: true });
  }
}

function readPlan(out) {
  const path = join(out, "plan.json");
  if (!existsSync(path)) throw new Error(`${path} does not exist. Run the plan command first.`);
  return readJson(path);
}

async function plan(options) {
  const out = resolve(required(options, "out"));
  const minFiles = wholeNumber(options, "min-files", 5);
  const levels = options.levels === undefined ? DEFAULT_LEVELS : levelList(options);
  const { codebases } = loadConfig(resolve(required(options, "config")));
  if (hasRecords(join(out, "runs"))) {
    throw new Error(`${join(out, "runs")} holds the records of an earlier plan. Use another --out, or delete that directory.`);
  }
  takeOutputDirectory(out);
  await closeLeftovers(join(out, "work"), codebases);

  const planned = { minFiles, levels, benchmark: benchmarkVersion(), codebases: [], tasks: [] };
  for (const codebase of codebases) {
    const { codebase: facts, tasks, skipped, short } = await planCodebase(codebase, { workDir: join(out, "work"), minFiles, levels });
    planned.codebases.push(facts);
    planned.tasks.push(...tasks);
    console.log(
      `${codebase.label}: ${plural(tasks.length, "task", "tasks")} in ${plural(facts.modules, "module", "modules")}, of which the check command compiles ${facts.compiled}`
    );
    if (facts.outsiders > 0) {
      console.log(
        `${codebase.label}: ${plural(facts.outsiders, "Elm file lies", "Elm files lie")} outside the project's source directories. ` +
          `${plural(facts.usedByOutsiders, "possible target was", "possible targets were")} left out because such a file can use them.`
      );
    }
    if (facts.linked > 0) {
      console.log(
        `${codebase.label}: ${plural(facts.linked, "possible target was", "possible targets were")} left out because a file they involve is reached through a link.`
      );
    }
    for (const { type, heldBack, largest, unbroken, untried, leftOut } of skipped) {
      const tooSmall =
        largest === null
          ? ". Nothing in the project is a candidate for it"
          : largest < minFiles
            ? `. No candidate involves more than ${plural(largest, "file", "files")}, and --min-files asks for ${minFiles}`
            : "";
      const others = heldBack && heldBack.files > 1 ? `, and ${plural(heldBack.files - 1, "other such file holds", "other such files hold")} candidates back too` : "";
      const { trial } = TASK_TYPES.find((taskType) => taskType.id === type);
      const sentence = (text) => `. ${text[0].toUpperCase()}${text.slice(1)}`;
      const kinds = [
        leftOut.outside > 0 && `${leftOut.outside} that an Elm file outside the project can use`,
        leftOut.linked > 0 && `${leftOut.linked} that ${leftOut.linked === 1 ? "involves" : "involve"} a file that is reached through a link`,
        leftOut.occupied > 0 && `${leftOut.occupied} whose new path holds a file already`,
        leftOut.named > 0 && `${leftOut.named} whose name Lamdera looks for`,
      ].filter(Boolean);
      const reason =
        unbroken > 0
          ? sentence(trial.vain(triedTargets(unbroken)))
          : untried > 0
            ? sentence(trial.unmade(untried))
            : kinds.length > 0
              ? `. Its candidates were left out: ${kinds.join(", ")}`
              : heldBack
                ? `. ${heldBack.candidates} of its candidates ${heldBack.candidates === 1 ? "involves" : "involve"} ${heldBack.file}, which the check command does not compile${others}`
                : tooSmall;
      console.log(`${codebase.label}: no suitable target for ${type}${reason}`);
    }
    for (const line of shortfallLines(codebase.label, short)) console.log(line);
  }
  if (isStopped()) throw new Interrupted();
  writeJson(join(out, "plan.json"), planned);
  console.log(`Wrote ${join(out, "plan.json")}`);
}

async function entries(options) {
  const out = resolve(required(options, "out"));
  const { codebases } = loadConfig(resolve(required(options, "config")));
  takeOutputDirectory(out);
  await closeLeftovers(join(out, "work"), codebases);
  for (const codebase of codebases) {
    await widenCheck(codebase, { workDir: join(out, "work"), say: console.log });
  }
  if (isStopped()) throw new Interrupted();
}

function unfitServer() {
  const build = serverBuild();
  const known = "The lsp arm needs a language server whose sources are known, and";
  switch (build.unknown) {
    case "unbuilt":
      return `The lsp arm needs the language server, and ${RUST_LSP_PATH} is missing. Run node scripts/setup.mjs to build it.`;
    case "unlisted":
      return `${known} ${RUST_LSP_PATH}.d, the list of the files it was built from, is missing. Build it with node scripts/setup.mjs, which writes that list.`;
    case "gone":
      return `${known} none of the files that ${RUST_LSP_PATH}.d names as its sources is there any more, as after the checkout was moved. Build it again with node scripts/setup.mjs, which writes that list anew.`;
  }
  if (build.newer === null) return null;
  return `The lsp arm needs a language server built from its sources as they are, and ${RUST_LSP_PATH} is older than ${build.newer}. Run node scripts/setup.mjs to build it again.`;
}

const SHARED = {
  model: "--model",
  effort: "--effort",
  maxBudgetUsd: "--max-budget-usd",
  timeoutMin: "--timeout-min",
  languageServer: "the language server",
  benchmark: "the benchmark's own code",
  agent: "the agent",
};

function keepSettings(out, runsDir, shared, arms) {
  const path = join(out, "run.json");
  const before = existsSync(path) && hasRecords(runsDir) ? readJson(path) : null;
  const recorded = (key) => before[key] ?? null;
  const hold = (settings) => {
    const changed = Object.keys(settings).filter((key) => before && recorded(key) !== (settings[key] ?? null));
    if (changed.length > 0) {
      const shown = (key, value) => value ?? (key === "effort" ? "Claude Code's default" : "none");
      const differences = changed
        .map((key) => `${SHARED[key]} was ${shown(key, recorded(key))} and is now ${shown(key, settings[key])}`)
        .join(", ");
      throw new Error(`${runsDir} holds records of sessions that ran differently: ${differences}. Run as before, or use another --out.`);
    }
  };
  const { languageServer, ...withoutServer } = shared;
  hold(readRecords(runsDir).some((record) => record.arm === "lsp") ? shared : withoutServer);
  const asked = Object.keys(ARMS).filter((arm) => arms.includes(arm) || before?.arms?.includes(arm));
  return (agent) => {
    hold({ agent });
    writeJson(path, { ...before, ...shared, agent, arms: asked });
  };
}

async function run(options) {
  const out = resolve(required(options, "out"));
  const { codebases } = loadConfig(resolve(required(options, "config")));
  const arms = [...new Set((options.arms ?? Object.keys(ARMS).join(",")).split(","))];
  for (const arm of arms) {
    if (!ARMS[arm]) throw new UsageError(`Unknown arm "${arm}". Known: ${Object.keys(ARMS).join(", ")}`);
  }
  const model = options.model ?? DEFAULT_MODEL;
  const effort = options.effort ?? null;
  if (effort !== null && !EFFORTS.includes(effort)) {
    throw new UsageError(`Unknown effort "${effort}". Known: ${EFFORTS.join(", ")}, the levels that Claude Code takes`);
  }
  const repeat = wholeNumber(options, "repeat", 1);
  const concurrency = wholeNumber(options, "concurrency", 1);
  const runsDir = join(out, "runs");
  const shared = {
    model,
    effort,
    maxBudgetUsd: positiveNumber(options, "max-budget-usd", 5),
    timeoutMin: timeLimit(options),
    benchmark: benchmarkVersion(),
  };
  const settings = {
    ...shared,
    workDir: join(out, "work"),
    runsDir,
    agentCommand: [options.agent?.includes("/") ? resolve(options.agent) : (options.agent ?? "claude")],
    timeoutMs: shared.timeoutMin * 60 * 1000,
    concurrency,
  };
  mkdirSync(runsDir, { recursive: true });
  takeOutputDirectory(out);
  await closeLeftovers(settings.workDir, codebases);

  const planned = readPlan(out);
  if (planned.benchmark !== shared.benchmark) {
    throw new Error(
      `${join(out, "plan.json")} was made by another state of the benchmark's code (${planned.benchmark ?? "an earlier one"}, and this is ${shared.benchmark}). ` +
        `What its tasks expect may not be what this code checks. Plan again, into another --out where this one holds records.`
    );
  }
  const levels = options.levels === undefined ? planned.levels : levelList(options);
  const unplanned = levels.filter((level) => !planned.levels.includes(level));
  if (unplanned.length > 0) {
    throw new Error(`The plan has no level ${unplanned.join(" or ")}. Its levels are ${planned.levels.join(", ")}.`);
  }
  const tasks = planned.tasks.filter((task) => task.id.includes(options.only ?? "") && levels.includes(task.level));
  if (tasks.length === 0 && planned.tasks.length > 0) {
    const asked = [options.only !== undefined && `"${options.only}" in its id`, options.levels !== undefined && `the level ${levels.join(" or ")}`].filter(Boolean);
    throw new Error(`No task of the plan has ${asked.join(" and ")}. The plan's tasks are: ${planned.tasks.map((task) => task.id).join(", ")}`);
  }

  const jobs = [];
  for (let repetition = 1; repetition <= repeat; repetition++) {
    for (const [index, task] of tasks.entries()) {
      const configured = codebases.find((candidate) => candidate.label === task.codebase);
      if (!configured) throw new Error(`The plan names codebase "${task.codebase}", which is not in the config`);
      const { commit, ...plannedWith } = planned.codebases.find((candidate) => candidate.label === task.codebase);
      for (const key of ["elmRoot", "check", "checkTimeoutMs", "link"]) {
        if (JSON.stringify(configured[key]) !== JSON.stringify(plannedWith[key])) {
          throw new Error(`The config's "${key}" for ${task.codebase} is not the one the plan was made with. Plan again, in another --out.`);
        }
      }
      const codebase = { ...configured, ref: commit };
      const inTurn = arms.map((_, position) => arms[(position + index + repetition) % arms.length]);
      for (const arm of inTurn) {
        if (!existsSync(join(runsDir, `${runId(task, arm, repetition)}.json`))) {
          jobs.push({ task, codebase, arm, repetition });
        }
      }
    }
  }

  const needsServer = jobs.some((job) => job.arm === "lsp");
  if (needsServer) {
    const unfit = unfitServer();
    if (unfit !== null) throw new Error(unfit);
    shared.languageServer = languageServerVersion();
    const built = languageServerBuilt();
    settings.languageServer = built ? `${shared.languageServer}, built ${built}` : shared.languageServer;
  }
  const writeSettings = keepSettings(out, runsDir, shared, arms);
  console.log(`${plural(jobs.length, "session", "sessions")} to run with ${settings.model} in Claude Code`);
  if (jobs.length === 0) return;
  console.log(
    `Each is stopped once it has spent $${settings.maxBudgetUsd}, which makes about $${(jobs.length * settings.maxBudgetUsd).toFixed(0)} if every one gets that far. The isolation check before them is one short session more.`
  );

  assertProcessesVisible();
  if (needsServer) {
    const { ok, report } = await runChecks();
    if (!ok) throw new Error(`The lsp arm needs a language server that starts and answers, and the checks of "cli.mjs doctor" fail:\n${report}`);
    await assertMcpServer({ env: claudeEnvironment(null) });
  }
  settings.agentVersion = await assertIsolated(settings);
  writeSettings(agentName(settings.agentVersion));

  let failure = null;
  const assertSameServer = (consequence) => {
    const now = languageServerVersion();
    if (now !== shared.languageServer) {
      throw new Error(
        `The language server was ${shared.languageServer} when this run began, and is now ${now}. ${consequence} ` +
          `Put this checkout back as it was, or use another --out, and leave the checkout as it is while a run goes on.`
      );
    }
    const unfit = unfitServer();
    if (unfit !== null) throw new Error(unfit);
  };
  const worker = async () => {
    for (let job = jobs.shift(); job && !failure && !isStopped(); job = jobs.shift()) {
      try {
        const lsp = job.arm === "lsp";
        if (lsp) assertSameServer("A session of the lsp arm would run another server than its record names.");
        const record = await executeRun({
          ...job,
          options: settings,
          afterSession: lsp ? () => assertSameServer("The session of the lsp arm that ran meanwhile may have run another one, and nothing was recorded for it.") : undefined,
        });
        writeJson(join(runsDir, `${record.id}.json`), record);
        const cost = record.costUsd === null ? "" : `  $${record.costUsd.toFixed(2)}`;
        console.log(`${record.task}  ${record.arm}  #${record.repetition}  ${record.outcome}  ${Math.round(record.wallMs / 1000)}s${cost}`);
      } catch (error) {
        failure ??= error;
      }
    }
  };
  await Promise.all(Array.from({ length: concurrency }, worker));
  if (isStopped()) throw new Interrupted();
  if (failure) throw failure;
}

function report(options) {
  const out = resolve(required(options, "out"));
  const runsDir = join(out, "runs");
  const records = readRecords(runsDir);
  if (records.length === 0) throw new Error(`No run records in ${runsDir}. Run the run command first.`);
  const settingsPath = join(out, "run.json");
  const settings = existsSync(settingsPath) ? readJson(settingsPath) : null;
  const summary = summarize(readPlan(out), records, settings?.arms);
  writeJson(join(out, "summary.json"), summary);
  writeText(join(out, "report.html"), renderHtml(summary));
  if (summary.unpaired > 0) {
    const left = plural(summary.unpaired, "session is", "sessions are");
    console.log(`${left} left out of the report: the other arm has not done the same round of the same task yet`);
  }
  console.log(formatSummary(summary));
  console.log(`\nWrote ${join(out, "summary.json")} and ${join(out, "report.html")}`);
}

const COMMANDS = {
  plan: { run: plan, options: ["out", "config", "min-files", "levels"], interrupted: "No plan was written." },
  run: {
    run,
    options: ["out", "config", "model", "effort", "arms", "repeat", "concurrency", "only", "levels", "max-budget-usd", "timeout-min", "agent"],
    interrupted: "Finished sessions keep their records, and the same command picks up from there.",
  },
  report: { run: report, options: ["out"], interrupted: "" },
  entries: { run: entries, options: ["out", "config"], interrupted: "" },
};

async function main([command, ...rest]) {
  if (command === undefined || command === "--help" || command === "-h") {
    console.log(USAGE);
    return;
  }
  if (!COMMANDS[command]) throw new UsageError(`Unknown command "${command}"`);
  const place = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"].find((name) => process.env[name] !== undefined);
  if (place && command !== "report") {
    throw new Error(`${place} is set, so git would work in the repository it names and not in the codebases of the config. Unset it and run again.`);
  }
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(signal, stopAll);
  }
  process.on("uncaughtException", (error) => {
    try {
      writeSync(2, `${error?.message ?? error}\n`);
    } catch {
      // Ignore broken stderr
    }
    process.exitCode = 1;
    stopAll();
  });
  await COMMANDS[command].run(parseOptions(rest, COMMANDS[command].options));
}

main(process.argv.slice(2)).catch((error) => {
  if (error instanceof UsageError) {
    console.error(`${error.message}\n\n${USAGE}`);
    process.exitCode = 2;
  } else if (error instanceof Interrupted) {
    console.error(`Interrupted. Whatever was running has been ended. ${COMMANDS[process.argv[2]].interrupted}`.trim());
    process.exitCode = 130;
  } else {
    console.error(error.message);
    process.exitCode = 1;
  }
});
