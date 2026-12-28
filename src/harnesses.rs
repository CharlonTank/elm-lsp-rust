//! How each harness of a coding agent registers the server. `config` prints it, and
//! docs/harnesses.md is printed from it too. All of them but Aider run the same server, and
//! only the file that names it and its syntax differ.

use std::path::Path;

/// One harness. PROGRAM stands for the path of this program, which a shell or a file gets
/// in quotes where it needs them, and COMMAND for the command of the server as one word.
struct Harness {
    /// What `config` calls it
    id: &'static str,
    name: &'static str,
    /// Its own documentation of how a server is registered
    docs: &'static str,
    /// The files that name the servers, for a project and for a user
    files: &'static [(&'static str, &'static str)],
    format: &'static str,
    /// What goes into the file
    config: String,
    /// A command that does the same without editing a file
    add: Option<&'static str>,
    /// How a tool is called where the harness knows no servers
    run: Option<&'static str>,
    /// How to see that the server is connected
    verify: &'static str,
    notes: &'static [&'static str],
    /// The version that this was tried with. Without one it follows the documentation.
    tried_with: Option<&'static str>,
}

/// The entry that most of them take, with what some want before the command or behind it
fn entry(before: &str, behind: &str) -> String {
    format!(
        r#"{{
  "mcpServers": {{
    "elm-lsp": {{
      {before}"command": "PROGRAM",
      "args": ["mcp"]{behind}
    }}
  }}
}}"#
    )
}

const TYPED: &str = "\"type\": \"stdio\",\n      ";

