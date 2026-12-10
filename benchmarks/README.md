# Benchmark: Elm refactoring in Claude Code

Measures whether Claude Code solves Elm refactorings more reliably, faster, or cheaper with the `elm-lsp-rust` MCP server (`lsp` arm) than without it (`baseline` arm).

## Defaults

- **Harness:** Claude Code (`claude --print --output-format stream-json`), isolated from user/project settings and auto-memory.
- **Model:** `claude-haiku-5-5` (override with `--model`).
- **Task types (6):** `rename-shared-function`, `rename-field`, `rename-type`, `add-variant`, `move-function`, `remove-variant`.
- **Levels (2):** `10,50` files (override with `--levels`).
- **Report:** writes `<out>/summary.json` and `<out>/report.html`, and prints a compact terminal summary.

## Usage

```bash
mkdir -p benchmarks/out
cp benchmarks/config.example.json benchmarks/out/config.json    # edit repo + check command
node benchmarks/bench.mjs entries --config benchmarks/out/config.json --out benchmarks/out
node benchmarks/bench.mjs plan    --config benchmarks/out/config.json --out benchmarks/out
node benchmarks/bench.mjs run     --config benchmarks/out/config.json --out benchmarks/out --repeat 1
node benchmarks/bench.mjs report  --out benchmarks/out
```

Use `--arms lsp` when iterating on MCP changes against an earlier run, `--only <text>` to filter tasks, `--levels 10` for a single level, and `--concurrency <n>` for parallel sessions. Runs resume automatically after Ctrl-C.

## Archived results

Historical multi-harness/6-model results from earlier revisions stay in `benchmarks/results/`.
