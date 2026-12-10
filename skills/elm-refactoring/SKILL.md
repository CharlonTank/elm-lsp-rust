---
name: elm-refactoring
description: Use the elm-lsp-rust tools (MCP server or command line) for all Elm code operations. Provides navigation, refactoring, diagnostics, and smart variant removal - prefer these over manual text edits.
---

# Elm Language Server Tools (elm-lsp-rust)

When working in an Elm project (has `elm.json`), use these tools instead of manual text search/replace or file edits.

## When to Use This Skill

Activate automatically when the user works with Elm code and needs to:
- **Navigate**: Go to definition, find references, get symbols
- **Refactor**: Rename symbols, move functions, rename/move files
- **Maintain types**: Add/remove variants, add/remove fields
- **Check code**: Get diagnostics, code actions, format

## Available Tools

The names below are the tools' own names. Your harness adds a prefix of its own, for example `mcp__plugin_elm-lsp-rust_elr__elm_definition` for the Claude Code plugin or `mcp__elm-lsp__elm_definition` for a server registered as `elm-lsp`.

Over MCP the server lists seven tools:

- `elm_rename`, `elm_move_function`, `elm_add_variant`, `elm_remove_variant` and `elm_remove_field` find the declaration by its name. Call them first, without reading the file: `{ "file_path": "/path/to/Types.elm", "old_name": "email", "newName": "mail" }`. Pass `type_name` for a field that several type aliases of the file declare, `kind` for a name that is both a function and a field, and `line` with `character` for a local name or a use.
- `elm_query` runs each read-only tool below as an action: `{ "action": "references", "params": { "file_path": "/path/to/File.elm", "line": 28, "character": 5 } }`.
- `elm_edit` runs `format`, `apply_code_action`, `rename_file`, `move_file` and `generate_erd` the same way.
- The action `help`, with `{ "action": "references" }` in its params, gives an action's arguments.

Every tool of this page also stays callable by its own name.

If your harness has no MCP client, run the same tools from a shell. Each argument becomes a flag, and `tools` lists them all:

```bash
node /path/to/elm-lsp-rust/mcp-wrapper/cli.mjs elm_references --file_path /path/to/File.elm --line 28 --character 5
```

---

### Code Intelligence

#### elm_definition
Go to where a symbol is defined.
```
file_path: "/path/to/File.elm"
line: 28        # 0-indexed
character: 5    # 0-indexed
```

#### elm_references
Find all references to a symbol across the project.
```
file_path: "/path/to/File.elm"
line: 28
character: 5
```

#### elm_symbols
List all symbols in a file (with pagination).
```
file_path: "/path/to/File.elm"
offset: 0      # optional, default 0
limit: 50      # optional, default 50
```

---

### Diagnostics & Code Actions

#### elm_diagnostics
Compile a file and the modules it imports, and get the file's errors. When the build stops on errors in other files, the answer lists them by file, line and title. Modules that import the file are not compiled. "No errors or warnings" for the project's entry module, such as `src/Main.elm`, means the project compiles. For any other file it covers that file and what it imports.
```
file_path: "/path/to/File.elm"
```

#### elm_code_actions
Get the code actions at the start of a range.
- On a bare name that nothing in the file brings (no binding, declaration or import), "Import name from Module" for each module that exposes it. The name goes into the file's import of that module, or a new import goes after the last one. A variant comes with its type, as `Type(..)`.
- On `Q.name` where no import is called `Q`, "Import Q", or "Import Some.Q as Q" for a module whose name ends in `.Q`.
- On the name of a declaration that its module does not expose, "Expose name"; for a custom type, "Expose Type" and "Expose Type(..)".
```
file_path: "/path/to/File.elm"
start_line: 28
start_char: 0
end_line: 28
end_char: 10
```

#### elm_apply_code_action
Apply a code action by its title.
```
file_path: "/path/to/File.elm"
start_line: 28
start_char: 0
end_line: 28
end_char: 10
action_title: "Expose newEvent"
```

#### elm_format
Format an Elm file using elm-format.
```
file_path: "/path/to/File.elm"
```

---

### Renaming

#### elm_rename_variant
Rename a custom type variant across all files.
```
file_path: "/path/to/File.elm"
line: 28
character: 0
old_name: "OldVariantName"   # REQUIRED: safety check
newName: "NewVariantName"
```

#### elm_rename_type
Rename a type across all files.
```
file_path: "/path/to/File.elm"
line: 28
character: 0
old_name: "OldTypeName"
newName: "NewTypeName"
```

#### elm_rename_function
Rename a function across all files. On a parameter, a name of a pattern or a function of a `let`, it renames that name, its uses within the declaration that binds it and the annotation of a `let` function. It refuses a new name that is bound where the old one is seen, or that is bound or used within its scope, since Elm forbids shadowing and the new name would hide the other value. A field of a record pattern, `{ by }`, takes the field's name and is not renamed this way.
```
file_path: "/path/to/File.elm"
line: 28
character: 0
old_name: "oldFunctionName"
newName: "newFunctionName"
```

