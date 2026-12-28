# Harness configuration

<!-- Printed by `elm_lsp config --markdown` from src/harnesses.rs. Edit that file. -->

Every harness below runs the same server, `/ABS/PATH/elm_lsp mcp`.
Replace `/ABS/PATH` with the directory of the program, or run `elm_lsp config <harness>`
to print the entry with the path filled in.

Each section ends with the documentation its entry comes from, and says whether the entry was run in that harness.

- [Claude Code](#claude-code)
- [OpenAI Codex](#openai-codex)
- [GitHub Copilot (CLI and VS Code)](#github-copilot-cli-and-vs-code)
- [Cursor](#cursor)
- [OpenCode](#opencode)
- [Gemini CLI](#gemini-cli)
- [Google Antigravity](#google-antigravity)
- [Cline](#cline)
- [Goose](#goose)
- [Pi](#pi)
- [Oh My Pi](#oh-my-pi)
- [Aider](#aider)

## Claude Code

With your path filled in: `elm_lsp config claude-code`

- project: `.mcp.json`
- user: `~/.claude.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Or run:

```sh
claude mcp add --scope user elm-lsp -- /ABS/PATH/elm_lsp mcp
```

Run `claude mcp list`, or `/mcp` inside a session.

The Claude Code plugin is an alternative. It registers the server and the skill in one step: `/plugin marketplace add CharlonTank/elm-lsp-plugin`, then `/plugin install elm-lsp-rust@elm-marketplace`.

Source: <https://code.claude.com/docs/en/mcp>. Tested with Claude Code 2.1.358.

## OpenAI Codex

With your path filled in: `elm_lsp config codex`

- project: `.codex/config.toml`
- user: `~/.codex/config.toml`

```toml
[mcp_servers.elm-lsp]
command = "/ABS/PATH/elm_lsp"
args = ["mcp"]
```

Or run:

```sh
codex mcp add elm-lsp -- /ABS/PATH/elm_lsp mcp
```

Run `codex mcp list`, or `/mcp` inside a session.

Codex reads the project file only in trusted projects.

Codex starts MCP servers with a reduced environment. `PATH` is passed on. List anything else the Elm compiler needs under `env_vars`.

Source: <https://learn.chatgpt.com/docs/extend/mcp>. Tested with Codex CLI 0.180.0.

## GitHub Copilot (CLI and VS Code)

With your path filled in: `elm_lsp config copilot`

- project: `.mcp.json`
- user: `~/.copilot/mcp-config.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "type": "local",
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"],
      "tools": ["*"]
    }
  }
}
```

Or run:

```sh
copilot mcp add elm-lsp -- /ABS/PATH/elm_lsp mcp
```

Run `copilot mcp list`. In VS Code, run **MCP: List Servers** from the Command Palette.

VS Code's older Local harness reads `.vscode/mcp.json` instead. There the top-level key is `servers` and the entry has no `tools` field.

Source: <https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers>. Not run in this harness. The entry follows the documentation.

## Cursor

With your path filled in: `elm_lsp config cursor`

- project: `.cursor/mcp.json`
- user: `~/.cursor/mcp.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "type": "stdio",
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Run `agent mcp list`, or open **Customize** in the editor sidebar.

Source: <https://cursor.com/docs/context/mcp>. Not run in this harness. The entry follows the documentation.

## OpenCode

With your path filled in: `elm_lsp config opencode`

- project: `opencode.json`
- user: `~/.config/opencode/opencode.json`

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "elm-lsp": {
        "type": "local",
        "command": ["/ABS/PATH/elm_lsp", "mcp"]
      }
    }
  }
}
```

Or run:

```sh
opencode mcp add elm-lsp -- /ABS/PATH/elm_lsp mcp
```

Run `opencode mcp list`.

OpenCode 1.x has no `servers` level. Put the `elm-lsp` entry directly under `mcp`, and use the file instead of `opencode mcp add`, which is interactive there.

Source: <https://opencode.ai/docs/mcp-servers/>. Not run in this harness. The entry follows the documentation.

## Gemini CLI

With your path filled in: `elm_lsp config gemini-cli`

- project: `.gemini/settings.json`
- user: `~/.gemini/settings.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Or run:

```sh
gemini mcp add --scope user elm-lsp /ABS/PATH/elm_lsp mcp
```

Run `gemini mcp list`, or `/mcp` inside a session.

Source: <https://geminicli.com/docs/tools/mcp-server/>. Not run in this harness. The entry follows the documentation.

## Google Antigravity

With your path filled in: `elm_lsp config antigravity`

- project: `.agents/mcp_config.json`
- user: `~/.gemini/config/mcp_config.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Run `/mcp` in the CLI, or open **MCP Servers** from the **…** menu of the IDE's agent panel.

Source: <https://antigravity.google/docs/mcp>. Not run in this harness. The entry follows the documentation.

## Cline

With your path filled in: `elm_lsp config cline`

- user: `~/.cline/data/settings/cline_mcp_settings.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"],
      "disabled": false,
      "autoApprove": []
    }
  }
}
```

Or run:

```sh
cline mcp add elm-lsp --yes -- /ABS/PATH/elm_lsp mcp
```

Run `cline config mcp`, or open the **MCP Servers** panel of the extension.

In the extension, **MCP Servers** > **Configure** > **Configure MCP Servers** opens the file.

Source: <https://docs.cline.bot/mcp/configuring-mcp-servers>. Not run in this harness. The entry follows the documentation.

## Goose

With your path filled in: `elm_lsp config goose`

- user: `~/.config/goose/config.yaml`

```yaml
extensions:
  elm-lsp:
    name: elm-lsp
    type: stdio
    enabled: true
    cmd: "/ABS/PATH/elm_lsp"
    args: ["mcp"]
    timeout: 300
```

Or run:

```sh
goose session --with-extension '/ABS/PATH/elm_lsp mcp'
```

Run `goose info -v`.

The command above adds the server to one session only. Edit the file, or run `goose configure` and pick **Add Extension** > **Command-Line Extension**, to keep it.

Source: <https://goose-docs.ai/docs/getting-started/using-extensions>. Not run in this harness. The entry follows the documentation.

## Pi

With your path filled in: `elm_lsp config pi`

- project: `.pi/mcp.json`
- user: `~/.pi/agent/mcp.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Or run:

```sh
pi mcp add elm-lsp -- /ABS/PATH/elm_lsp mcp
```

Run `pi mcp list`, or `/mcp` inside a session.

Pi calls MCP tools from codemode scripts by default. Add `"exposure": "direct"` to the entry to declare them to the model like built-in tools.

Source: <https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/mcp.md>. Not run in this harness. The entry follows the documentation.

## Oh My Pi

With your path filled in: `elm_lsp config oh-my-pi`

- project: `.omp/mcp.json`
- user: `~/.omp/agent/mcp.json`

```json
{
  "mcpServers": {
    "elm-lsp": {
      "type": "stdio",
      "command": "/ABS/PATH/elm_lsp",
      "args": ["mcp"]
    }
  }
}
```

Run `/mcp list` inside a session.

Oh My Pi also picks up servers that Claude Code, Codex, Gemini CLI, OpenCode or Cursor already have configured.

Source: <https://github.com/can1357/oh-my-pi/blob/main/docs/mcp-config.md>. Not run in this harness. The entry follows the documentation.

## Aider

With your path filled in: `elm_lsp config aider`

```
/run /ABS/PATH/elm_lsp elm_references --file_path src/Main.elm --line 10 --character 4
```

Run `/run /ABS/PATH/elm_lsp doctor` inside a session.

Aider has no MCP client, so it uses the command line. `/run` executes a command and offers to add its output to the chat.

Load the tool reference as read-only context: `/ABS/PATH/elm_lsp skill > elm-tools.md`, then `aider --read elm-tools.md`.

Source: <https://aider.chat/docs/usage/commands.html>. Not run in this harness. The entry follows the documentation.
