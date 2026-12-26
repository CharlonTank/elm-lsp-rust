/**
 * The variant removal task of the benchmark: which variants it takes, the
 * removal as the plan makes it, and the verdict on what a session leaves.
 * Nothing here runs a compiler. The plan builds the removal and a rename of
 * the target before it takes one, and the compiler's part in that is in
 * benchmark.test.mjs.
 */

import assert from "node:assert/strict";
import { test } from "node:test";
import { removedFrom, withoutTodoMessages } from "../benchmarks/lib/remove.mjs";
import { judging, project, taskType } from "./benchmark-support.mjs";

const lines = (...each) => `${each.join("\n")}\n`;

const SIGNAL = lines(
  "module Signal exposing (Light(..), describe, next)",
  "",
  "import Words exposing (shout)",
  "",
  "",
  "type Light",
  "    = Walk Int String",
  "    | Wait",
  "    | Halt",
  "",
  "",
  "describe : Light -> String",
  "describe light =",
  "    case light of",
  "        Walk speed _ ->",
  "            String.fromInt speed",
  "",
  "        Wait ->",
  '            shout "wait"',
  "",
  "        Halt ->",
  '            "halt"',
  "",
  "",
  "next : Light -> Light",
  "next light =",
  "    case ( light, 1 ) of",
  "        ( Walk _ _, _ ) ->",
  "            Wait",
  "",
  "        ( Wait, _ ) ->",
  "            Walk 1",
  '                "a"',
  "",
  "        ( Halt, _ ) ->",
  '            Walk 2 <| "b"'
);

const HOME = lines(
  "module Page.Home exposing (view)",
  "",
  "import Signal as S exposing (Light(..))",
  "",
  "",
  "view : Maybe S.Light -> List String",
  "view light =",
  "    case light of",
  "        Just (S.Walk _ label) ->",
  "            [ label ]",
  "",
  "        Just Wait ->",
  '            List.map S.describe [ Wait, S.Halt, S.Walk 3 "c" ]',
  "",
  "        _ ->",
  '            List.map S.describe (List.map Walk [ 1 ] |> List.map (\\make -> make "d"))'
);

const LIGHTS = {
  "src/Signal.elm": SIGNAL,
  "src/Page/Home.elm": HOME,
  "src/Words.elm": lines("module Words exposing (shout)", "", "", "shout : String -> String", "shout =", "    String.toUpper"),
  // A type of its own with a variant of the same name, and one with a variant that every module has
  "src/Door.elm": lines("module Door exposing (Door(..), Answer(..))", "", "", "type Door", "    = Open", "    | Halt", "", "", "type Answer", "    = Nothing", "    | Maybe"),
};

test("a variant is removed where its name tells it apart, from a type that keeps another variant", () => {
  const candidates = taskType("remove-variant").candidates(project(LIGHTS));
  // Halt is on two types, and Nothing is a variant that every module has
  assert.deepEqual(
    candidates.map(({ key, size, users }) => [key, size, users]),
    [
      ["src/Signal.elm:Light.Walk", 2, ["src/Signal.elm", "src/Page/Home.elm"]],
      ["src/Signal.elm:Light.Wait", 2, ["src/Signal.elm", "src/Page/Home.elm"]],
      ["src/Door.elm:Door.Open", 1, ["src/Door.elm"]],
      ["src/Door.elm:Answer.Maybe", 1, ["src/Door.elm"]],
    ]
  );
  const walk = candidates.find((candidate) => candidate.variant === "Walk");
  const { prompt, expect } = taskType("remove-variant").build(walk, "elm make src/Main.elm");
  assert.equal(
    prompt.split("\n\n")[0],
    "Remove the variant `Walk` from the custom type `Light` in `src/Signal.elm`. " +
      "Remove every branch of a `case` whose pattern names `Walk`, also where it stands inside a tuple or inside the pattern of another variant, as in `( Walk, _ )` or `Just Walk`, since such a branch can no longer match. " +
      "A `case` that is left with one branch stays a `case`. " +
      "Replace every other use of `Walk`, also one written with a qualifier, with `Debug.todo` and a string literal of your choice for its message. " +
      "Where arguments follow `Walk` directly, as in `Walk a b`, the whole application with its arguments is replaced. " +
      "Elsewhere, as in `List.map Walk items` or `Walk <| a`, only the name is. " +
      "Leave every other function, variable and import as it is, also one that the removal leaves unused."
  );
  assert.match(prompt, /\n\nChange nothing else\. The project compiles with `elm make src\/Main\.elm`/);
  assert.deepEqual(
    expect.map((expectation) => expectation.kind),
    ["type-lacks-variant", "removes-only", "only-elm-files"]
  );
});

