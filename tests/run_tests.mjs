#!/usr/bin/env node
/**
 * Refactorings of the projects in tests/fixture and tests/fixture-fields,
 * called as a harness calls them and checked with the Elm compiler.
 * Run with: node tests/run_tests.mjs
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import { spawnSync } from "child_process";
import { readdirSync, readFileSync, writeFileSync } from "fs";
import { join } from "path";
import { callTool, connect, copyFixture, REPO } from "./support.mjs";

/**
 * Call a tool on a file of a fresh copy of a project, and give its answer,
 * the text of each file before and after, and a check that the project
 * compiles with that file.
 */
async function callOnCopy(t, fixture, tool, file, args, before) {
  const project = copyFixture(t, "project", fixture);
  if (before) before(project);
  const client = await connect(t, { cwd: project });
  const { text } = await callTool(client, tool, { file_path: join(project, "src", file), ...args });
  return {
    answer: text,
    read: (path) => readFileSync(join(project, "src", path), "utf-8"),
    original: (path) => readFileSync(join(REPO, "tests", fixture, "src", path), "utf-8"),
    assertCompiles() {
      const files = [...new Set(["src/Main.elm", `src/${file}`])];
      const { status, stderr } = spawnSync("elm", ["make", ...files, "--output=/dev/null"], { cwd: project, encoding: "utf-8" });
      assert.equal(status, 0, stderr);
    },
  };
}

const onFields = (t, fixture, tool, file, args) => callOnCopy(t, `fixture-fields/${fixture}`, tool, file, args);

const renameField = (t, fixture, file, line, character, old_name, newName) =>
  onFields(t, fixture, "elm_rename_field", file, { line, character, old_name, newName });

function assertContains(text, substring) {
  assert.ok(text.includes(substring), `expected to contain "${substring}", got "${text}"`);
}

test("rename field: an access and an update, and not the field of another alias", async (t) => {
  const result = await callOnCopy(t, "fixture", "elm_rename_field", "FieldRename.elm", { line: 4, character: 6, old_name: "name", newName: "userName" });
  const text = result.read("FieldRename.elm");
  for (const use of ["{ userName : String\n    , email", "person.userName", "{ person | userName = newName }", "visitor.name"]) {
    assertContains(text, use);
  }
  result.assertCompiles();
});

// No annotation names the type of these records
test("rename field: uses in chained access, case, let, lambda, accessor and lambda pattern", async (t) => {
  const result = await renameField(t, "unannotated-uses", "Account.elm", 4, 6, "title", "heading");
  assertContains(result.answer, "2 files (10 total edits)");
  for (const use of ["login.account.heading", "List.map .heading accounts", "\\{ heading } -> heading", '{ heading = "Savings"']) {
    assertContains(result.read("Main.elm"), use);
  }
  result.assertCompiles();
});

test("rename field: an alias of the same name elsewhere changes nothing, on every call", async (t) => {
  // The answer once depended on the order of a hash map, which differs from one call to the next
  for (let attempt = 0; attempt < 5; attempt++) {
    const result = await renameField(t, "namesake-alias", "Item.elm", 4, 6, "title", "heading");
    assertContains(result.answer, "2 files (5 total edits)");
    result.assertCompiles();
  }
});

test("rename field: a record update of another record in a case branch stays", async (t) => {
  const result = await renameField(t, "other-record-in-lambda", "Tile.elm", 4, 6, "title", "heading");
  assertContains(result.answer, "2 files (3 total edits)");
  assert.equal(result.read("Draft.elm"), result.original("Draft.elm"));
  result.assertCompiles();
});

test("rename field: a record pattern on a record type without an alias stays", async (t) => {
  const result = await renameField(t, "inline-record-pattern", "Notice.elm", 5, 6, "action", "verb");
  assertContains(result.answer, "2 files (3 total edits)");
  assertContains(result.read("Notice.elm"), "fromPayload { title, action } =");
  result.assertCompiles();
});

test("rename field: records of two aliases that meet in one function are refused, and nothing changes", async (t) => {
  const result = await renameField(t, "shared-record", "Tile.elm", 4, 6, "title", "heading");
  assertContains(result.answer, "not possible");
  assertContains(result.answer, "Draft.Draft");
  for (const file of ["Tile.elm", "Draft.elm", "Main.elm"]) {
    assert.equal(result.read(file), result.original(file));
  }
});

