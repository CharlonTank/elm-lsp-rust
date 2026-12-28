/**
 * The runs of the Elm compiler that calls ask for
 */

import { freemem } from "os";
import { assertNotCancelled } from "./cancellation.mjs";
import { ToolError } from "./errors.mjs";

const GIGABYTE = 1024 ** 3;

// How long the next build waits for a compiler that goes on after its call has been answered. One that
// hangs must not keep the other projects from building.
const LONGEST_WAIT_MS = 5 * 60_000;

// The memory that has to be available for a build to start, in gigabytes
let memoryNeeded = 0;

// Settles when the compiler that was started last has ended
let lastBuild = Promise.resolve();

export function needMemoryToBuild(gigabytes) {
  memoryNeeded = gigabytes;
}

function checkMemory() {
  const available = freemem() / GIGABYTE;
  if (available >= memoryNeeded) return;
  throw new ToolError(
    `Not compiled: this machine has ${available.toFixed(1)} GB of memory available, and the server starts the compiler from ${memoryNeeded} GB on. ` +
      "This says nothing about the code. Repeat the call later."
  );
}

/**
 * Start a build once the one before it has ended, whichever project that one is for. The compiler of a
 * large application takes gigabytes of memory, and the agents that share a server call it together.
 * `start` returns the answer of the build, and `ended`, which settles when its compiler has ended. That
 * can be long after the answer, when the answer is that it took too long.
 */
export function buildInTurn(start) {
  const build = lastBuild.then(() => {
    assertNotCancelled();
    checkMemory();
    return start();
  });
  lastBuild = build.then(
    ({ ended }) => Promise.race([ended, new Promise((resolve) => setTimeout(resolve, LONGEST_WAIT_MS).unref())]),
    () => {}
  );
  return build.then(({ answer }) => answer);
}
