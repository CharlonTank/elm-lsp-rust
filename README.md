# elm-lsp-rust

Fast Rust Elm language server for coding agents, over MCP or CLI.

## Install

Requires Rust 1.90+ (`cargo`) and Node.js 18+.

```bash
git clone https://github.com/CharlonTank/elm-lsp-rust
cd elm-lsp-rust
node scripts/setup.mjs                      # build target/release/elm_lsp
node mcp-wrapper/cli.mjs doctor             # verify setup
node mcp-wrapper/cli.mjs config <harness>   # print MCP config (see docs/harnesses.md)
```

For agent-driven setup, point your agent at [docs/agent-install.md](docs/agent-install.md). Copy `skills/elm-refactoring` into `.claude/skills/` or `.agents/skills/` to guide tool usage.

## MCP tools

7 minimal tools (`~688` upfront tokens vs `~6,290` for 22 schemas, `-89.1%`). Refactoring tools auto-locate declarations via tree-sitter AST (`type` disambiguates fields and variants) and pre-warm the server at startup.

| Tool | Purpose |
|---|---|
| `elm_rename` | Rename function, type, variant, or field project-wide (`kind?`, `type?`) |
| `elm_move_function` | Move top-level function across modules and rewrite imports/callers |
| `elm_add_variant` | Add custom-type variant and insert `case` branches |
| `elm_remove_variant` | Remove variant, delete matching branches, replace uses with `Debug.todo` |
| `elm_remove_field` | Remove record field across literals, updates, and patterns via type inference |
| `elm_query` | Read-only (`readOnlyHint: true`): `definition`, `references`, `symbols`, `diagnostics`, `code_actions`, `notify_file_changed`, `help` |
| `elm_edit` | File edits: `format`, `apply_code_action`, `rename_file`, `move_file`, `erd`, `help` |

## Server flags

Append to `mcp-wrapper/index.mjs`:

| Flag | Effect |
|---|---|
| `--read-only` | Expose only `elm_query` (`~154` tokens) and block all write tools |
| `--project-tools` | Prefer `elm` / `elm-format` from the project's `node_modules/.bin` (trusted projects only) |
| `--build-memory <GB>` | Start the compiler only while the machine has this much memory available |
| `--no-migrations <paths>` | Refuse refactorings that affect values which Lamdera keeps or sends, in projects whose path starts with one of these |
| `--elm-projects-only` | Exit unless cwd or a direct child contains `elm.json` |
| `--http [--host H] [--port P]` | Serve shared HTTP MCP endpoint (default `127.0.0.1:3333/mcp`). The session of a client with no request open for 30 minutes is forgotten |

## CLI

All 22 underlying `elm_*` tools are available directly:

```bash
node mcp-wrapper/cli.mjs tools
node mcp-wrapper/cli.mjs elm_references --file_path src/Main.elm --line 10 --character 4
node mcp-wrapper/cli.mjs elm_rename_function --help
```

## Benchmark

105 paired refactoring sessions (`35` tasks x `3` repeats, `claude-haiku-5-5`, 3 Elm codebases). See [benchmarks/README.md](benchmarks/README.md).

![Baseline vs Latest benchmark](docs/benchmark.png)

## Testing

Requires `elm` 0.19.1, `elm-format`, Node.js 20.4+, and `lamdera` for the meetdown suite.

```bash
cargo test --release --locked
(cd tests && npm ci --ignore-scripts)
node tests/run_tests.mjs && node tests/test_meetdown_comprehensive.mjs
node --test tests/*.test.mjs
```