test("the plan removes the branches that match on the variant and replaces each other use of it", () => {
  const removal = { of: "variant", file: "src/Signal.elm", module: "Signal", type: "Light", variant: "Walk", users: ["src/Signal.elm", "src/Page/Home.elm"] };
  const signal = removedFrom(removal, "src/Signal.elm", SIGNAL);
  // The first variant goes with the bar behind it. The application over two lines is replaced whole,
  // and the one before <| up to the operator.
  assert.match(signal, /^type Light\n    = Wait\n    \| Halt\n/m);
  assert.match(signal, /^describe light =\n    case light of\n        Wait ->\n/m);
  assert.match(signal, /^        \( Wait, _ \) ->\n            \(Debug\.todo "Walk was removed"\)\n\n        \( Halt, _ \) ->\n            \(Debug\.todo "Walk was removed"\) <\| "b"\n$/m);
  // The helper of the branch that went stays, and so does the import
  assert.match(signal, /^import Words exposing \(shout\)$/m);
  assert.doesNotMatch(signal, /Walk [_1]|speed/);

  const home = removedFrom(removal, "src/Page/Home.elm", HOME);
  assert.equal(
    home,
    lines(
      "module Page.Home exposing (view)",
      "",
      "import Signal as S exposing (Light(..))",
      "",
      "",
      "view : Maybe S.Light -> List String",
      "view light =",
      "    case light of",
      "        Just Wait ->",
      '            List.map S.describe [ Wait, S.Halt, (Debug.todo "Walk was removed") ]',
      "",
      "        _ ->",
      '            List.map S.describe (List.map (Debug.todo "Walk was removed") [ 1 ] |> List.map (\\make -> make "d"))'
    )
  );

  // A case left with one branch stays a case, and the last variant goes with the bar in front of it
  const halt = removedFrom({ ...removal, variant: "Halt" }, "src/Signal.elm", SIGNAL);
  assert.match(halt, /^type Light\n    = Walk Int String\n    \| Wait\n/m);
  assert.doesNotMatch(halt, /Halt/);

  // The trial's rename reaches every use that the removal reads, also in a pattern and behind a qualifier
  const [renamed, removed] = taskType("remove-variant").trial.edits({ ...removal }, (file) => LIGHTS[file]);
  assert.deepEqual(removed, { "src/Signal.elm": signal, "src/Page/Home.elm": home });
  assert.equal(renamed["src/Page/Home.elm"], HOME.replaceAll("Walk", "WalkRenamed"));
  assert.equal(renamed["src/Signal.elm"], SIGNAL.replaceAll("Walk", "WalkRenamed"));
});

test("the plan reads what follows a use of the variant as Elm does, and leaves the variant alone where it cannot", () => {
  const removal = { of: "variant", file: "src/Signal.elm", module: "Signal", type: "Light", variant: "Walk", users: ["src/Signal.elm"] };
  const ending = (body) => SIGNAL.replace('Walk 2 <| "b"', body);
  // A lambda as the last argument
  assert.equal(removedFrom(removal, "src/Signal.elm", ending('Walk 2 \\x -> "b"')), null);
  // A minus sign with no blank behind it is a negation, and one with blanks around it subtracts
  assert.match(removedFrom(removal, "src/Signal.elm", ending('Walk -2 "b"')), /^            \(Debug\.todo "Walk was removed"\)\n$/m);
  assert.match(removedFrom(removal, "src/Signal.elm", ending('Walk - 2 "b"')), /\(Debug\.todo "Walk was removed"\) - 2 "b"/);
  // A branch on the line of `of`
  assert.equal(removedFrom(removal, "src/Signal.elm", SIGNAL.replace("case light of\n        Walk", "case light of Walk")), null);
  // A file that names no variant of the type is the same afterwards
  assert.equal(removedFrom(removal, "src/Words.elm", LIGHTS["src/Words.elm"]), LIGHTS["src/Words.elm"]);
});

