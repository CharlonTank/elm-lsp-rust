# elm-lsp-rust

Navigation and project-wide refactoring of Elm code for coding agents, over MCP or from a shell. One program, written in Rust.

## Install

Requires Rust 1.90 or newer, on Linux, macOS or Windows.

```bash
cargo install --locked --git https://github.com/CharlonTank/elm-lsp-rust elm_lsp
elm_lsp doctor              # check the installation
elm_lsp config <harness>    # print the MCP entry of a harness (see docs/harnesses.md)
```

The same first command updates it. For agent-driven setup, point your agent at [docs/agent-install.md](docs/agent-install.md). `elm_lsp skill` prints a skill that tells an agent when to use which tool.

In Claude Code the plugin does all of it: `/plugin marketplace add CharlonTank/elm-lsp-plugin`, then `/plugin install elm-lsp-rust@elm-marketplace`. It builds the program in the first session, and has the tools from the next one on.

## MCP tools

7 minimal tools (`~708` upfront tokens vs `~6,290` for 22 schemas, `-88.7%`). Refactoring tools find a declaration by its name (`type` tells fields and variants of the same name apart).

| Tool | Purpose |
|---|---|
| `elm_rename` | Rename function, type, variant, or field project-wide (`kind?`, `type?`) |
| `elm_move_function` | Move top-level functions and types with their private helpers across modules and rewrite imports/callers |
| `elm_add_variant` | Add custom-type variant and insert `case` branches |
| `elm_remove_variant` | Remove variant, delete matching branches, replace uses with `Debug.todo` |
| `elm_remove_field` | Remove record field across literals, updates, and patterns via type inference |
| `elm_query` | Read-only (`readOnlyHint: true`): `definition`, `references`, `symbols`, `diagnostics`, `code_actions`, `notify_file_changed`, `help` |
| `elm_edit` | File edits: `format`, `apply_code_action`, `rename_file`, `move_file`, `erd`, `help` |

The files of a change are written together, or none of them. A change starts over where somebody else has written one of them in the meantime, and never undoes that. Names and imports that it adds or renames go where `elm-format` puts them, in files that had them in its order.

## Server flags

Append to `elm_lsp mcp`:

| Flag | Effect |
|---|---|
| `--read-only` | Expose only `elm_query` (`~154` tokens) and block all write tools |
| `--ask` | Ask the agent about each place before any file is written (see [below](#asking-before-writing)) |
| `--project-tools` | Prefer `elm` / `elm-format` from the project's `node_modules/.bin` (trusted projects only) |
| `--build-memory <GB>` | Start the compiler only while the machine has this much memory available |
| `--no-migrations <paths>` | Refuse refactorings that affect values which Lamdera keeps or sends, in projects whose path starts with one of these |
| `--elm-projects-only` | Exit unless cwd or a direct child contains `elm.json` |
| `--http [--host H] [--port P]` | Serve shared HTTP MCP endpoint (default `127.0.0.1:3333/mcp`). The session of a client with no request open for 30 minutes is forgotten |

## Asking before writing

With `--ask`, no change of code reaches a file before the project compiles with it. A tool makes its change in a draft and answers with questions:

- the code of each new `case` branch, and what goes in the place of a removed variant or field;
- the places that the compiler accepts as they are and that a new variant can make wrong: branches that take it unasked, comparisons, lists of the variants;
- each error of the compiler, with the declaration that it is in.

The questions about a declaration come together, above its code, or above the lines of it that they need. Declarations that differ in their texts alone, as those of each language, are shown once. The type comes with them, and the names that go with its variants though nothing links them to it, as `ticketOpen` or `"is-open"`.

The agent answers by number with `elm_answer`: code, `"keep"`, `"add"` to name a new variant beside the others, or a code for each of several, as in `"1-13": ["...", ...]`. Where many places ask the same of a value, one rule answers them: `{"rule": "isOpen", "trueFor": ["Open", "OnHold"]}` writes the function beside the type, with a branch for every variant, and calls it in each place. Once nothing is open, the draft is compiled, and all files are written together. Until then none of them has changed. What somebody else writes into those files in the meantime stays, and a draft that would change the same lines is refused. The tools that add, remove or change something take `edits` too: other code that changes along, as a new type does. A change that takes several tools is one draft: each of them joins it by its name, as in `"draft": "d-1a2b3c"`, and all of it is compiled and written once. Only `elm_edit` still writes at once: it formats, renames and moves files.

These tools join the 7 above (`~2,270` upfront tokens in all):

| Tool | Purpose |
|---|---|
| `elm_show` | With `uses`, show all that depends on a type, a variant or a function: each declaration with the code around the places and no more, what is alike once, and the tests by their names. With `names`, show declarations whole, each with the types that it names (long ones by their names, and none that an earlier answer has) and the places that use it, or lines, of the file (`"120-300"`) and of others (`"Page.Home:40-90"`). With `find`, the lines of the project that have some text. With none of these, a whole file, or what a long one declares |
| `elm_add_field` | Add fields to a record type and to every record of it, with one value for all or one for each declaration, as the texts of an app in its languages |
| `elm_change_field` | Change the type of a field, and its name, with new code for its values and reads, as in `{"_": "Id _"}` |
| `elm_change_arguments` | Reorder, add, retype or remove the arguments of a function or a variant, in every call and pattern |
| `elm_change` | Change any other code, by whole declarations or by a piece of text |
| `elm_answer` | Answer the questions of a draft, or cancel it |

An agent still has the edit tools of its harness. For Claude Code, `elm_lsp guard` refuses those for the Elm files of a project. In the project's `.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Edit|Write", "hooks": [{ "type": "command", "command": "elm_lsp guard" }] }
    ]
  }
}
```

## Command line

All 26 `elm_*` tools run from a shell too:

```bash
elm_lsp tools
elm_lsp elm_references --file_path src/Main.elm --line 10 --character 4
elm_lsp elm_rename_function --help
```

## Benchmark

105 pairs of refactoring sessions with Claude Code, with and without the server: 35 tasks of 6 kinds in 3 Elm codebases, each 3 times, with `claude-haiku-5-5`. The figures are of version 0.3.70, from 10 December 2026. [benchmarks/README.md](benchmarks/README.md) tells how to measure the present one on your own code.

![Cost, time and solved tasks without the server and with version 0.3.70](docs/benchmark.png)

## Testing

Requires `elm` 0.19.1, `elm-format`, `lamdera` and `git` on `PATH`.

```bash
cargo test --release --locked --workspace
```