test("references: a field's uses are the places its rename changes, for its record alone", async (t) => {
  const references = async (fixture, file, line, character) => (await onFields(t, fixture, "elm_references", file, { line, character })).answer;
  // The rename above changes ten places
  assertContains(await references("unannotated-uses", "Account.elm", 4, 6), "Found 10 references");
  // From the accessor in Main.elm, line 34 in the editor
  assertContains(await references("unannotated-uses", "Main.elm", 33, 14), "Found 10 references");
  // Another alias's field of the same name is no reference, two records that values pass through are
  assertContains(await references("remove-field", "Other.elm", 4, 6), "Found 5 references");
  assertContains(await references("shared-record", "Tile.elm", 4, 6), "Draft.elm");
});

test("remove field: the first field of an alias, and the only one of an update", async (t) => {
  const result = await callOnCopy(t, "fixture", "elm_remove_field", "FieldRename.elm", { line: 4, character: 6, field_name: "name" });
  const text = result.read("FieldRename.elm");
  for (const left of ["type alias Person =\n    { email : String\n    }", "Debug.todo", "updatePerson person newName =\n    person\n"]) {
    assertContains(text, left);
  }
  result.assertCompiles();
});

// Written on one line and one per line
test("remove field: every shape of use, the other alias's field stays, and it compiles", async (t) => {
  const result = await onFields(t, "remove-field", "elm_remove_field", "Account.elm", { line: 4, character: 6, field_name: "title" });
  assertContains(result.answer, "Successfully");
  for (const removed of [
    "twoFields { owner } =",
    "List.map (\\_ -> (Debug.todo",
    "List.map (\\_ -> Debug.todo",
    "retitled account =\n    account\n",
    "{ account | rank = 1 }",
    "titleOf : a -> String",
    "inline : { owner : String, rank : Int } -> Account",
    "{ owner = \"Ada\"\n    , rank = 2",
    "other.title ++ Other.describe { title = \"o\", size = 1 }",
    "otherTitle { title = \"\", size = 0 }",
  ]) {
    assertContains(result.read("Main.elm"), removed);
  }
  assert.equal(result.read("Other.elm"), result.original("Other.elm"));
  assertContains(result.read("Account.elm"), "{ owner = \"\", rank = 0 }");
  result.assertCompiles();
});

test("remove field: constructor call loses the removed field's argument and compiles", async (t) => {
  const result = await onFields(t, "remove-field-constructor", "elm_remove_field", "Account.elm", { line: 4, character: 6, field_name: "title" });
  assertContains(result.answer, "Successfully");
  assertContains(result.answer, "1 use(s) of the Account constructor");
  assertContains(result.read("Main.elm"), 'Account.Account "Ada"');
  result.assertCompiles();
});

test("remove field: records that meet and a type variable left unused are refused, and nothing changes", async (t) => {
  for (const [fixture, file, line, field_name, reason] of [
    ["shared-record", "Tile.elm", 4, "title", "Draft.Draft"],
    ["remove-field-type-variable", "Form.elm", 7, "note", "the type variable `extra`"],
  ]) {
    const result = await onFields(t, fixture, "elm_remove_field", file, { line, character: 6, field_name });
    assertContains(result.answer, "not possible");
    assertContains(result.answer, reason);
    for (const path of readdirSync(join(REPO, "tests/fixture-fields", fixture, "src"))) {
      assert.equal(result.read(path), result.original(path));
    }
  }
  // Another field that uses the variable keeps it in use, and so does the base of an extensible record
  for (const [line, character, field_name] of [[5, 6, "result"], [19, 10, "label"]]) {
    const kept = await onFields(t, "remove-field-type-variable", "elm_remove_field", "Form.elm", { line, character, field_name });
    assertContains(kept.answer, "Successfully");
    kept.assertCompiles();
  }
});

const onVariants = (t, tool, args) => callOnCopy(t, "fixture", tool, "TestRemoveVariant.elm", args);

