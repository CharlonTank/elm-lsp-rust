# Benchmark: Elm refactoring in Claude Code

Measures whether Claude Code solves Elm refactorings more reliably, faster or cheaper with the MCP server of `elm_lsp` (`lsp` arm) than without it (`baseline` arm). It runs on codebases of your own, and shares no code with the server that it measures.

## Usage

```bash
cargo build --release                                           # the server
mkdir -p benchmarks/out
cp benchmarks/config.example.json benchmarks/out/config.json    # edit repo + check command
cargo run --release -p benchmark -- entries --config benchmarks/out/config.json --out benchmarks/out
cargo run --release -p benchmark -- plan    --config benchmarks/out/config.json --out benchmarks/out
cargo run --release -p benchmark -- run     --out benchmarks/out --repeat 3
cargo run --release -p benchmark -- report  --out benchmarks/out
```

`cargo run --release -p benchmark` alone lists all options. The benchmark runs on Linux and macOS, and needs `git`, a `ps` that lists the processes of the machine, `claude` with a login, and what the check command runs.

- **`entries`** finds modules that the check command does not compile yet. A target counts only where the check command compiles every file that the change can break, so add what it prints to `check`.
- **`plan`** picks one target for each task type and level in each codebase. A level is the number of files that a target involves: 10 and 50 unless `--levels` says otherwise. The solution of each target is built before it is taken.
- **`run`** gives each task to both arms, in a clone of the codebase for each session. The clones lie among the temporary files, which `TMPDIR` can move. The model is `claude-haiku-5-5` unless `--model` names another one. `--only <text>`, `--levels 10` and `--arms lsp` run a part of the plan, `--concurrency <n>` several sessions at once. After Ctrl-C, the same command goes on where it was.
- **`report`** prints the summary, and writes `summary.json` and the picture `report.svg`. Both have figures only: no file name, no symbol and no prompt of your codebases.

## Tasks

| Type | What the session is asked |
|---|---|
| `rename-shared-function` | Rename a function whose name other modules use for functions of their own |
| `rename-field` | Rename a field of one record type that other record types have too |
| `rename-type` | Rename a type with all its uses |
| `add-variant` | Add a variant to a custom type, and a branch wherever the compiler misses one |
| `move-function` | Move a function to another module, with every import and call |
| `remove-variant` | Remove a variant with its branches, and replace its other uses |

A session has solved its task if the check command succeeds and every file is what the solution makes of it. Comments, layout and the order of imports are free. Any other difference is a failure, as a string that was renamed along with a function, or a file that has nothing to do with the task.

## What makes the figures comparable

- Only pairs count: both arms did the same task in the same round. Which arm goes first changes from task to task and from round to round.
- Sessions have nothing of your settings, plugins, memory and instructions. One session shows that before the first task is paid for, and each session tells what it was given.
- A session that loses the API to an error or to a limit of your account has no record. It runs again with the next `run`. One that reaches its own `--timeout-min` or `--max-budget-usd` has failed.
- Everything that a session started ends with it.
- Records of another model, server, version of Claude Code or state of this program do not mix: `run` refuses to go on with them.
- The 95 % intervals come from drawing the tasks again, as the sessions of one task are not independent of each other. They need 10 tasks.

In the output directory, `runs/` has for each session its record (`.json`), all its events (`.jsonl`) and its changes (`.patch`). A `.jsonl` without a record is of a session that did not count.

## Archived results

Results of earlier revisions, with other harnesses and models, stay in `benchmarks/results/`.
