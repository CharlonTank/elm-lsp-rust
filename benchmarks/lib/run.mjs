/**
 * One run: a fresh worktree, one Claude Code session on one task, and the verdict.
 */

import { rmSync, writeFileSync } from "fs";
import { join } from "path";
import { runAgent } from "./agent.mjs";
import { agentName, resumesAt, TOO_MUCH } from "./claude.mjs";
import { scanProject } from "./elm-source.mjs";
import { Interrupted, isStopped } from "./process.mjs";
import { problem } from "./problems.mjs";
import {
  changedFiles,
  closeCheckout,
  committedFiles,
  filesOutside,
  isOnItsCommit,
  openCheckout,
  originalsOf,
  patchOf,
  realRootOf,
  realTopOf,
  runCheck,
  stateOf,
} from "./sandbox.mjs";
import { unmetProblems } from "./tasks.mjs";

function outcomeOf(arm, agent, compiles, problems) {
  if (arm === "lsp" && agent.lspStatus === "failed") return "server-failed";
  if (!agent.finished || agent.timedOut) return "agent-failed";
  if (!compiles) return "does-not-compile";
  return problems.length === 0 ? "passed" : "wrong-result";
}

function failureOf(agent) {
  if (agent.timedOut) return "time-limit";
  return /budget/.test(agent.stopReason) ? "budget-limit" : "error";
}

const lostTheApi = (agent) => agent.endedOnApiError && agent.apiErrorStatus !== 413 && !TOO_MUCH.test(agent.failureText ?? "");

function lastWords(agent) {
  if (agent.failureText !== null) return agent.failureText;
  if (agent.apiErrorStatus !== null) return `API error ${agent.apiErrorStatus}`;
  return agent.endedOnApiError ? "no answer from the API" : agent.stopReason;
}

export const runId = (task, arm, repetition) => `${task.id.replaceAll("/", "--")}--${arm}--${repetition}`;

function wrongSetup(arm, agent, version, ended = false) {
  if (agent.memoryOff === false) return "it loaded Claude Code's auto memory, which every session on this repository shares";
  if (version !== undefined && agent.memoryOff !== null && agent.agentVersion !== version) {
    return `it ran in ${agentName(agent.agentVersion)}, and this run began with ${agentName(version)}`;
  }
  if (arm !== "lsp" && agent.lspStatus !== null && agent.lspStatus !== "absent") return "it had the language server";
  if (agent.strayTools?.length > 0) return `it had tools that its arm is not given: ${agent.strayTools.join(", ")}`;
  if (agent.strayServers?.length > 0) return `it had MCP servers that its arm is not given: ${agent.strayServers.join(", ")}`;
  if (agent.strayPlugins?.length > 0) return `it loaded plugins of this machine's setup: ${agent.strayPlugins.join(", ")}`;
  if (arm === "lsp" && agent.lspStatus === "absent") return "it was not given the language server";
  if (arm === "lsp" && agent.lspStatus === "connected" && agent.lspTools === 0) return "its language server was connected and handed it no tool";
  if (arm === "lsp" && agent.lspStatus !== null && !["connected", "failed"].includes(agent.lspStatus)) {
    return `its language server was "${agent.lspStatus}" when it began`;
  }
  if (ended && agent.strayTools === null && agent.replies > 0) {
    return "Claude Code did not say what it gave the session, so whether it had the tools of its arm and nothing else cannot be told";
  }
  return null;
}

const asRecorded = (found) => ({ problems: found.map(({ text }) => text), problemKinds: found.map(({ kind }) => kind) });