fn harnesses() -> [Harness; 12] {
    [
        Harness {
            id: "claude-code",
            name: "Claude Code",
            docs: "https://code.claude.com/docs/en/mcp",
            files: &[("project", ".mcp.json"), ("user", "~/.claude.json")],
            format: "json",
            config: entry("", ""),
            add: Some("claude mcp add --scope user elm-lsp -- PROGRAM mcp"),
            run: None,
            verify: "Run `claude mcp list`, or `/mcp` inside a session.",
            notes: &["The Claude Code plugin is an alternative. It registers the server and the skill in one step: `/plugin marketplace add CharlonTank/elm-lsp-plugin`, then `/plugin install elm-lsp-rust@elm-marketplace`."],
            tried_with: Some("Claude Code 2.1.358"),
        },
        Harness {
            id: "codex",
            name: "OpenAI Codex",
            docs: "https://learn.chatgpt.com/docs/extend/mcp",
            files: &[("project", ".codex/config.toml"), ("user", "~/.codex/config.toml")],
            format: "toml",
            config: "[mcp_servers.elm-lsp]\ncommand = \"PROGRAM\"\nargs = [\"mcp\"]".to_string(),
            add: Some("codex mcp add elm-lsp -- PROGRAM mcp"),
            run: None,
            verify: "Run `codex mcp list`, or `/mcp` inside a session.",
            notes: &[
                "Codex reads the project file only in trusted projects.",
                "Codex starts MCP servers with a reduced environment. `PATH` is passed on. List anything else the Elm compiler needs under `env_vars`.",
            ],
            tried_with: Some("Codex CLI 0.180.0"),
        },
        Harness {
            id: "copilot",
            name: "GitHub Copilot (CLI and VS Code)",
            docs: "https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers",
            files: &[("project", ".mcp.json"), ("user", "~/.copilot/mcp-config.json")],
            format: "json",
            config: entry("\"type\": \"local\",\n      ", ",\n      \"tools\": [\"*\"]"),
            add: Some("copilot mcp add elm-lsp -- PROGRAM mcp"),
            run: None,
            verify: "Run `copilot mcp list`. In VS Code, run **MCP: List Servers** from the Command Palette.",
            notes: &["VS Code's older Local harness reads `.vscode/mcp.json` instead. There the top-level key is `servers` and the entry has no `tools` field."],
            tried_with: None,
        },
        Harness {
            id: "cursor",
            name: "Cursor",
            docs: "https://cursor.com/docs/context/mcp",
            files: &[("project", ".cursor/mcp.json"), ("user", "~/.cursor/mcp.json")],
            format: "json",
            config: entry(TYPED, ""),
            add: None,
            run: None,
            verify: "Run `agent mcp list`, or open **Customize** in the editor sidebar.",
            notes: &[],
            tried_with: None,
        },
        Harness {
            id: "opencode",
            name: "OpenCode",
            docs: "https://opencode.ai/docs/mcp-servers/",
            files: &[("project", "opencode.json"), ("user", "~/.config/opencode/opencode.json")],
            format: "json",
            config: r#"{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "elm-lsp": {
        "type": "local",
        "command": ["PROGRAM", "mcp"]
      }
    }
  }
}"#
            .to_string(),
            add: Some("opencode mcp add elm-lsp -- PROGRAM mcp"),
            run: None,
            verify: "Run `opencode mcp list`.",
            notes: &["OpenCode 1.x has no `servers` level. Put the `elm-lsp` entry directly under `mcp`, and use the file instead of `opencode mcp add`, which is interactive there."],
            tried_with: None,
        },
        Harness {
            id: "gemini-cli",
            name: "Gemini CLI",
            docs: "https://geminicli.com/docs/tools/mcp-server/",
            files: &[("project", ".gemini/settings.json"), ("user", "~/.gemini/settings.json")],
            format: "json",
            config: entry("", ""),
            add: Some("gemini mcp add --scope user elm-lsp PROGRAM mcp"),
            run: None,
            verify: "Run `gemini mcp list`, or `/mcp` inside a session.",
            notes: &[],
            tried_with: None,
        },
        Harness {
            id: "antigravity",
            name: "Google Antigravity",
            docs: "https://antigravity.google/docs/mcp",
            files: &[("project", ".agents/mcp_config.json"), ("user", "~/.gemini/config/mcp_config.json")],
            format: "json",
            config: entry("", ""),
            add: None,
            run: None,
            verify: "Run `/mcp` in the CLI, or open **MCP Servers** from the **…** menu of the IDE's agent panel.",
            notes: &[],
            tried_with: None,
        },
        Harness {
            id: "cline",
            name: "Cline",
            docs: "https://docs.cline.bot/mcp/configuring-mcp-servers",
            files: &[("user", "~/.cline/data/settings/cline_mcp_settings.json")],
            format: "json",
            config: entry("", ",\n      \"disabled\": false,\n      \"autoApprove\": []"),
            add: Some("cline mcp add elm-lsp --yes -- PROGRAM mcp"),
            run: None,
            verify: "Run `cline config mcp`, or open the **MCP Servers** panel of the extension.",
            notes: &["In the extension, **MCP Servers** > **Configure** > **Configure MCP Servers** opens the file."],
            tried_with: None,
        },
        Harness {
            id: "goose",
            name: "Goose",
            docs: "https://goose-docs.ai/docs/getting-started/using-extensions",
            files: &[("user", "~/.config/goose/config.yaml")],
            format: "yaml",
            config: r#"extensions:
  elm-lsp:
    name: elm-lsp
    type: stdio
    enabled: true
    cmd: "PROGRAM"
    args: ["mcp"]
    timeout: 300"#
                .to_string(),
            add: Some("goose session --with-extension COMMAND"),
            run: None,
            verify: "Run `goose info -v`.",
            notes: &["The command above adds the server to one session only. Edit the file, or run `goose configure` and pick **Add Extension** > **Command-Line Extension**, to keep it."],
            tried_with: None,
        },
        Harness {
            id: "pi",
            name: "Pi",
            docs: "https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/mcp.md",
            files: &[("project", ".pi/mcp.json"), ("user", "~/.pi/agent/mcp.json")],
            format: "json",
            config: entry("", ""),
            add: Some("pi mcp add elm-lsp -- PROGRAM mcp"),
            run: None,
            verify: "Run `pi mcp list`, or `/mcp` inside a session.",
            notes: &["Pi calls MCP tools from codemode scripts by default. Add `\"exposure\": \"direct\"` to the entry to declare them to the model like built-in tools."],
            tried_with: None,
        },
        Harness {
            id: "oh-my-pi",
            name: "Oh My Pi",
            docs: "https://github.com/can1357/oh-my-pi/blob/main/docs/mcp-config.md",
            files: &[("project", ".omp/mcp.json"), ("user", "~/.omp/agent/mcp.json")],
            format: "json",
            config: entry(TYPED, ""),
            add: None,
            run: None,
            verify: "Run `/mcp list` inside a session.",
            notes: &["Oh My Pi also picks up servers that Claude Code, Codex, Gemini CLI, OpenCode or Cursor already have configured."],
            tried_with: None,
        },
        Harness {
            id: "aider",
            name: "Aider",
            docs: "https://aider.chat/docs/usage/commands.html",
            files: &[],
            format: "",
            config: String::new(),
            add: None,
            run: Some("/run PROGRAM elm_references --file_path src/Main.elm --line 10 --character 4"),
            verify: "Run `/run PROGRAM doctor` inside a session.",
            notes: &[
                "Aider has no MCP client, so it uses the command line. `/run` executes a command and offers to add its output to the chat.",
                "Load the tool reference as read-only context: `PROGRAM skill > elm-tools.md`, then `aider --read elm-tools.md`.",
            ],
            tried_with: None,
        },
    ]
}