#### elm_rename_field
Rename a record field across all files (type-aware). The variable that a record pattern such as `{ width }` binds is renamed with its uses. The rename is refused where the record has a field of the new name, or where a pattern's variable would take a name already in use there. The result names the extensible records `{ a | … }` that it left as they were, as their function is given records of the alias and of another type: compile, then decide for each.
```
file_path: "/path/to/File.elm"
line: 28
character: 0
old_name: "oldFieldName"
newName: "newFieldName"
```

---

### Moving Code

#### elm_move_function
Move a function from one module to another. The function's uses in the other modules follow it. An import that lists it by name, as in `import Utils exposing (greet)`, exposes it from the new module instead, and one that listed nothing else stays as `import Utils`. A use by a qualified name, `Utils.greet` or `U.greet`, takes the name that the file gives the new module, with an import of it where the file has none, and a bare use through `import Utils exposing (..)` gets the function exposed from an import of the new module. The target gets the imports that the function relies on, cut down to what it uses, and the function's names of the target lose their qualifier. What the function uses of its old module is imported from there, unless the old module still calls the function, and so imports it from the target, or reaches the target through its imports: the answer names what stays behind then, to move as well. A function that its old module still calls does not move into a target that imports the old module, directly or through other modules, as the import back would close a cycle: move its callers first, or pick another target. In the target, the function's uses lose their qualifier and its import of the old module stops listing the function. A move also reports success where a name it brings in and one in the target shadow each other, which the compiler refuses with SHADOWING: `f = 2` into a target with `x f = f 0`, or a function whose `let` binds `x` into a target with a top-level `x`. Run `elm_diagnostics` on the project's entry module afterwards and repair what it reports. In a package, the `@docs` lines of both modules stay as they were too, and only `elm make --docs=docs.json` reports them. In a module without imports, the only doc comment above the first declaration moves with that function when the function starts right below it, though the compiler reads the comment as the module's. The word `@docs` anywhere in it keeps it in the module, as in `{-| @docs a, b -}`, and so does a blank line below it, which `elm-format` writes there. `line` is any line of the function, from its type signature to the end of its body. A function in or right below lines that the parser cannot read stays where it is, and the answer names those lines: a syntax error, or a layout that `elm-format` does not write. Repair the error or run `elm_format` on the file, and repeat the call. A function also stays where its lines hold another declaration, because a type signature stands apart from its definition or a name is defined twice. Repair that first.
```
file_path: "/path/to/Source.elm"
line: 28
function_name: "myFunction"
target_module: "/path/to/Target.elm"
```

#### elm_rename_file
Rename an Elm file and update module declaration + all imports. The new name is a file name without a directory, and it must be a module name: `NewName.elm`, not `newName.elm`.
```
file_path: "/path/to/OldName.elm"
new_name: "NewName.elm"
```

#### elm_move_file
Move an Elm file to a new location and update everything. The module is named after its path below the source directory, so the target has to be in a source directory of `elm.json`, and every directory below it needs an upper-case name. A relative `target_path` starts at the project root, the directory with `elm.json`.
```
file_path: "/path/to/File.elm"
target_path: "src/Utils/File.elm"
```

#### elm_notify_file_changed
Notify LSP after external file rename/move.
```
old_path: "/path/to/Old.elm"
new_path: "/path/to/New.elm"
```

---

### Smart Variant Operations

#### elm_prepare_add_variant
Check what happens when adding a variant - shows case expressions needing branches.
```
file_path: "/path/to/Types.elm"
type_name: "MyType"
new_variant_name: "NewVariant"
```

Returns:
- `existingVariants`: current variants
- `caseExpressions`: all case expressions on this type
- `casesNeedingBranch`: count of cases without wildcards

#### elm_add_variant
Add a variant to a custom type and update all case expressions.
```
file_path: "/path/to/Types.elm"
type_name: "MyType"
new_variant_name: "NewVariant"
variant_args: "String Int"           # optional
branches: [                          # optional, per-case code
  "AddDebug",                        # Debug.todo
  { "AddCode": "someExpression" },   # custom code
  { "AddCodeWithImports": { "imports": ["Module"], "code": "expr" } }
]
```

#### elm_prepare_remove_variant
Analyze a variant before removal - shows blocking vs auto-removable usages.
```
file_path: "/path/to/Types.elm"
line: 15
character: 4
variant_name: "MyVariant"   # optional safety check
```

Returns:
- `canRemove`: true if no blocking usages
- `blockingUsages`: constructor usages (replaced with Debug.todo)
- `patternUsages`: pattern matches (auto-removed)

