# elm-lsp-rust

A fast Elm language server written in Rust, for coding agents. It gives an agent go to definition, find references, compiler diagnostics and project-wide refactorings as tools, over MCP or from the command line.

It is a stdio MCP server, so a harness with an MCP client can register it. [docs/harnesses.md](docs/harnesses.md) has the entry for Claude Code, OpenAI Codex, GitHub Copilot, Cursor, OpenCode, Gemini CLI, Google Antigravity, Cline, Goose, Pi and Oh My Pi. The Claude Code and Codex entries are tested in those harnesses. The other nine follow each harness's documentation and have not been run there. Aider, which has no MCP client, and any script can call the same tools through the command-line interface.

## Installation

### Any harness

```bash
git clone https://github.com/CharlonTank/elm-lsp-rust
cd elm-lsp-rust
node scripts/setup.mjs                      # builds the language server (needs cargo and Node.js 18+)
node mcp-wrapper/cli.mjs doctor             # checks the installation
node mcp-wrapper/cli.mjs config             # lists the harnesses
node mcp-wrapper/cli.mjs config <harness>   # prints where your harness keeps its MCP servers and the entry to add
```

[docs/harnesses.md](docs/harnesses.md) shows the entry for every harness. A harness that is not listed needs a stdio MCP server whose command is `node` and whose argument is the absolute path of `mcp-wrapper/index.mjs`.

You can also hand the job to your agent. Tell it to read [docs/agent-install.md](docs/agent-install.md) in the clone and follow it.

The server starts from any directory, and each tool finds the Elm project from the file it is given. One registration therefore serves every Elm project on the machine. Pass absolute file paths, because a relative path resolves against the directory the harness started the server in.

The skill in `skills/elm-refactoring` tells an agent when and how to use the tools. Copy it into the project's `.agents/skills/` directory, or `.claude/skills/` for Claude Code.

### Claude Code plugin

In Claude Code, run:

```bash
/plugin marketplace add CharlonTank/elm-lsp-plugin
/plugin install elm-lsp-rust@CharlonTank/elm-lsp-plugin
```

Then restart Claude Code.

#### How plugin distribution works

```
┌─────────────────────────────────────────────────────────────────┐
│                     elm-lsp-plugin                              │
│            (Marketplace Repository)                             │
│     https://github.com/CharlonTank/elm-lsp-plugin              │
│                                                                 │
│  .claude-plugin/marketplace.json                                │
│  └── plugins: [                                                 │
│        { name: "elm-lsp-rust",                                  │
│          source: "CharlonTank/elm-lsp-rust" }                   │
│      ]                                                          │
└─────────────────────────────────────────────────────────────────┘
                              │
                              │ references
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│                     elm-lsp-rust                                │
│              (This Repository - Plugin)                         │
│      https://github.com/CharlonTank/elm-lsp-rust               │
│                                                                 │
│  .claude-plugin/plugin.json ─► Plugin metadata                  │
│  src/                       ─► Rust LSP server                  │
│  mcp-wrapper/               ─► MCP server (bridges MCP↔LSP)     │
│  scripts/setup.mjs          ─► Builds Rust binary on install    │
└─────────────────────────────────────────────────────────────────┘
```

When you install via the marketplace:
1. Claude Code fetches plugin metadata from `elm-lsp-plugin/marketplace.json`
2. The marketplace points to this repository (`elm-lsp-rust`)
3. Claude Code clones this repo and runs `node scripts/setup.mjs` to build the Rust binary
4. The MCP wrapper (`mcp-wrapper/index.mjs`) becomes available as the MCP server `elr`, whose tools Claude Code names `mcp__plugin_elm-lsp-rust_elr__elm_definition` and so on

The plugin starts the server with `--elm-projects-only`, so its tools appear only in sessions opened in an Elm project.

## Command line

`mcp-wrapper/cli.mjs` runs one tool per call and prints its result. Each argument of the tool is a flag.

```bash
node mcp-wrapper/cli.mjs tools                 # list the tools, add --json for their arguments
node mcp-wrapper/cli.mjs elm_references --file_path src/Main.elm --line 10 --character 4
node mcp-wrapper/cli.mjs elm_rename_function --help
```

`--args '<json>'` passes all arguments as one JSON object. `--project-tools` works as it does for the server, see below. The exit status is 0 on success, 1 when the tool fails and 2 when the command line is wrong.

## Server options

Append these to the arguments of `mcp-wrapper/index.mjs` in your harness's config.