/// A text as one word for a shell
fn word(text: &str) -> String {
    let is_plain = |letter: char| letter.is_ascii_alphanumeric() || "_@%+=:,./-".contains(letter);
    match !text.is_empty() && text.chars().all(is_plain) {
        true => text.to_string(),
        false => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

/// The texts of a harness for a program at some path. `worded` makes of the Markdown of a
/// sentence what its reader wants. It comes before the path, which can hold a backtick or
/// two asterisks of its own.
struct Filled<'p> {
    program: &'p str,
    worded: fn(&str) -> String,
}

impl Filled<'_> {
    fn sentence(&self, text: &str) -> String {
        self.command(&(self.worded)(text))
    }

    fn command(&self, text: &str) -> String {
        let program = word(self.program);
        let command = word(&format!("{program} mcp"));
        text.replace("PROGRAM", &program)
            .replace("COMMAND", &command)
    }

    fn config(&self, harness: &Harness) -> String {
        let program = serde_json::Value::from(self.program).to_string();
        harness.config.replace("\"PROGRAM\"", &program)
    }
}

impl Harness {
    fn source(&self) -> String {
        match self.tried_with {
            Some(version) => format!("Tested with {version}."),
            None => "Not run in this harness. The entry follows the documentation.".to_string(),
        }
    }

    /// For a terminal or an agent
    fn as_text(&self, program: &str) -> String {
        let worded = |markdown: &str| markdown.replace("**", "").replace('`', "");
        let filled = Filled { program, worded };
        let mut lines = vec![self.name.to_string(), String::new()];
        if !self.files.is_empty() {
            lines.push("Config file".to_string());
            lines.extend(
                self.files
                    .iter()
                    .map(|(scope, path)| format!("  {scope}: {path}")),
            );
            let config = filled.config(self);
            lines.push(format!("\nMerge this into the file:\n\n{config}\n"));
        }
        if let Some(add) = self.add {
            lines.push(format!("Or run:\n\n  {}\n", filled.command(add)));
        }
        if let Some(run) = self.run {
            let run = filled.command(run);
            lines.push(format!("Call a tool from the chat:\n\n  {run}\n"));
        }
        lines.push(format!("Verify: {}", filled.sentence(self.verify)));
        let notes = self.notes.iter();
        lines.extend(notes.map(|note| format!("Note: {}", filled.sentence(note))));
        lines.push(format!("Docs: {}\n{}", self.docs, self.source()));
        lines.join("\n")
    }

    /// A section of docs/harnesses.md
    fn as_markdown(&self, program: &str) -> String {
        let worded = str::to_string;
        let filled = Filled { program, worded };
        let Self {
            id, name, format, ..
        } = self;
        let mut parts = vec![
            format!("## {name}"),
            format!("With your path filled in: `elm_lsp config {id}`"),
        ];
        if !self.files.is_empty() {
            let files = self.files.iter();
            let files = files.map(|(scope, path)| format!("- {scope}: `{path}`"));
            parts.push(files.collect::<Vec<_>>().join("\n"));
            parts.push(format!("```{format}\n{}\n```", filled.config(self)));
        }
        if let Some(add) = self.add {
            parts.push(format!("Or run:\n\n```sh\n{}\n```", filled.command(add)));
        }
        if let Some(run) = self.run {
            parts.push(format!("```\n{}\n```", filled.command(run)));
        }
        parts.push(filled.sentence(self.verify));
        parts.extend(self.notes.iter().map(|note| filled.sentence(note)));
        parts.push(format!("Source: <{}>. {}", self.docs, self.source()));
        parts.join("\n\n")
    }
}

/// How GitHub names a heading in a link to it
fn anchor(heading: &str) -> String {
    let letters = heading.chars().filter_map(|letter| match letter {
        ' ' => Some('-'),
        '-' | '_' => Some(letter),
        _ => letter
            .is_alphanumeric()
            .then(|| letter.to_ascii_lowercase()),
    });
    letters.collect()
}

/// The ids of the harnesses with their names
pub(crate) fn all() -> Vec<(&'static str, &'static str)> {
    harnesses()
        .map(|harness| (harness.id, harness.name))
        .to_vec()
}

/// How the harness `id` registers the program at some path
pub(crate) fn config(id: &str, program: &Path) -> Option<String> {
    let harness = harnesses().into_iter().find(|harness| harness.id == id)?;
    Some(harness.as_text(&program.to_string_lossy()))
}