#### elm_remove_variant
Remove a variant and auto-remove pattern match branches.
```
file_path: "/path/to/Types.elm"
line: 15
character: 4
variant_name: "MyVariant"   # REQUIRED
```

---

### Smart Field Operations

#### elm_prepare_remove_field
Check what happens when removing a field from a type alias.
```
file_path: "/path/to/Types.elm"
line: 15
character: 4
field_name: "myField"   # optional safety check
```

#### elm_remove_field
Remove a field from a type alias and update all usages. Accesses of the field and uses of the variable that a record pattern bound for it become `Debug.todo`. A call of the alias's record constructor loses the field's argument, and the constructor given as a value, as in `Decode.map3 Sketch …`, becomes a function that takes that argument and leaves it, `(\_ -> Sketch)`, so the decoder still decodes the field: take its decoder out by hand. Like `elm_rename_field`, the result names the extensible records `{ a | … }` that it left as they were, as their function is given records of the alias and of another type.
```
file_path: "/path/to/Types.elm"
line: 15
character: 4
field_name: "myField"   # REQUIRED
```

---

### Visualization

#### elm_generate_erd
Generate a Mermaid ERD diagram from a type alias.
```
file_path: "/path/to/Types.elm"
type_name: "BackendModel"
```

---

## Important Notes

- **Line/character positions are 0-indexed** in arguments. Locations in results have 1-indexed lines.
- **Pass absolute file paths.** A relative path resolves against the directory the server was started in. The one exception is `target_path` of `elm_move_file`, which starts at the project root.
- **One refactoring at a time per project.** The server runs the calls for a project in the order they arrive, so two renames sent together are safe. A second server on the same project is not.
- **A test file is not in the index until a tool is called on it.** A rename then reaches it. Call `elm_symbols` on the test files that use a symbol before you rename the symbol. This works with the MCP server, which keeps its language server between calls. From the command line every call starts a new one, so a rename there never reaches a file outside the source directories: update the tests yourself.
- **A copy of a module is no module until it has a name of its own.** A file that still declares the module of the file it was copied from is left alone by renames and by changes to a type, and a tool called on it is refused with both files named. Rename it with `elm_rename_file`, which rewrites its module line too. `elm_move_function` is the exception: it changes the import in every Elm file that lists the function, a copy included.
- **A name that several modules have.** `elm_definition` and `elm_references` follow the qualifier (`Other.helper`) and the file's imports to the module a name belongs to. `elm_rename_variant` and `elm_rename_field` tell a variant or a record alias by its module, and leave another module's `NoOp`, or the `title` of another module's `Model`, alone. `elm_add_variant` adds a branch only to a `case` whose branches start with the type's variants; a `case` over a tuple, or over another type that holds the variant (`Home Page.Home.NoOp ->`), gets none, so run `elm_diagnostics` on the project's entry module after it to see the branches it lacks.
- **A field rename can leave uses behind.** `elm_rename_field` follows a record's type through annotations, patterns, `let`s, what a function returns, record aliases and custom types, and through the annotated functions of the project and of its packages: a lambda or an accessor given to `List.map`, `Maybe.andThen` or a function of the project, pipelines, compositions, operators such as `++`, and the variants of the packages' custom types. A record written out takes the type that its place asks for, also beside `::` or `++`, and as what a function without an annotation gives where all its uses ask one type. A function without an annotation takes the type that all its uses give it, also in the modules that import it, and `{ a | width : Float }` the one alias that has all those fields, or, where several have them, the alias that every use of the function gives in its place, also within `List` or `Maybe`. A value that nothing types is changed only where one alias alone has the fields it uses, and `elm_remove_field` does the same. It reports success all the same. Run `elm_diagnostics` on the project's entry module afterwards and rename what it names.
- **Refactoring tools write to disk.** Read a file again before editing it further.
- **Always verify compilation** after refactoring, with `elm_diagnostics` on the project's entry module or with the project's build command
- **Lines with non-ASCII text before the symbol.** Columns are counted in bytes there, so a column in a result is larger than the count of characters. Pass it to a tool as the result gave it. A column you count yourself has to count UTF-8 bytes too. Edits land where they belong. `elm_diagnostics` prints the compiler's own line and column, which count from 1 and by characters.
- These tools read Elm's syntax and tell a function from a type, a variant or a field of the same name, which a text replace does not

## Why Use LSP Tools

| Manual Edit | LSP Tool |
|-------------|----------|
| Misses references | Finds the references in every source file of the project |
| Breaks qualified imports | Updates `Module.func` correctly |
| Renames a text wherever it stands | Renames a symbol of one kind, and is unsure only of a name that several modules have |
| Multiple file edits | Single operation |
| Error-prone | One call, and `elm_diagnostics` to verify it |