export async function judge(worktree, codebase, task, before) {
  const known = { compiles: false, patch: "", unmet: [], checkMs: null };
  try {
    const changed = await changedFiles(worktree, codebase, before);
    const checking = Date.now();
    const after = await runCheck(worktree, codebase);
    known.checkMs = Date.now() - checking;
    known.compiles = after.ok;
    const left = {
      changed,
      patch: (known.patch = await patchOf(worktree, changed)),
      patchRoot: realTopOf(worktree),
      originals: await originalsOf(worktree, changed, before),
      committed: await committedFiles(worktree),
    };
    const unmet = unmetProblems(realRootOf(worktree), task.expect, left);
    const found = [
      ...(after.ok ? [] : [{ text: after.problem, kind: after.kind }]),
      ...unmet,
      ...((await isOnItsCommit(worktree)) ? [] : [problem("commit")]),
    ];
    const counted = changed.filter((file) => left.committed.has(file) || file.endsWith(".elm"));
    return { compiles: after.ok, ...asRecorded(found), unmet: unmet.map(({ expectation }) => expectation), checkMs: known.checkMs, changedFiles: counted.length, patch: left.patch };
  } catch (error) {
    if (isStopped()) throw new Interrupted();
    return { ...known, ...asRecorded([problem("not-judged", { error: error.message.split("\n")[0] })]), changedFiles: null };
  }
}

export async function executeRun({ task, codebase, arm, repetition, options, afterSession = () => {} }) {
  const id = runId(task, arm, repetition);
  const transcriptPath = join(options.runsDir, `${id}.jsonl`);
  const patchPath = join(options.runsDir, `${id}.patch`);
  const slot = join(options.workDir, id);
  const worktree = await openCheckout(codebase, slot);
  try {
    const start = await runCheck(worktree, codebase);
    if (!start.ok) {
      throw new Error(`${codebase.label}: before the agent starts, ${start.problem}`);
    }
    const before = await stateOf(worktree, codebase);
    const sources = scanProject(worktree.elmRoot).map((source) => source.file);
    if (filesOutside(worktree, sources).length > 0) {
      throw new Error(`${codebase.label}: source files lie outside the Elm project root, behind a link that leads out of it or in a source directory that elm.json lists there. Plan again.`);
    }

    const agent = await runAgent({
      command: options.agentCommand,
      cwd: worktree.elmRoot,
      prompt: task.prompt,
      model: options.model,
      effort: options.effort,
      arm,
      maxBudgetUsd: options.maxBudgetUsd,
      timeoutMs: options.timeoutMs,
      transcriptPath,
      stopIf: (session) => wrongSetup(arm, session, options.agentVersion) !== null,
    });
    afterSession();
    const setup = wrongSetup(arm, agent, options.agentVersion, true);
    if (setup) {
      throw new Error(`${id}: the session was not set up as its arm requires: ${setup}`);
    }
    const waitedOut = agent.timedOut && agent.waitingForApi;
    if (waitedOut || (!agent.finished && (agent.replies === 0 || lostTheApi(agent)))) {
      const how =
        agent.replies === 0
          ? "ended before the model answered once"
          : waitedOut
            ? "was still waiting for the API when its time was up"
            : "lost the API in the middle of its work";
      const resumes = resumesAt(agent.failureText);
      const later = resumes ? ` Claude Code said that it can go on ${resumes}, and the same command goes on from here.` : "";
      throw new Error(`${id}: the session ${how} (${lastWords(agent)}). Nothing was recorded for it.${later}`);
    }

    const { compiles, problems, problemKinds, changedFiles: changedCount, patch } = await judge(worktree, codebase, task, before);
    if (isStopped()) throw new Interrupted();
    writeFileSync(patchPath, patch);
    const outcome = outcomeOf(arm, agent, compiles, problems);
    return {
      id,
      task: task.id,
      codebase: task.codebase,
      commit: worktree.commit,
      type: task.type,
      level: task.level,
      files: task.files,
      arm,
      repetition,
      harness: "claude-code",
      model: options.model,
      effort: options.effort ?? null,
      languageServer: options.languageServer,
      concurrency: options.concurrency,
      outcome,
      failure: outcome === "agent-failed" ? failureOf(agent) : null,
      problems,
      problemKinds,
      changedFiles: changedCount,
      ...agent,
    };
  } catch (error) {
    for (const path of [transcriptPath, patchPath]) rmSync(path, { force: true });
    throw error;
  } finally {
    try {
      await closeCheckout(codebase, slot);
    } catch (error) {
      console.error(`Could not remove ${worktree.dir}: ${error.message}`);
    }
  }
}