// Each with its line in the editor, what the answer says and what the file holds no more
for (const [what, variant_name, line, said, gone, left = ""] of [
  ["without a use", "Unused", 19, "Removed", /\| Unused/],
  ["that is a value somewhere, which becomes Debug.todo", "Blue", 18, "Debug.todo", /\| Blue/, 'Debug.todo "FIXME: Variant Removal: Blue"'],
  ["with its branch", "Red", 16, "pattern", /[=|] Red|^\s+Red\s*->/m],
  ["with an argument and its four branches", "TextMsg", 28, "Removed", /[=|] TextMsg|^\s+TextMsg\s/m],
  ["with the wildcard that covered nothing else", "Off", 97, "Removed", /\| Off|case toggle of[^]*_ ->/],
]) {
  test(`remove variant: one ${what}`, async (t) => {
    const result = await onVariants(t, "elm_remove_variant", { line: line - 1, character: 6, variant_name });
    assert.match(result.original("TestRemoveVariant.elm"), gone);
    assertContains(result.answer, "Successfully");
    assertContains(result.answer, said);
    assert.doesNotMatch(result.read("TestRemoveVariant.elm"), gone);
    assertContains(result.read("TestRemoveVariant.elm"), left);
    result.assertCompiles();
  });
}

test("prepare remove variant: the uses, and the only variant of a type, which stays", async (t) => {
  const prepare = async (line) => (await onVariants(t, "elm_prepare_remove_variant", { line: line - 1, character: 6 })).answer;
  assert.match(await prepare(19), /^Variant: Unused \(4\/4 in type Color\)\nOther variants: \[Red, Green, Blue\]\nUsages: 0\nCan remove: Yes\n/);
  assertContains(await prepare(18), "Constructor usages (replaced with Debug.todo): 1\n");
  assertContains(await prepare(34), "Can remove: No (only variant)");
  const refused = await onVariants(t, "elm_remove_variant", { line: 33, character: 6, variant_name: "OnlyOne" });
  assertContains(refused.answer, "Reason: No file was changed. Cannot remove the only variant from a type\n\nOther variants");
});

test("add variant: to a type without a case, and to one whose cases get a branch", async (t) => {
  const prepared = await onVariants(t, "elm_prepare_add_variant", { type_name: "Status", new_variant_name: "Pending" });
  assertContains(prepared.answer, "Type: Status\nNew variant: Pending\nExisting variants: [Active, Inactive]\n");

  const pending = await onVariants(t, "elm_add_variant", { type_name: "Status", new_variant_name: "Pending" });
  assertContains(pending.read("TestRemoveVariant.elm"), "| Inactive\n    | Pending\n");
  pending.assertCompiles();

  const error = await onVariants(t, "elm_add_variant", { type_name: "Message", new_variant_name: "ErrorMsg" });
  assertContains(error.read("TestRemoveVariant.elm"), "| SystemMsg\n    | ErrorMsg\n");
  assert.equal(error.read("TestRemoveVariant.elm").split('Debug.todo "Handle ErrorMsg"').length, 3);
  error.assertCompiles();
});

test("code actions: the list, one that is applied, and one that is not on it", async (t) => {
  // Remove `formatName` from Main.elm's import so it is genuinely missing, then request actions on its call
  const missingFormatName = (project) => {
    const main = join(project, "src", "Main.elm");
    writeFileSync(main, readFileSync(main, "utf-8").replace("import Utils exposing (formatName, greet)", "import Utils exposing (greet)"));
  };
  const here = { start_line: 50, start_char: 36, end_line: 50, end_char: 36 };
  const listed = await callOnCopy(t, "fixture", "elm_code_actions", "Main.elm", here, missingFormatName);
  assertContains(listed.answer, "Available code actions:\n- Import formatName from Utils");

  const applied = await callOnCopy(t, "fixture", "elm_apply_code_action", "Main.elm", { ...here, action_title: "Import formatName from Utils" }, missingFormatName);
  assertContains(applied.answer, 'Applied "Import formatName from Utils":\n');
  assertContains(applied.read("Main.elm"), "import Utils exposing (greet, formatName)\n");
  applied.assertCompiles();

  const unknown = await callOnCopy(t, "fixture", "elm_apply_code_action", "Main.elm", { ...here, action_title: "Nothing" }, missingFormatName);
  assertContains(unknown.answer, 'Action "Nothing" not found. Available: Import formatName from Utils');
});
