/**
 * Calls that the harness gives up before they have ended, because the user stopped the agent or the
 * harness has waited long enough. Such a call can still be waiting for its turn, for a compiler or for
 * the language server. The agent goes on without it, so it must not change a file later.
 */

import { AsyncLocalStorage } from "async_hooks";
import { ToolError } from "./errors.mjs";

// The AbortSignal of the call that the running code works for
const signalOfCall = new AsyncLocalStorage();

// Run `work` for the call that `signal` cancels. A call without a signal is never cancelled.
export function workFor(signal, work) {
  return signalOfCall.run(signal, work);
}

// Throw when the call that the running code works for has been cancelled. Every wait that is
// followed by the start of a program or by a change to a file ends in this.
export function assertNotCancelled() {
  if (signalOfCall.getStore()?.aborted) {
    throw new ToolError("The call was cancelled, so no file was changed.");
  }
}
