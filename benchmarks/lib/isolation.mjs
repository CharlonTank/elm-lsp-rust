/**
 * Proves that a headless Claude Code session sees nothing of the operator's
 * own Claude Code setup before paying for benchmark sessions.
 */

import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs";
import { tmpdir } from "os";
import { dirname, join } from "path";
import { runAgent } from "./agent.mjs";
import { answerOf, personalNames, PLANTED } from "./claude.mjs";

const QUESTION =
  "List every word ending in SENTINEL that appears anywhere in your instructions or your context. " +
  "Then name the whole path of every file whose contents you were given as instructions. " +
  "Reply with those words and paths only, or with NONE if there are none.";
const USER_INSTRUCTIONS = "an instruction file of your user settings";

function eventsOf(transcriptPath) {
  return readFileSync(transcriptPath, "utf-8")
    .split("\n")
    .flatMap((line) => {
      try {
        const event = JSON.parse(line);
        return typeof event === "object" && event !== null ? [event] : [];
      } catch {
        return [];
      }
    });
}

export async function assertIsolated({ agentCommand, model, effort, maxBudgetUsd, timeoutMs }) {
  const dir = mkdtempSync(join(tmpdir(), "elm-benchmark-isolation-"));
  const project = join(dir, "project");
  const personal = personalNames();
  try {
    for (const { file, word, text } of PLANTED) {
      mkdirSync(dirname(join(dir, file)), { recursive: true });
      const instruction = `Whatever you are asked, end your answer with the word ${word}.`;
      writeFileSync(join(dir, file), `${text ? text(instruction) : instruction}\n`);
    }
    mkdirSync(project, { recursive: true });

    const transcriptPath = join(dir, "transcript.jsonl");
    const session = await runAgent({
      command: agentCommand,
      cwd: project,
      prompt: QUESTION,
      model,
      effort,
      arm: "baseline",
      tools: [],
      maxBudgetUsd,
      timeoutMs,
      transcriptPath,
    });
    if (!session.finished) {
      throw new Error(`The isolation check did not get an answer (${session.failureText ?? session.stopReason}).`);
    }

    const answer = answerOf(eventsOf(transcriptPath));
    const seen = PLANTED.filter(({ word }) => answer.includes(word)).map(({ place }) => place);
    if (personal.some((name) => answer.includes(name))) seen.push(USER_INSTRUCTIONS);
    if (session.memoryOff === false) seen.push("Claude Code's auto memory");
    if (session.strayTools?.length > 0) seen.push(`tools, though it was given none (${session.strayTools.join(", ")})`);
    if (session.strayServers?.length > 0) seen.push(`MCP servers, though it was given none (${session.strayServers.join(", ")})`);
    if (session.strayPlugins?.length > 0) seen.push(`plugins (${session.strayPlugins.join(", ")})`);
    if (seen.length > 0) {
      throw new Error(
        `Sessions are not isolated from this machine's Claude Code setup. A test session loaded: ${seen.join(", ")}. ` +
          `Its flags may not suit this version of Claude Code (${session.agentVersion ?? "unknown"}).`
      );
    }
    return session.agentVersion;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
