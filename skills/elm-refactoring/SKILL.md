---
name: elm-refactoring
description: Use the `elm` MCP tool (or cli.mjs) for Elm navigation, refactoring, diagnostics, and formatting.
---

# Elm LSP (`elm` MCP tool)

In Elm projects (has `elm.json`), call the `elm` MCP tool with `{ action, params }` instead of manual search-and-replace. Its schema lists every action and parameter; call `{ action: "help", params: { action: "<name>" } }` for details. Without an MCP client, run `node /path/to/elm-lsp-rust/mcp-wrapper/cli.mjs <tool> --<arg> <val>`.

## Key rules

- Pass absolute file paths (except `move_file` `target`, which resolves from `elm.json` when relative).
- Positions (`line`, `char`) are 0-indexed; on lines with non-ASCII text before the symbol, `char` counts UTF-8 bytes. Pass columns returned by the server as given.
- Run `add_variant`, `remove_variant`, and `remove_field` with `dry_run: true` first to preview affected sites.
- For `add_variant` `branches`, pass one entry per case needing a branch: `"AddDebug"`, `{ "AddCode": "expr" }`, or `{ "AddCodeWithImports": { "imports": ["Mod"], "code": "expr" } }`.
- Refactoring actions write directly to disk; re-read changed files before editing further and verify with `diagnostics` on the entry module.