test("a variant's removal is judged by the plan's own, with any message and the brackets free", (t) => {
  const [walk] = taskType("remove-variant").candidates(project(LIGHTS)).filter((candidate) => candidate.variant === "Walk");
  const { expect } = taskType("remove-variant").build(walk, "elm make src/Main.elm");
  const [, removed] = taskType("remove-variant").trial.edits(walk, (file) => LIGHTS[file]);
  const judge = judging(t, LIGHTS, expect);
  assert.deepEqual(judge(removed), []);
  const home = removed["src/Page/Home.elm"];
  // Another message, without brackets where none are needed, with <| and laid out anew
  const free = home.replace('[ Wait, S.Halt, (Debug.todo "Walk was removed") ]', '[ Wait\n              , S.Halt\n              , Debug.todo <| "gone"\n              ]');
  assert.deepEqual(judge({ ...removed, "src/Page/Home.elm": free }), []);
  assert.deepEqual(judge({ ...removed, "src/Page/Home.elm": home.replace('(Debug.todo "Walk was removed") [ 1 ]', '((Debug.todo ("""x"""))) [ 1 ]') }), []);

  // The arguments left behind the Debug.todo, a catch-all in the place of a branch, a helper and an import
  // that the removal leaves unused taken out, and a branch that stays
  const signal = removed["src/Signal.elm"];
  assert.deepEqual(judge({ ...removed, "src/Page/Home.elm": home.replace('(Debug.todo "Walk was removed") ]', '(Debug.todo "Walk was removed") 3 "c" ]') }), [
    'src/Page/Home.elm is not what the removal makes of it: ] became 3',
  ]);
  assert.deepEqual(judge({ ...removed, "src/Page/Home.elm": home.replace("Just Wait ->", "Just _ ->") }), ["src/Page/Home.elm is not what the removal makes of it: Wait became _"]);
  assert.deepEqual(judge({ ...removed, "src/Signal.elm": signal.replace("import Words exposing (shout)\n", "") }), [
    'src/Signal.elm is not what the removal makes of it: the module line and the imports no longer have "import Words exposing (shout)"',
  ]);
  assert.deepEqual(judge({ ...removed, "src/Words.elm": "module Words exposing (shout)\n" }), [
    "src/Words.elm is not what the removal makes of it: shout became the end of the file",
  ]);
  // Every construction replaced, and the branch that matches on the variant left in place
  assert.deepEqual(judge({ ...removed, "src/Page/Home.elm": HOME.replace('S.Walk 3 "c"', 'Debug.todo "x"').replace("List.map Walk", 'List.map (Debug.todo "x")') }), [
    "src/Page/Home.elm is not what the removal makes of it: Wait became (",
  ]);
  // The variant left on its type, and a file that the removal does not touch, changed in a comment only
  assert.deepEqual(judge({ ...removed, "src/Signal.elm": signal.replace("    = Wait", "    = Walk Int String\n    | Wait") }), [
    "Light in src/Signal.elm still has the variant Walk",
    "src/Signal.elm is not what the removal makes of it: Wait became Walk",
  ]);
  assert.deepEqual(judge({ ...removed, "src/Words.elm": LIGHTS["src/Words.elm"].replace("shout =", "-- Walk is gone\nshout =") }), []);
});

test("Debug.todo with a message is one token, in brackets or not, and so is a function that returns one", () => {
  const tokens = (text) => text.match(/"[^"]*"|[\p{L}_][\p{L}0-9_]*|\S/gu);
  assert.deepEqual(withoutTodoMessages(tokens('f (Debug.todo "a") x')), ["f", "Debug.todo", "x"]);
  assert.deepEqual(withoutTodoMessages(tokens('f ((Debug.todo <| ("b"))) x')), ["f", "Debug.todo", "x"]);
  assert.deepEqual(withoutTodoMessages(tokens('List.map (\\_ -> Debug.todo "c") xs')), ["List", ".", "map", "\\ -> Debug.todo", "xs"]);
  // Without a literal for its message it stays as it is
  assert.deepEqual(withoutTodoMessages(tokens("Debug.todo message")), ["Debug", ".", "todo", "message"]);
});
