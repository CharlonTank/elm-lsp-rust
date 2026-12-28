/**
 * What somebody else writes while a call computes its change. The edits of the language server are for the
 * texts that it has read, so the call starts over where one of those files is another by then.
 * Run with: node --test tests/*.test.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync, writeFileSync } from "fs";
import { join } from "path";
import { ToolError } from "../mcp-wrapper/errors.mjs";
import { ensureClient, stopClients } from "../mcp-wrapper/lsp-client.mjs";
import { runInTurn, tools } from "../mcp-wrapper/tools.mjs";
import { copyFixture, elmMake } from "./support.mjs";

const toolNamed = (name) => tools.find((tool) => tool.name === name);
const RENAME = ["elm_rename_function", "elm.renameFunction", { line: 5, character: 0, old_name: "formatName", newName: "shout" }];
const MOVE = ["elm_move_function", "elm.planMoveFunction", { line: 5, function_name: "formatName" }];

// A project in which somebody writes code between a function and its last use each time that the server has
// answered a command, up to so many times
async function busyProject(t, command, times) {
  t.after(stopClients);
  const project = copyFixture(t);
  const utils = join(project, "src/Utils.elm");
  const client = await ensureClient(project);
  const execute = client.executeCommand.bind(client);
  let count = 0;
  t.mock.method(client, "executeCommand", async (name, ...rest) => {
    const answer = await execute(name, ...rest);
    if (name === command && count < times) {
      count++;
      writeFileSync(utils, readFileSync(utils, "utf-8").replace("greet : ", `late${count} : Int\nlate${count} =\n    ${count}\n\n\ngreet : `));
    }
    return answer;
  });
  const run = (tool, args) => runInTurn(tool, { file_path: utils, target_module: join(project, "src/Types.elm"), ...args });
  return { project, utils, run };
}

for (const [name, command, args] of [RENAME, MOVE]) {
  test(`${name} starts over where a file is another by the time it is to be changed`, async (t) => {
    const { project, utils, run } = await busyProject(t, command, 2);
    await run(toolNamed(name), args);
    const text = readFileSync(utils, "utf-8");
    assert.match(text, /\nlate1 : Int\nlate1 =\n {4}1\n\n\nlate2 : Int\nlate2 =\n {4}2\n/);
    assert.doesNotMatch(text, /^formatName/m);
    assert.equal(elmMake(project, "src/Main.elm").status, 0);
  });

  test(`${name} changes nothing where that goes on`, async (t) => {
    const { utils, run } = await busyProject(t, command, Infinity);
    const said = (error) => error instanceof ToolError && /^No file was changed: somebody else wrote .*Utils\.elm in the meantime\. Repeat the call\.$/.test(error.message);
    await assert.rejects(run(toolNamed(name), args), said);
    assert.match(readFileSync(utils, "utf-8"), /^formatName : /m);
  });
}