| Option | Effect |
|--------|--------|
| `--read-only` | Offers only `elm_query`, whose nine actions never edit a source file |
| `--project-tools` | Takes the compiler and `elm-format` from a project's `node_modules/.bin` when they are there. Only for projects you trust |
| `--elm-projects-only` | Exits at once unless the working directory, or a direct child of it, holds an `elm.json`. The harness then lists the server as not connected |
| `--http`, `--host`, `--port` | Serves over HTTP instead of stdio, see [Shared MCP server](#shared-mcp-server-manual-http). `--host` and `--port` need `--http` |

Every tool carries MCP annotations. `elm_query` is marked read-only, and so are the nine tools it runs: `elm_definition`, `elm_references`, `elm_symbols`, `elm_diagnostics`, `elm_code_actions`, `elm_notify_file_changed` and the three `elm_prepare_*` previews. The rest are marked as writing to disk, so a harness that reads annotations asks before it runs them. Read-only means that a tool edits no source file. `elm_diagnostics` still runs the compiler, which writes its cache to `elm-stuff/` and downloads packages it does not have yet.

Diagnostics build a Lamdera project with `lamdera` and any other project with `elm`. The compiler and `elm-format` are found on `PATH`. With `--project-tools`, a copy in the project's `node_modules/.bin` wins, so a project gets the versions it pins. That also lets a repository choose the program these tools run, and a harness may call `elm_diagnostics` without asking first. Turn it on only for code you trust.

The server starts one language server per Elm project on first use and stops it after ten idle minutes. Before each call the language server compares its index with the project on disk. It reads the source files that changed, and builds the index anew when `elm.json` did, so edits an agent made with its own tools are taken into account. While `elm.json`, a source file or a directory of source files cannot be read, every tool that asks the language server fails and says which one and why, because a refactoring would pass over what the index could not read. `elm_format` asks it nothing, and formats the file it is given all the same.

The index covers the source directories that `elm.json` lists, also one outside the project root such as `../shared`. A file in none of them, such as a test, joins the index when a tool is called on that file. The language server then follows it like the rest, also when it builds its index anew. Such a file is gone from the index again once the language server restarts, which it does after ten idle minutes. Until a tool is called on the file again, a rename does not reach it. From the command line every call starts a new language server, so a rename there never reaches a file outside the source directories.

Two files can declare one module: a copy of `Utils.elm` says `module Utils` until its first line is edited. The index keeps one file for each module name, the one whose path spells the name, `src/Utils.elm`. Below a source directory that is the compiler's rule too, so the other file is no module of the project. A rename, or a change to a type, leaves it alone, and a tool that is called on it says so and names both files. `elm_rename_file` and `elm_move_file` give it a name of its own, and `elm_diagnostics` and `elm_format` take it like any file. Two things are less tidy. A file in no source directory that declares the name of a module in one, such as `examples/Demo/Main.elm` beside `src/Main.elm`, compiles when the compiler is given its path, and the tools refuse it all the same. And `elm_move_function` works on the text of every Elm file below the project, so it changes the import in a copy as well.

A refactoring reads every file it changes, and checks that it may write each of them, before it writes the first. A file that cannot be read or written leaves the project as it was, and the error names the file. A file move also checks first that its two directories take the change. These are checks ahead of the work and no transaction: a disk that fills up half way still leaves a refactoring half done.

The calls for one project run one at a time, in the order they arrive, whether they come from one client or from several clients of an HTTP server. Two servers that work on the same project know nothing of each other, so do not let two of them refactor at once.

When the harness closes the server's input, the server answers the requests it has already received, stops its language servers and exits.

### Known limitations

- **Columns on lines with non-ASCII text.** The language server counts columns in bytes. On a line with a non-ASCII character before the symbol, a column in a result is larger than the count of characters by the extra bytes: in `"café " ++ formatName name`, `formatName` is at column 12 and not at 11. Pass a column to a tool as a result gave it. A column you count yourself has to count UTF-8 bytes too, so pass 12 for `formatName` there. Edits land where they belong, on such a line as on any other. `elm_diagnostics` is the exception: it prints the line and the column of the compiler's own report, which count from 1 and by characters.
- **Linked directories.** A directory below a source directory that is a link to another directory is not followed, though the compiler follows it. The modules behind it are not in the index, and a rename passes them over. A link to a single file is followed.
- **Source directories outside the project root.** A refactoring that starts inside the project changes the files in a directory such as `../shared` too. A call cannot name a file there itself, because the project is found from the path of the file a call names, and that path leads to no `elm.json`. Two projects that share such a directory are not kept from refactoring it at the same time.
- **What a moved function leaves behind.** `elm_move_function` moves the text of one function and points the imports that list it by name, as in `import Utils exposing (greet)`, at its new module. An import that listed nothing else stays as `import Utils`, which its file may no longer need. A use by a qualified name, `Utils.greet` or `U.greet`, takes the name that its file gives the new module, and the file gets an `import` of the new module where it has none. A bare use that comes from `import Utils exposing (..)` gets the function exposed from an import of the new module. The language server finds these uses, so a local name or a function of another module that has the same name stays as it was. In the new module, the uses of the function lose their qualifier, and its import of the old module stops listing the function. The new module gets the imports that the function relies on, cut down to what it uses: `import Types exposing (User)` for `greet : User -> String`, an alias as the function writes it, and a type with its variants where the function uses one. A name that the target imports from another module as well becomes ambiguous there, which the compiler refuses, and one that the target declares itself means the target's own there. The function's names of the new module lose their qualifier. The old module imports the function from the new one only where it still calls it, and the tool moves nothing where the new module imports the old one then, directly or through other modules, since that import would close a cycle. What the function uses of its old module is imported from there, and the old module exposes it, unless that import would close a cycle: the old module still calls the function, or reaches the new one through its imports. The answer then names what stays behind, to move as well. The tool refuses a target that declares the function's name already, but not one where a name of the target and one of the function shadow each other, which the compiler refuses as well: moving `f = 2` into a module that has `x f = f 0`, or a function whose `let` binds `x` into a module with a top-level `x`, reports success and leaves the target with a SHADOWING error. It also rewrites the import in a copy of a module, which the other refactorings leave alone. In a package, the `@docs` lines of both modules stay as they were, and only `elm make --docs` reads them. In a module without imports, the only doc comment above the first declaration moves with that function when the function starts right below it, though the compiler reads the comment as the module's. The word `@docs` anywhere in it keeps it in the module, as in `{-| @docs a, b -}`, and so does a blank line below it, which `elm-format` writes there. Run `elm_diagnostics` on the project's entry module afterwards, which compiles every module in use, and repair what it reports. For a package, run `elm make --docs=docs.json` as well, which writes that file.
- **A module's name in a comment or a string.** `elm_rename_file` and `elm_move_file` change the module's name wherever a file that imports the module writes it in front of a dot. They read text for that, so `Utils.greet` in a comment or a string of such a file becomes `Helpers.greet` along with the code.
- **A name that several modules have.** The tools tell a name by its module. Where `Aaa`, `Other` and `Utils` each have a `helper`, `elm_definition` at `Other.helper` gives the one of `Other`, and at a bare `helper` the one of the file's own module, or of the import that exposes it by name, or of one that exposes everything. At a name that the file binds itself, a parameter, a name of a pattern or a function of a `let`, it gives that binding, whatever another module declares, and `elm_references` gives the uses of that binding. `elm_references` of one of them lists its own uses. A name from a module that every file imports, as `identity` of `Basics` or `Cmd.none`, is that module's, before one that another module declares. A bare name that no module the file names declares is looked up by the name alone. `elm_rename_variant` renames a use where the file names the declaring module, by its name or an alias, or imports the variant's type with `(..)` or the module with `exposing (..)`, and leaves the `NoOp` that another page module declares alone. `elm_rename_field` tells a record alias by its module the same way, so of a `Model` with a `title` in two page modules it renames the one asked for. `elm_add_variant` writes a branch into each `case` whose branches take the type's variants apart at their top, named as that `case` names the others (`Page.Home.Reset ->`). A `case` over another type that holds the variant, as `Home Page.Home.NoOp ->`, or over a tuple, gets no branch, and the compiler names the one it lacks: run `elm_diagnostics` on the entry module after it.
- **Uses that a field rename leaves behind.** `elm_rename_field` and `elm_remove_field` tell a field by the type of its record. They follow that type through annotations, through the patterns of functions, `case` branches, `let`s and lambdas, through what a function returns, and through the record aliases and custom types of every module: `box.size.width`, `(sizeOf box).width`, `Square { width } -> width`, `{ width } = size`. They read the annotations of the packages that `elm.json` lists, so the type goes through the functions of the core and of the packages, their pipelines and compositions: `\{ width } -> width * 2` given to `List.map`, `boxes |> List.head |> Maybe.map .width`, `Dict.get id sizes |> Maybe.andThen (\size -> …)`, `.size >> .width`. They read operators through their `infix` declarations, so `(maybeFirst ++ others) |> List.head` has a type even where `maybeFirst` has none, and the variants of the packages' custom types, so `RemoteData.Success user` and `case … of Just ( box, _ ) ->` tell the record they hold. Where two branches or two calls of a `let` function give `Nothing` and `Just box`, the type is a `Maybe` of the box. A lambda or an accessor takes what its place asks of it, also as a field of a record that an annotation or a function's parameter types, such as `{ rows = boxes, view = \box -> … }`. A record that is written out has the type that its place asks for, and otherwise the one alias that has exactly its fields. Its place can be beside an operator, as in `{ title = title } :: entries`, where it is of the type of the elements of `entries`, or the value that a function without an annotation gives, which is of the type that every use of the function asks of it, where they all ask one. A function without an annotation takes the type of what every use gives it, where that is one type, and gives the type of its body: the uses in its `let`, in its module, and in the modules that import it where its module exposes it. An extensible record such as `{ a | width : Float }` stands for the one record alias that has all of its fields, where one alone has them. Where several have them, a function's parameter of that type, or a record of that kind within its type as in `List { a | width : Float }`, stands for the alias that every use of the function gives in its place, so that renaming `email` of `User` also renames it in `isAdmin : { a | role : Role, email : Email } -> Bool` and in its body when only `User`s are given to `isAdmin`. Where the uses give records of two aliases, the field is left as it was, and one of the two renames cannot compile. `elm_rename_field` and `elm_remove_field` then name each such record, `{ a | … }`, that they left as it was although a use of its function gives it the alias. Where they do not work that type out, as for a value that nothing types, they take the use only where one record alias alone has the fields that it names, so that a field of another alias is never changed. Otherwise they leave the use as it was and report success all the same. The project does not compile then, and `elm_diagnostics` on its entry module names each place that is left.
- **Lines the parser does not read.** The language server reads a file with tree-sitter-elm, which does not know every layout that the compiler accepts. One is a `case` in parentheses that close on the line of its last branch, which `elm-format` never writes. From such a declaration on, and around a syntax error in a file that is being edited, `elm_symbols` can lack declarations. `elm_move_function` does not move a function that such lines reach, or the first one below them. It names the lines, because it cannot tell where the function begins and ends. A function above them moves. Where a line of its body starts in the first column, the parser ends the function above that line, as the compiler does, and the rest of the body stays behind. `elm_format` lays out a file that compiles in a way the parser reads. The language server also pairs a type signature with a definition by their name, wherever in the file the two stand. Where a signature stands apart from its definition, or a file defines a name twice, `elm_symbols` gives that function the lines of the declarations in between. `elm_move_function` then moves nothing where `elm_symbols` lists one of those declarations, and takes along the ones it does not list: in `view : Int -> Int`, then `helper : Int` with no definition, then `view n = n`, moving `view` takes `helper : Int` with it. Where the signature stands below its definition, the tool moves nothing either, and names the line of the signature.
- **A build that takes longer than 30 seconds.** The wrapper waits 30 seconds for each answer of the language server, and the language server runs the compiler before it answers `elm_diagnostics`. A longer build, a first one that downloads packages for one, fails the call with an answer that says so, and the compiler goes on running. The MCP server keeps its language server, which answers no other call for that project until the compiler ends. The calls that wait in line behind the build and ask the language server fail one after the other, each after 30 seconds of its own, with an answer that says that the compiler of an earlier `elm_diagnostics` call is still running. `elm_format` asks the language server nothing and is answered in its turn, though a harness that gives up on a call sooner, as the MCP SDK's client does after 60 seconds, reports it as failed all the same. Make the call again once the build is done. The command line stops its language server when the command ends, and the compiler goes on in the background without it. A later command starts a language server of its own and is not held up. An `elm_diagnostics` among such commands starts a second compiler beside the first, so wait for the first one to end before you ask for diagnostics again.
- **Lines that end in CRLF.** A line that a tool adds ends in LF, also in a file whose lines end in CRLF. `elm_move_function` takes the lines of a function to the target with the line ends they had, so a function from such a file leaves lines that end in CRLF in a file whose lines end in LF. The lines that the tool adds around it, the import that it adds to the old module and the blank lines where the function stood end in LF. Both files still compile. `elm_add_variant`, and the import that `elm_apply_code_action` adds, break their lines with LF in the same way, and the file compiles as well. `elm_format` writes a whole file with LF.
- **Windows.** File paths and the setup script assume a POSIX system.

## Features

| Feature | Description |
|---------|-------------|
| **Go to Definition** | Jump to symbol definitions |
| **Find References** | All usages across workspace |
| **Rename** | Safe rename across all files (functions, types, variants, fields) |
| **Document Symbols** | List all symbols in a file |
| **Diagnostics** | Compiler errors via `elm make` / `lamdera make` |
| **Formatting** | Via `elm-format` |
| **Code Actions** | Import a name that nothing brings, expose a declaration |
| **Move Function** | Move function to another module with import updates |
| **File Rename/Move** | Rename or move Elm files with module/import updates |
| **Add Variant** | Add variant to custom type with auto case branch updates |
| **Remove Variant** | Smart union type variant removal |
| **Remove Field** | Remove field from type alias with usage updates |
| **ERD Generation** | Generate Mermaid diagrams from types |

### Smart type operations

**Add Variant**: Adds a variant and automatically inserts branches in all case expressions:
```elm
-- elm_add_variant with custom branch code for each case expression
type Route = HomeRoute | AboutRoute | NewRoute
-- All case expressions get new branches with your specified code
```

**Remove Variant**: Intelligently removes variants:
- Replaces constructor usages with `Debug.todo`
- Auto-removes pattern match branches
- Errors if removing the only variant

**Remove Field**: Removes fields from type aliases:
- Updates record literals, patterns, and field accesses
- Replaces field access with `Debug.todo`
- Takes the field's argument out of the record constructor's calls, `Sketch id size`, and makes the constructor given as a value, as in `Decode.map2 Sketch`, a function that leaves that argument: `(\_ -> Sketch)`

## MCP tools

The server lists seven tools, whose definitions take about 7 KB of a model's context, against 23 KB for the 22 tools it listed up to 0.3.68:

| Tool | Description |
|------|-------------|
| `elm_rename` | Rename a function, type, variant or record field across the project, or a local name |
| `elm_move_function` | Move a top-level function to another module |
| `elm_add_variant` | Add a variant to a custom type, with a branch in each case over it |
| `elm_remove_variant` | Remove a variant, its branches and its uses |
| `elm_remove_field` | Remove a field of a record type alias |
| `elm_query` | Run a read-only tool below as an action: `{ "action": "references", "params": { ... } }` |
| `elm_edit` | Run `elm_format`, `elm_apply_code_action`, `elm_rename_file`, `elm_move_file` or `elm_generate_erd` as an action |

The refactoring tools find the declaration by its name in the file they are given, so an agent can call them without reading the file first. `line` and `character` stay optional: they pick a local name or a use, and `type_name` or `kind` tell apart a name that the file declares more than once, such as a field of two type aliases. The action `help`, with `{ "action": "<action>" }` in its params, gives an action's description and arguments.

Each tool of the table below can still be called by its name, as over MCP before, and from the command line:

| Tool | Description |
|------|-------------|
| `elm_definition` | Go to definition |
| `elm_references` | Find all references |
| `elm_symbols` | List file symbols |
| `elm_diagnostics` | Get compiler errors for a file and what it imports |
| `elm_code_actions` | Imports for a name nothing brings, exposing for a declaration |
| `elm_apply_code_action` | Apply a code action |
| `elm_format` | Format file |
| `elm_rename_variant` | Rename a variant |
| `elm_rename_type` | Rename a type |
| `elm_rename_function` | Rename a function, or a local name within its declaration |
| `elm_rename_field` | Rename a record field |
| `elm_move_function` | Move function to module |
| `elm_rename_file` | Rename an Elm file |
| `elm_move_file` | Move an Elm file |
| `elm_notify_file_changed` | Notify LSP of external file changes |
| `elm_prepare_add_variant` | Check what adding a variant would affect |
| `elm_add_variant` | Add variant with auto case branch updates |
| `elm_prepare_remove_variant` | Check what removing a variant would affect |
| `elm_remove_variant` | Remove variant with auto pattern removal |
| `elm_prepare_remove_field` | Check what removing a field would affect |
| `elm_remove_field` | Remove field from type alias |
| `elm_generate_erd` | Generate Mermaid ERD from type |

## Building from source

```bash
cd elm-lsp-rust
cargo build --release --locked

# Binary at: target/release/elm_lsp
```

## Shared MCP server (manual HTTP)

Run one MCP server yourself and point multiple sessions to it.

```bash
node /path/to/elm-lsp-rust/scripts/setup.mjs
node /path/to/elm-lsp-rust/mcp-wrapper/index.mjs --http --host 127.0.0.1 --port 3333
```

Claude Code config example (in `~/.claude.json` or project `.mcp.json`):

```json
{
  "mcpServers": {
    "elm-lsp-rust": {
      "type": "http",
      "url": "http://127.0.0.1:3333/mcp"
    }
  }
}
```

Notes:
- Sessions share one language server per Elm project.
- Disable the stdio server entry to avoid duplicates.
- On a loopback address, which is the default, the server refuses a request whose `Host` or `Origin` names another site. That is how a web page in a browser on the same machine would reach it. On any other address it answers every client that can connect, and the tools write files, so bind it only on a network you trust.

## Architecture

```
elm-lsp-rust/
├── .claude-plugin/
│   └── plugin.json       # Plugin metadata for marketplace
├── src/
│   ├── main.rs           # Entry point
│   ├── server.rs         # LSP protocol (tower-lsp)
│   ├── workspace/        # Indexing, symbols, refactoring
│   ├── document.rs       # Single file representation
│   ├── parser.rs         # Tree-sitter parsing
│   └── diagnostics.rs    # Elm compiler integration
├── mcp-wrapper/          # Agent-facing layer (Node.js)
│   ├── tools.mjs         # The tools, defined once
│   ├── move-function.mjs # elm_move_function, by editing text
│   ├── index.mjs         # MCP server over stdio or HTTP
│   ├── cli.mjs           # Command-line interface
│   ├── doctor.mjs        # The checks of cli.mjs doctor
│   ├── lsp-client.mjs    # Runs the Rust binary, one per Elm project
│   ├── workspace.mjs     # Finds a file's project, writes edits
│   ├── errors.mjs        # ToolError, a failure the agent can act on
│   └── harnesses.mjs     # Registration for each harness
├── docs/                 # Harness configuration, agent install guide
├── scripts/
│   ├── setup.mjs         # Builds the language server
│   ├── install-hooks.mjs # Makes pre-commit.mjs the git pre-commit hook
│   └── pre-commit.mjs    # Runs every suite before a commit
├── skills/               # Agent skill
├── benchmarks/           # Agent refactorings with the server and without it
└── tests/                # Test suites
```

### Key design decisions

1. **Workspace Indexing**: Indexes all `.elm` files at startup for immediate cross-file operations
2. **Tree-sitter Parsing**: Fast, incremental, error-tolerant parsing
3. **Compiler Diagnostics**: Uses `elm make --report=json` for 100% accurate errors
4. **Evergreen Exclusion**: Skips `src/Evergreen/` migration files in refactoring

## Testing

```bash
# Once per clone: the suites' own dependencies
(cd tests && npm ci --ignore-scripts)

# Tools and language server, against the fixture and a real project
node tests/run_tests.mjs && node tests/test_meetdown_comprehensive.mjs

# MCP server, command line, harness configuration and the benchmark
node --test tests/*.test.mjs
```

The suites need `elm` 0.19.1 and `elm-format` on `PATH`, and Node.js 20.4 or newer, two major versions past what the server itself needs. The meetdown suite also needs `lamdera`. The benchmark's tests, which the last command runs with the others, need `git` and a `ps` that lists the machine's processes. They take a few minutes, and longer on a slow network, since the real compiler asks package.elm-lang.org again in each fresh checkout that they build.

Tests cover: definition, references, symbols, rename (functions, types, variants, fields), diagnostics, code actions, move function, file rename/move, add/remove variant, add/remove field, and ERD generation.

## Benchmark

`benchmarks/` measures what the tools are worth to an agent. It gives Claude Code the same Elm refactorings with the language server and without it, on codebases you choose, and compares how often the result is right, what it costs and how long it takes. See [benchmarks/README.md](benchmarks/README.md).

## Related

- [elm-lsp-plugin](https://github.com/CharlonTank/elm-lsp-plugin) - Marketplace that distributes this plugin
- [elm-language-server](https://github.com/elm-tooling/elm-language-server) - Original TypeScript LSP
- [tree-sitter-elm](https://github.com/elm-tooling/tree-sitter-elm) - Elm grammar
- [tower-lsp](https://github.com/ebkalderon/tower-lsp) - Rust LSP framework

## Issues

Report bugs at: https://github.com/CharlonTank/elm-lsp-rust/issues