/// The text of docs/harnesses.md
pub(crate) fn markdown() -> String {
    const PROGRAM: &str = "/ABS/PATH/elm_lsp";
    let harnesses = harnesses();
    let links = harnesses.iter().map(|Harness { name, .. }| {
        let anchor = anchor(name);
        format!("- [{name}](#{anchor})")
    });
    let links = links.collect::<Vec<_>>().join("\n");
    let sections = harnesses.iter().map(|harness| harness.as_markdown(PROGRAM));
    format!(
        "# Harness configuration

<!-- Printed by `elm_lsp config --markdown` from src/harnesses.rs. Edit that file. -->

Every harness below runs the same server, `{PROGRAM} mcp`.
Replace `/ABS/PATH` with the directory of the program, or run `elm_lsp config <harness>`
to print the entry with the path filled in.

Each section ends with the documentation its entry comes from, and says whether the entry was run in that harness.

{links}

{}",
        sections.collect::<Vec<_>>().join("\n\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// What is to be merged into the file of a harness
    fn block(id: &str, program: &str) -> String {
        let text = config(id, Path::new(program)).unwrap();
        let (_, block) = text.split_once("Merge this into the file:\n\n").unwrap();
        let end = ["\n\nOr run", "\n\nVerify"]
            .map(|end| block.find(end))
            .into_iter()
            .flatten()
            .min();
        block[..end.unwrap()].to_string()
    }

    #[test]
    fn each_entry_starts_this_program() {
        let json = harnesses()
            .into_iter()
            .filter(|harness| harness.format == "json");
        let ids: Vec<&str> = json.map(|harness| harness.id).collect();
        assert_eq!(ids.len(), 9);
        for id in ids {
            let config: Value = serde_json::from_str(&block(id, "/bin/elm \"lsp\"")).unwrap();
            let servers = config
                .get("mcpServers")
                .unwrap_or(&config["mcp"]["servers"]);
            let entry = &servers["elm-lsp"];
            let command = match &entry["command"] {
                Value::Array(words) => words.clone(),
                command => vec![command.clone(), entry["args"][0].clone()],
            };
            assert_eq!(command, ["/bin/elm \"lsp\"", "mcp"], "{id}");
        }
        assert_eq!(
            block("codex", "/bin/elm_lsp"),
            "[mcp_servers.elm-lsp]\ncommand = \"/bin/elm_lsp\"\nargs = [\"mcp\"]"
        );
        assert!(block("goose", "/bin/elm_lsp")
            .contains("    cmd: \"/bin/elm_lsp\"\n    args: [\"mcp\"]\n"));
    }

    #[test]
    fn a_path_is_quoted_for_a_shell_and_kept_whole() {
        for (path, quoted) in [
            ("/opt/elm_lsp", "/opt/elm_lsp"),
            ("/opt/my tools/elm_lsp", "'/opt/my tools/elm_lsp'"),
            ("/opt/my`tools**/elm_lsp", "'/opt/my`tools**/elm_lsp'"),
            ("/opt/it's/elm_lsp", "'/opt/it'\\''s/elm_lsp'"),
        ] {
            let text = |id: &str| config(id, Path::new(path)).unwrap();
            assert!(text("codex").contains(&format!("codex mcp add elm-lsp -- {quoted} mcp\n")));
            let aider = text("aider");
            assert!(
                aider.contains(&format!(
                    "Verify: Run /run {quoted} doctor inside a session."
                )),
                "{aider}"
            );
            assert!(aider.contains(&format!("  /run {quoted} elm_references --file_path")));
        }
        let goose = config("goose", Path::new("/opt/elm_lsp")).unwrap();
        assert!(
            goose.contains("--with-extension '/opt/elm_lsp mcp'\n"),
            "{goose}"
        );
        assert!(config("emacs", Path::new("/opt/elm_lsp")).is_none());
    }

    #[test]
    fn the_page_about_harnesses_is_what_the_program_prints() {
        let page = include_str!("../docs/harnesses.md");
        let links = page.lines().filter(|line| line.starts_with("- [")).count();
        assert_eq!(links, all().len());
        assert!(page.contains("](#github-copilot-cli-and-vs-code)\n"));
        assert!(
            page == markdown() + "\n",
            "Print it again: elm_lsp config --markdown > docs/harnesses.md"
        );
    }

    #[test]
    fn the_plugin_of_claude_code_builds_and_starts_this_version() {
        let read = |file: &str| serde_json::from_str::<Value>(file).unwrap();
        let plugin = read(include_str!("../.claude-plugin/plugin.json"));
        assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
        let build = &plugin["hooks"]["SessionStart"][0]["hooks"][0]["command"];
        assert!(build.as_str().unwrap().starts_with("cargo build --release"));

        let servers = read(include_str!("../.mcp.json"));
        let program = "${CLAUDE_PLUGIN_ROOT}/target/release/elm_lsp";
        assert_eq!(servers["elr"]["command"], program);
        assert_eq!(servers["elr"]["args"][0], "mcp");
    }
}
