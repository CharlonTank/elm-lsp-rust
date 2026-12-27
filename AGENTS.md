# elm-lsp-rust

Fast Elm Language Server (Rust) for coding agents. **Not for text editors** - agents reach it through an MCP server or a command-line interface.

## IMPORTANT RULE TO ALWAYS KEEP IN MIND/CONTEXT

1. **Do not stop until you succeed your ultimate goal**:
   - Have ALL tests working
   - Holistic code review completed
   - Code is optimized, robust, with good design patterns
   - Codebase is DRY
   - Refactored where needed
   - No personal computer references (except test fixtures like meetdown)
2. **If a test is not passing because of an edge case**, good for you, that's gold for you, because it means you found the essence of the meaning of your life.
3. **Once tests pass**, look at the whole code and think: "Is this good code? Is it optimized? Is it robust? Does it have good overall design patterns? Can I try intricate tests to see if everything still holds? Can I DRY this codebase even more? Can I refactor it?"
4. **If you have ANY doubt, go for it** - even if it takes 1 year to complete this project. Quality over speed. Thoroughness over shortcuts.
5. **NEVER say "Final" anything** - the only final is when the user decides. NEVER STOP until the user explicitly says so.

## Commands

```bash
cargo build --release --locked
cargo test --release --locked                                           # Rust unit tests
(cd tests && npm ci --ignore-scripts)                                   # once per clone
node tests/run_tests.mjs && node tests/test_meetdown_comprehensive.mjs  # tools and language server
node --test tests/*.test.mjs                                            # MCP server, CLI, harness config, benchmark
node mcp-wrapper/cli.mjs config --markdown > docs/harnesses.md          # after editing harnesses.mjs
```

The suites need `elm` 0.19.1 and `elm-format` on `PATH`, and Node.js 20.4 or newer. The meetdown suite also needs `lamdera`. The benchmark's tests need `git` and a `ps` that lists the machine's processes.

## Key Files

- `src/workspace/` - Core logic: indexing, name resolution in `resolve.rs`, references, rename, move function, add/remove variant, remove field
- `src/field_inference.rs` - Whole-project type inference for field definition, references, rename and removal
- `src/server.rs` - LSP protocol handlers
- `mcp-wrapper/tools.mjs` - Tool definitions, shared by the MCP server and the CLI
- `mcp-wrapper/move-function.mjs` - `elm_move_function`, which moves the lines of a function and applies the server's move plan across imports and callers
- `mcp-wrapper/index.mjs` - Minimal-context MCP server (5 direct refactoring tools + `elm_query` + `elm_edit` over stdio and HTTP)
- `mcp-wrapper/sessions.mjs` - The sessions of the HTTP server, which keeps their streams alive and forgets those whose client is gone
- `mcp-wrapper/cli.mjs` - Command-line interface
- `mcp-wrapper/doctor.mjs` - The installation checks of `cli.mjs doctor`
- `mcp-wrapper/lsp-client.mjs` - Starts the Rust binary and speaks LSP to it
- `mcp-wrapper/workspace.mjs` - Finds the Elm project of a file, checks that a path lies in it and writes the edits of a refactoring
- `mcp-wrapper/builds.mjs` - Runs the compiles of all projects one at a time, and refuses one where memory is short
- `mcp-wrapper/kept-types.mjs` - The warning or refusal for a change that affects values Lamdera has stored, found by `src/workspace/kept_types.rs`
- `mcp-wrapper/cancellation.mjs` - Keeps a call that the harness gave up from changing files later
- `mcp-wrapper/errors.mjs` - `ToolError`, a failure that the agent is shown and can act on
- `mcp-wrapper/harnesses.mjs` - How each harness registers the server, source of `docs/harnesses.md`
- `benchmarks/` - Claude Code refactoring benchmark (`baseline` vs `lsp`, default `claude-haiku-5-5`, 6 task types, levels `10,50`)

## MCP Tool

Seven minimal MCP tools (~688 tokens vs ~6,290 for 22 verbose tools, -89.1%):
- Direct refactoring tools (auto-locate declarations via Rust tree-sitter AST; accept `type` to disambiguate fields/variants): `elm_rename`, `elm_move_function`, `elm_add_variant`, `elm_remove_variant`, `elm_remove_field`.
- Read-only query tool (`readOnlyHint: true`): `elm_query` accepting `{ action, params }` for `definition`, `references`, `symbols`, `diagnostics`, `code_actions`, `notify_file_changed`, `help` (sole tool exposed under `--read-only`, ~154 tokens).
- File-writing tool: `elm_edit` accepting `{ action, params }` for `format`, `apply_code_action`, `rename_file`, `move_file`, `erd`, `help`.
All 22 underlying `elm_*` tools remain exposed through `mcp-wrapper/cli.mjs`.

## Release

1. Update version in `.claude-plugin/plugin.json`
2. Commit, push, tag: `git tag vX.Y.Z && git push origin vX.Y.Z`
3. Update `elm-lsp-plugin` marketplace
