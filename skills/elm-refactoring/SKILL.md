---
name: elm-refactoring
description: Use the Elm LSP MCP tools (or the elm_lsp command) for Elm refactoring, navigation, diagnostics, and formatting.
---

# Elm LSP MCP tools

In Elm projects (has `elm.json`), use the direct refactoring tools instead of manual search-and-replace:
- `elm_rename(file, old_name, new_name, kind?, type?)`
- `elm_move_function(file, name, target, also?)`, for a type as for a function
- `elm_add_variant(file, type, variant, args?, branches?)`
- `elm_remove_variant(file, name, type?)`
- `elm_remove_field(file, name, type?)`
- `elm_query({ action, params })` for `definition`, `references`, `symbols`, `diagnostics`, `format`, `code_actions`, `rename_file`, `move_file`, `notify_file_changed`, `erd`, `help`.

Without an MCP client, run `elm_lsp <tool> --<arg> <val>`. `elm_lsp tools` lists the tools, and `elm_lsp <tool> --help` the arguments of one.

## Key rules

- Pass absolute file paths (except `move_file` `target`, which resolves from `elm.json` when relative).
- Omit `line`/`char` on refactoring tools to auto-find unambiguous declarations; when needed, `line` is 0-indexed and `char` counts UTF-8 bytes.
- For `elm_add_variant` `branches`, pass one entry per case needing a branch: `"AddDebug"`, `{ "AddCode": "expr" }`, or `{ "AddCodeWithImports": { "imports": ["Mod"], "code": "expr" } }`.
- Refactoring tools write directly to disk; leave string literals, comments, and non-Elm files untouched and verify with the compiler (`diagnostics` on the entry module).
