/**
 * The sessions of the clients of the HTTP server
 */

import { finished } from "stream";

// How long a session is remembered while its client has no request open
export const SESSION_IDLE_MS = 30 * 60 * 1000;

// How often an open response gives a sign of life. A client takes a stream that has been silent for long
// as dead: Claude Code does after five minutes, connects anew after the third time, and fails the call
// that it makes at that moment.
export const KEEP_ALIVE_MS = 60 * 1000;

/**
 * The transport of each session, by the session's id. A client that exits or connects anew seldom
 * ends its session, and each one holds a server with the definitions of its tools. So a session is
 * closed once its client has had no request open for SESSION_IDLE_MS. A client that listens for
 * messages keeps a request open for as long as it lives, and keeps its session.
 */
export class Sessions {
  #sessions = new Map(); // session id -> { transport, open, timer }

  add(id, transport) {
    this.#sessions.set(id, { transport, open: 0, timer: null });
  }

  transport(id) {
    return this.#sessions.get(id)?.transport;
  }

  delete(id) {
    clearTimeout(this.#sessions.get(id)?.timer);
    this.#sessions.delete(id);
  }

  // Count a request as open until its response has ended or its client is gone. A response that is
  // still open after a while is a stream of events, and a comment in it says nothing to the client.
  hold(id, response) {
    const session = this.#sessions.get(id);
    session.open += 1;
    clearTimeout(session.timer);
    const keepAlive = setInterval(() => {
      if (!response.writableEnded) response.write(": keep-alive\n\n");
    }, KEEP_ALIVE_MS);
    finished(response, () => {
      clearInterval(keepAlive);
      session.open -= 1;
      if (session.open > 0 || this.#sessions.get(id) !== session) return;
      session.timer = setTimeout(() => session.transport.close(), SESSION_IDLE_MS);
      session.timer.unref();
    });
  }
}
