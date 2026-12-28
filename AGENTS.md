# elm-lsp-rust

Navigation and project-wide refactoring of Elm code (Rust) for coding agents. **Not for text editors** - agents reach it through an MCP server or a command-line interface, which are one program.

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
cargo build --release --locked                                   # the program, target/release/elm_lsp
cargo test --release --locked --workspace                        # all tests
cargo test --release --locked --lib                              # what the modules do, in seconds
cargo test --release --locked --test program move                # the program from outside, tests with "move" in their name
cargo run --release --locked -- config --markdown > docs/harnesses.md  # after editing src/harnesses.rs
ln -s ../../scripts/pre-commit .git/hooks/pre-commit             # all tests before each commit
```

The tests of the program need `elm` 0.19.1, `elm-format` and `lamdera` on `PATH`. Those of the benchmark need `git` and a `ps` that lists the machine's processes.

## Key Files

Each file says at its top what it is for.

- `src/workspace/` - The index of a project and what a refactoring changes in it: name resolution in `resolve.rs`, `move_function.rs`, `variant_operations.rs`, `field_operations.rs`, `arguments.rs`, the writing of whole declarations in `declarations.rs`
- `src/field_inference.rs` - Whole-project type inference for field definition, references, rename and removal
- `src/tools/` - What each tool takes, does and says. `shape.rs` describes and checks the arguments, `work.rs` reads and writes for a running call
- `src/text/` - Elm code as text: the head of a file, its layout by elm-format, pieces of code, the merge of two changes
- `src/telling/` - What an agent is shown of a project: declarations with their types and uses
- `src/asking/` - The changes of `--ask`: a draft with its questions, the answers, and what the compiler says about it
- `src/mcp/` - The MCP server over stdio and HTTP. `definitions.rs` has all that a model reads of it in every request
- `src/command_line.rs` - The same tools from a shell, and `doctor`, `config`, `skill`, `guard`
- `src/service.rs`, `src/turns.rs`, `src/project.rs` - What the calls share: the indexes, and the order in which calls for one project run
- `src/writing.rs` - The new texts of a change on their way to the disk: all of them or none, and never over what somebody else wrote meanwhile
- `src/builds.rs`, `src/programs.rs`, `src/diagnostics.rs` - The runs of the compiler and of elm-format, one at a time where memory is short
- `src/harnesses.rs` - How each harness registers the server, source of `docs/harnesses.md`
- `tests/program/` - The program from outside: its command line, its server over stdio and HTTP, and an application (`tests/meetdown`) that is refactored and compiled
- `benchmarks/` - Claude Code refactoring benchmark, a package of its own (`baseline` vs `lsp`, default `claude-haiku-5-5`, 6 task types, levels `10,50`)

## MCP Tool

Seven minimal MCP tools (~708 tokens vs ~6,290 for 22 verbose tools, -88.7%):
- Direct refactoring tools (auto-locate declarations via Rust tree-sitter AST; accept `type` to disambiguate fields/variants): `elm_rename`, `elm_move_function`, `elm_add_variant`, `elm_remove_variant`, `elm_remove_field`.
- Read-only query tool (`readOnlyHint: true`): `elm_query` accepting `{ action, params }` for `definition`, `references`, `symbols`, `diagnostics`, `code_actions`, `notify_file_changed`, `help` (sole tool exposed under `--read-only`, ~154 tokens).
- File-writing tool: `elm_edit` accepting `{ action, params }` for `format`, `apply_code_action`, `rename_file`, `move_file`, `erd`, `help`.
- With `--ask`, six more (~2,270 tokens in all), and every change of code becomes a draft that asks about its places before a file is written: `elm_show`, `elm_change`, `elm_add_field`, `elm_change_field`, `elm_change_arguments`, `elm_answer`.
All 26 underlying `elm_*` tools are commands of `elm_lsp`.

## Release

1. Update the version in `Cargo.toml`, `Cargo.lock` and `.claude-plugin/plugin.json`
2. Commit, push, tag: `git tag vX.Y.Z && git push origin vX.Y.Z`
3. Make a GitHub release of the tag
4. Update the `elm-lsp-plugin` marketplace
