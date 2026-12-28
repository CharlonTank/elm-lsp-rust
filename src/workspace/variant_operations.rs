//! Variant operations for the Elm workspace.
//!
//! Contains functions for removing variants from custom types and
//! finding variant usages across the workspace.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use lsp_types::*;

use crate::failure::{refused, Failure, Outcome};
use super::brackets::call_of;
use super::listed_items::removal_from_others;
use super::move_function::collect_kind;
use super::resolve::{
    holder_of, split_qid, variant_names, Declared, ModuleUsesOfEach, Namespace, Target,
};
use super::variant_mentions::{mentions_in, name_of_declaration};
use super::{
    AddedVariant, Changes, DeclarationsByFile, PreparedVariant, RemovedVariant, VariantDecision,
    VariantPlace, VariantUsage, Workspace,
};
use crate::parser::{child_of_kind, range_of, to_position};
use crate::symbol::SymbolKind;

impl Workspace {
    /// Remove a variant from a custom type. Where the tool cannot make the
    /// removal right, it changes no file and says why.
    pub fn remove_variant(
        &self,
        uri: &Url,
        type_name: &str,
        variant_name: &str,
    ) -> Outcome<RemovedVariant> {
        let removal = self
            .plan_variant_removal(uri, type_name, variant_name)
            .or_else(|reason| refused(format!("No file was changed. {reason}")))?;

        let mut parts = vec![format!("Removed variant '{}'", variant_name)];
        if !removal.replaced.is_empty() {
            parts.push(format!(
                "replaced {} constructor usage(s) with Debug.todo",
                removal.replaced.len()
            ));
        }
        if !removal.removed.is_empty() {
            parts.push(format!(
                "removed {} pattern match branch(es)",
                removal.removed.len()
            ));
        }
        if !removal.redundant.is_empty() {
            parts.push(format!(
                "removed {} branch(es) that would match nothing: {}",
                removal.redundant.len(),
                removal
                    .redundant
                    .iter()
                    .map(|branch| format!("{}:{}", branch.module_name, branch.line + 1))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let mut changes = removal.changes;
        Self::sort_edits_reverse(&mut changes);
        Ok(RemovedVariant {
            message: parts.join(", "),
            changes,
        })
    }

    /// The edits that remove a variant, and the places they change. The
    /// variant leaves its type's declaration with the bar or the equals
    /// sign in front of it and every line of its arguments. A branch whose
    /// pattern names it can no longer match and goes, with what its body
    /// holds. Every other use becomes Debug.todo, an application together
    /// with its arguments. A branch that would then match nothing that the
    /// branches above it do not, which Elm reports as redundant, goes too.
    /// The places come from the syntax tree and the resolver, so a comment,
    /// a string, a namesake and a layout over several lines mislead neither.
    /// Where the tool cannot make the removal right it refuses, with the
    /// reason and the place.
    pub fn plan_variant_removal(
        &self,
        uri: &Url,
        type_name: &str,
        variant_name: &str,
    ) -> Outcome<VariantRemoval> {
        let source_module = self.get_module_name_from_uri(uri);
        let Some((tree, content)) = self.parse_uri(uri.as_str()) else {
            return refused(format!("{} cannot be read", uri.path()));
        };
        let variants = match type_declaration(&tree, &content, type_name) {
            Some(declaration) => variant_names(declaration, &content),
            None => Vec::new(),
        };
        let Some(removed) = variants.iter().position(|v| v == variant_name) else {
            return refused(format!(
                "{} declares no type {} with a variant {}",
                source_module, type_name, variant_name
            ));
        };
        if variants.len() < 2 {
            return refused("Cannot remove the only variant from a type");
        }
        let remaining: Vec<String> = variants
            .iter()
            .filter(|name| *name != variant_name)
            .cloned()
            .collect();
        let variant = TypeVariant {
            type_name,
            variants: &variants,
            removed,
            remaining: &remaining,
        };

        let per_module = self.map_uses_of_each(&constructors(&source_module, &variants), |module| {
            let mut local = VariantRemoval::default();
            let home = module.module_name == source_module;
            self.removal_in_module(module, &variant, home, &mut local)
                .map(|edits| (module.uri.clone(), edits, local))
        })?;
        let mut removal = VariantRemoval::default();
        for item in per_module {
            let (mod_uri, edits, local) = item?;
            removal.replaced.extend(local.replaced);
            removal.removed.extend(local.removed);
            removal.redundant.extend(local.redundant);
            if !edits.is_empty() {
                removal.changes.insert(mod_uri, edits);
            }
        }
        if !removal.changes.contains_key(uri) {
            return refused(format!(
                "the declaration of {} in {} was not found",
                type_name, source_module
            ));
        }
        Ok(removal)
    }

    /// The edits of the removal in one module, which names a variant of the
    /// type. The places it changes go to `removal`.
    fn removal_in_module(
        &self,
        module: &ModuleUsesOfEach,
        variant: &TypeVariant,
        home: bool,
        removal: &mut VariantRemoval,
    ) -> Result<Vec<TextEdit>, String> {
        let content = &*module.source;
        let root = module.tree.root_node();
        let place = |node: tree_sitter::Node| {
            let path = module.uri.to_file_path().unwrap_or_default();
            self.place(&path, &range_of(node))
        };
        let removed_name = &variant.variants[variant.removed];

        // The constructors in patterns that are the type's variants, by where
        // their names begin, and the uses of the removed one
        let (value_uses, pattern_uses) = uses_in(module);
        let in_patterns: HashMap<usize, String> = pattern_uses
            .iter()
            .map(|(index, name)| (name.start_byte(), variant.variants[*index].clone()))
            .collect();
        let of_removed = |(index, _): &&(usize, _)| *index == variant.removed;

        // Each pattern that names the variant has to be the pattern of a
        // branch. Elsewhere it would take the type apart, which Elm does not
        // allow for a type with another variant.
        let mut doomed: HashSet<usize> = HashSet::new();
        for (_, qid) in pattern_uses.iter().filter(of_removed) {
            let Some(branch) = branch_of(*qid) else {
                return Err(format!(
                    "at {} a pattern outside a case names {}, and no branch can go for it",
                    place(*qid),
                    removed_name
                ));
            };
            doomed.insert(branch.id());
        }

        let mut edits = Vec::new();
        if home {
            let edit = type_declaration(&module.tree, content, variant.type_name)
                .and_then(|declaration| variant_removal_edit(declaration, content, removed_name))
                .ok_or_else(|| format!("the declaration of {} was not found", variant.type_name))?;
            edits.push(edit);
        }

        // The cases whose patterns name a variant of the type, which are the
        // ones where a branch can go. Those inside a branch that goes, go with it.
        let mut cases = Vec::new();
        collect_kind(root, "case_of_expr", &mut cases);
        let mut gone: Vec<tree_sitter::Node> = Vec::new();
        for case in cases {
            if gone.iter().any(|branch| contains_node(*branch, case)) {
                continue;
            }
            let mut cursor = case.walk();
            let branches: Vec<tree_sitter::Node> =
                case.children_by_field_name("branch", &mut cursor).collect();
            let names_one = branches
                .iter()
                .filter_map(|branch| branch.child_by_field_name("pattern"))
                .any(|pattern| names_one(pattern, &in_patterns));
            if !names_one {
                continue;
            }
            let mut kept: Vec<Vec<Pat>> = Vec::new();
            let mut going = Vec::new();
            for (index, branch) in branches.iter().enumerate() {
                if doomed.contains(&branch.id()) {
                    going.push(index);
                    removal.removed.push(self.usage_of(module, *branch));
                    continue;
                }
                let Some(pattern) = branch.child_by_field_name("pattern") else {
                    return Err(format!("the branch at {} has no pattern", place(*branch)));
                };
                let row = vec![read_pattern(
                    pattern,
                    module,
                    &in_patterns,
                    variant.remaining,
                )];
                let Some(usefulness) = usefulness(&kept, &row) else {
                    return Err(format!(
                        "the case at {} has too many branches to tell which of them still match a value once {} is gone",
                        place(case),
                        removed_name
                    ));
                };
                match usefulness {
                    (true, _) => kept.push(row),
                    (false, false) => {
                        going.push(index);
                        removal.redundant.push(self.usage_of(module, *branch));
                    }
                    (false, true) => {
                        return Err(format!(
                            "the branch at {} may match nothing once {} is gone, which Elm reports, and this tool cannot tell",
                            place(*branch),
                            removed_name
                        ))
                    }
                }
            }
            if going.is_empty() {
                continue;
            }
            if going.len() == branches.len() {
                return Err(format!(
                    "every branch of the case at {} matches {}, so nothing would be left of it",
                    place(case),
                    removed_name
                ));
            }
            for index in &going {
                gone.push(branches[*index]);
            }
            edits.extend(branch_removal_edits(&branches, &going, content).map_err(|branch| {
                format!(
                    "the branch at {} shares its line with other code, which this tool cannot take it out of",
                    place(branches[branch])
                )
            })?);
        }

        // Every other use of the variant becomes Debug.todo. An application
        // goes with its arguments, which can hold another use.
        let mut replaced: Vec<tree_sitter::Node> = Vec::new();
        for (_, name) in value_uses.iter().filter(of_removed) {
            let value = name.parent().unwrap_or(*name);
            if gone.iter().any(|branch| contains_node(*branch, value)) {
                continue;
            }
            replaced.push(call_of(value).unwrap_or(value));
        }
        let outermost: Vec<tree_sitter::Node> = replaced
            .iter()
            .filter(|node| {
                !replaced
                    .iter()
                    .any(|other| other.id() != node.id() && contains_node(*other, **node))
            })
            .copied()
            .collect();
        for node in outermost {
            let todo = format!("Debug.todo \"FIXME: Variant Removal: {}\"", removed_name);
            // Brackets around the use hold the call already
            let bracketed = node
                .parent()
                .is_some_and(|parent| parent.kind() == "parenthesized_expr");
            edits.push(TextEdit {
                range: range_of(node),
                new_text: if bracketed {
                    todo
                } else {
                    format!("({})", todo)
                },
            });
            removal.replaced.push(self.usage_of(module, node));
        }

        // Two edits that overlap would mangle the file. The places above are
        // apart by construction, and this keeps it so.
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        if let Some(pair) = edits
            .windows(2)
            .find(|pair| pair[1].range.start < pair[0].range.end)
        {
            return Err(format!(
                "two of its edits in {} overlap at line {}, which this tool does not make",
                module.module_name,
                pair[1].range.start.line + 1
            ));
        }
        Ok(edits)
    }

    /// A place that the removal changes, as the preview lists it
    fn usage_of(&self, module: &ModuleUsesOfEach, node: tree_sitter::Node) -> VariantUsage {
        let line = range_of(node).start.line;
        VariantUsage {
            line,
            context: module
                .source
                .lines()
                .nth(line as usize)
                .map(|line| line.trim().to_string())
                .unwrap_or_default(),
            function_name: self
                .modules
                .get(&module.module_name)
                .into_iter()
                .flat_map(|module| &module.symbols)
                .filter(|symbol| symbol.kind == SymbolKind::Function)
                .find(|symbol| (symbol.range.start.line..=symbol.range.end.line).contains(&line))
                .map(|symbol| symbol.name.clone()),
            module_name: module.module_name.clone(),
        }
    }

    // ========================================================================
    // Add Variant Operations
    // ========================================================================

    /// How a module writes a new variant of a type of `home` where the others
    /// stand bare
    fn beside_bare_ones(
        &self,
        declared: &BTreeMap<String, Declared>,
        module: &ModuleUsesOfEach,
        home: &str,
        variant: &str,
    ) -> BesideBare {
        let namespace = Namespace::Constructor;
        let module = &self.modules[&module.module_name];
        let is_home = module.module_name == home;
        if is_home || self.is_free_in(declared, module, home, namespace, variant) {
            return BesideBare::Bare;
        }
        let names = [(namespace, variant)];
        match self.qualifier_in(declared, &module.imports, home, &names) {
            Some(qualifier) => BesideBare::Qualified(qualifier.to_string()),
            None => BesideBare::Ambiguous,
        }
    }

    /// What there is to do for another variant of a type, and why it cannot get
    /// one of this name
    pub fn prepare_add_variant(
        &self,
        uri: &Url,
        type_name: &str,
        new_variant_name: &str,
    ) -> Outcome<PreparedVariant> {
        let Ok(path) = uri.to_file_path() else {
            return refused("Invalid URI");
        };
        let Some(module) = self.find_module_by_path(&path) else {
            return refused("Module not found");
        };
        // The type as the client has it, which the edits are made to: on disk, or in a draft
        let Some((tree, content)) = self.parse_uri(uri.as_str()) else {
            return refused(format!("Cannot read {}", path.display()));
        };
        let Some(declaration) = type_declaration(&tree, &content, type_name) else {
            return refused(format!("Type '{}' not found in module", type_name));
        };

        let existing_variants = variant_names(declaration, &content);
        if existing_variants.iter().any(|name| name == new_variant_name) {
            return refused(format!(
                "Variant '{}' already exists in type '{}'",
                new_variant_name, type_name
            ));
        }
        // No other type of the module can have a constructor of its name
        if let Some(clash) = module_constructor_clash(&tree, &content, type_name, new_variant_name)
        {
            return refused(clash);
        }
        let declared = self.all_declarations();
        let home = module.module_name.as_str();
        let of_type = constructors(home, &existing_variants);
        let conflict = of_type
            .first()
            .map(|beside| self.new_variant_conflict(&declared, beside, new_variant_name));
        if let Some(reason) = conflict.transpose()?.flatten() {
            return refused(reason);
        }

        // The places come in the order of the files' paths and of the cases in
        // each file, so that the index of a branch's code means the same case
        // on every start of the server
        let mut extended = existing_variants.clone();
        extended.push(new_variant_name.to_string());
        let per_module = self.map_uses_of_each(&of_type, |module| {
            let mut cases = Vec::new();
            let mut unhandled = Vec::new();
            let beside = self.beside_bare_ones(&declared, module, home, new_variant_name);
            cases_in_module(module, &extended, &beside, &mut cases, &mut unhandled);
            // Elm calls the type of its messages so
            let of_messages = type_name.ends_with("Msg");
            let mentions = mentions_in(module, home, &extended, of_messages);
            (cases, unhandled, module.uri.clone(), mentions)
        })?;
        let mut prepared = PreparedVariant {
            existing_variants,
            case_expressions: Vec::new(),
            unhandled: Vec::new(),
            mentions: Vec::new(),
            passed_over: BTreeMap::new(),
            given: BTreeMap::new(),
        };
        for (cases, unhandled, uri, mentions) in per_module {
            prepared.case_expressions.extend(cases);
            prepared.unhandled.extend(unhandled);
            prepared.mentions.extend(mentions.decisions);
            if !mentions.given.is_empty() {
                let given = Vec::from_iter(mentions.given);
                prepared.given.insert(uri.clone(), given);
            }
            if !mentions.passed_over.is_empty() {
                let passed_over = Vec::from_iter(mentions.passed_over);
                prepared.passed_over.insert(uri, passed_over);
            }
        }
        Ok(prepared)
    }

    /// Find the position where new imports should be inserted in a file:
    /// the line below the last import, or below the module declaration.
    /// Both come from the parse tree, so an import that spans several lines
    /// and a line in a comment that reads like one are no trouble.
    fn find_import_insertion_point(&self, uri: &Url) -> Option<Position> {
        let (tree, _) = self.parse_uri(uri.as_str())?;
        let root = tree.root_node();
        let mut cursor = root.walk();
        let last_clause = root
            .children(&mut cursor)
            .filter(|child| matches!(child.kind(), "module_declaration" | "import_clause"))
            .last();
        Some(Position {
            line: last_clause.map_or(0, |clause| code_end(clause).row as u32 + 1),
            character: 0,
        })
    }

    /// The number of arguments in the text of a variant's arguments, as in
    /// 2 for "Int (List String)", or `None` where it does not read as them
    fn argument_count(&self, arguments: &str) -> Option<usize> {
        let source = format!("type T\n    = V {}\n", arguments);
        let tree = self.parser.parse(&source)?;
        if tree.root_node().has_error() {
            return None;
        }
        let declaration = type_declaration(&tree, &source, "T")?;
        let mut cursor = declaration.walk();
        let variants: Vec<tree_sitter::Node> = declaration
            .children(&mut cursor)
            .filter(|child| child.kind() == "union_variant")
            .collect();
        match variants.as_slice() {
            [variant] => Some(code_children(*variant).len() - 1),
            _ => None,
        }
    }

    /// Add a new variant to a custom type and update all case expressions
    /// If `branches` is provided, each element corresponds to the case expression at that index.
    /// When branches is provided, must match exact count of cases needing branches.
    /// `leave_unhandled` goes on where a place needs a branch that this tool cannot
    /// write, for a caller that has the compiler name those.
    pub fn add_variant(
        &self,
        uri: &Url,
        type_name: &str,
        new_variant_name: &str,
        variant_args: Option<&str>,
        branches: Option<&[super::BranchConfig]>,
        leave_unhandled: bool,
    ) -> Outcome<AddedVariant> {
        let prep = self.prepare_add_variant(uri, type_name, new_variant_name)?;
        // A wrong branch would break the build where the compiler reports
        // nothing but the missing case, so the tool writes all or nothing
        if !prep.unhandled.is_empty() && !leave_unhandled {
            return refused(format!(
                "No file was changed. {} place(s) need a branch for {} that this tool cannot write: {}. Add the variant and these branches by hand.",
                prep.unhandled.len(),
                new_variant_name,
                prep.unhandled.join("; ")
            ));
        }

        // Each argument of the variant takes a wildcard in a pattern
        let variant_args = variant_args.map(str::trim).filter(|args| !args.is_empty());
        let arity = match variant_args {
            None => 0,
            Some(args) => match self.argument_count(args) {
                Some(count) => count,
                None => {
                    return refused(format!(
                        "variant_args '{}' do not read as the arguments of one variant, such as 'Int (List String)'",
                        args
                    ))
                }
            },
        };

        let needed = prep.needing_branch().count();
        if let Some(given) = branches.map(<[_]>::len).filter(|given| *given != needed) {
            let cases = prep.needing_branch().enumerate();
            let cases = cases
                .map(|(index, case)| format!("\n  [{index}] {}: {}", case.module_name, case.context));
            return refused(format!(
                "Wrong number of branches: got {given} but exactly {needed} case expression(s) need branches. Use elm_prepare_add_variant to see which cases need code.\n\n\
                 Prepare info (casesNeedingBranch: {needed}):{}",
                cases.collect::<String>()
            ));
        }

        let (tree, content) = self
            .parse_uri(uri.as_str())
            .ok_or_else(|| Failure::from(format!("Cannot read the file of {}", type_name)))?;
        let declaration = type_declaration(&tree, &content, type_name)
            .ok_or_else(|| Failure::from("Could not find type definition"))?;

        // Build the changes
        let mut changes = Changes::new();

        // 1. Add the new variant after the last existing variant
        let variant_text = match variant_args {
            Some(args) => format!("{} {}", new_variant_name, args),
            None => new_variant_name.to_string(),
        };
        let variant_edit = new_variant_edit(declaration, &content, &variant_text)
            .ok_or_else(|| Failure::from(format!("Could not find the variants of {}", type_name)))?;
        changes.entry(uri.clone()).or_default().push(variant_edit);

        // 2. Add branches to case expressions that don't have wildcards
        // Also collect imports per file for later
        let mut branches_added = 0;
        let mut imports_by_file: HashMap<Url, BTreeSet<&String>> = HashMap::new();
        let default_todo = format!("Debug.todo \"Handle {}\"", new_variant_name);

        for (index, case_info) in prep.needing_branch().enumerate() {
            let config = branches.and_then(|branches| branches.get(index));
            let branch_body = config
                .and_then(|config| config.code())
                .unwrap_or(&default_todo);
            if let Some(config) = config {
                imports_by_file
                    .entry(case_info.uri.clone())
                    .or_default()
                    .extend(config.imports());
            }

            // Build the new branches, one for each place of the variant
            // in the case's patterns. They all take the case's code.
            let branch_text: String = case_info
                .patterns
                .iter()
                .map(|pattern| {
                    format!(
                        "\n\n{}{} ->\n{}    {}",
                        case_info.indentation,
                        pattern.with(new_variant_name, arity),
                        case_info.indentation,
                        branch_body
                    )
                })
                .collect();
            let edits = changes.entry(case_info.uri.clone()).or_default();
            edits.push(TextEdit::new(case_info.insert_range, branch_text));
            branches_added += case_info.patterns.len();
        }

        // 3. Add imports to files, each once
        let mut imports_added = 0;
        for (file_uri, imports) in imports_by_file {
            if imports.is_empty() {
                continue;
            }
            if let Some(import_pos) = self.find_import_insertion_point(&file_uri) {
                changes.entry(file_uri).or_default().push(TextEdit {
                    range: Range::new(import_pos, import_pos),
                    new_text: imports.iter().map(|i| format!("import {}\n", i)).collect(),
                });
                imports_added += 1;
            }
        }

        // Sort edits in reverse order
        Self::sort_edits_reverse(&mut changes);

        let has_custom_code = branches
            .map(|b| b.iter().any(|c| c.code().is_some()))
            .unwrap_or(false);
        let import_suffix = if imports_added > 0 {
            format!(", added imports to {} file(s)", imports_added)
        } else {
            String::new()
        };

        let branches_text = if branches_added > 0 {
            let filled_with = if has_custom_code {
                "custom code"
            } else {
                "Debug.todo"
            };
            format!(
                "and added {} case branch(es) with {}",
                branches_added, filled_with
            )
        } else {
            "(all case expressions have wildcards)".to_string()
        };
        let message = format!(
            "Added variant '{}' to '{}' {}{}",
            new_variant_name, type_name, branches_text, import_suffix
        );

        let is_test_file = self.is_test();
        let is_test = |uri: &Url| uri.to_file_path().is_ok_and(|path| is_test_file(&path));
        let (for_tests, decisions): (Vec<_>, Vec<_>) =
            variant_decisions(&prep, new_variant_name, arity)
                .into_iter()
                .partition(|decision| is_test(&decision.uri));
        let mut in_tests = DeclarationsByFile::new();
        for VariantDecision {
            uri, declaration, ..
        } in for_tests
        {
            let names = in_tests.entry(uri).or_default();
            if !names.contains(&declaration) {
                names.push(declaration);
            }
        }
        let (mut passed_over, mut given) = (prep.passed_over, prep.given);
        passed_over.retain(|uri, _| !is_test(uri));
        given.retain(|uri, _| !is_test(uri));
        Ok(AddedVariant {
            message,
            changes,
            decisions,
            in_tests,
            passed_over,
            given,
            unhandled: prep.unhandled,
        })
    }
}

/// What the compiler will not ask about once the type has the new variant. The
/// places of one declaration stay together. The declarations with a place that
/// names several variants come first, as most of what gets forgotten is there,
/// then those with a branch that takes the new one unasked. An expression that
/// names one variant is seldom about the others.
fn variant_decisions(
    prep: &PreparedVariant,
    new_variant_name: &str,
    arity: usize,
) -> Vec<VariantDecision> {
    let taken = prep.case_expressions.iter().filter_map(|case| {
        let taken_by = case.taken_by.as_ref()?;
        Some(VariantDecision {
            uri: case.uri.clone(),
            declaration: taken_by.declaration.clone(),
            at: taken_by.at,
            place: VariantPlace::TakenBy {
                patterns: taken_by.patterns.clone(),
                indentation: case.indentation.clone(),
                own_pattern: taken_by
                    .own
                    .as_ref()
                    .map(|own| own.with(new_variant_name, arity)),
                partly: !case.has_wildcard,
            },
        })
    });
    let mut decisions: Vec<_> = prep.mentions.iter().cloned().chain(taken).collect();
    if arity > 0 {
        // Nothing is known of what it holds
        for decision in &mut decisions {
            if let VariantPlace::Names { with_it, .. } = &mut decision.place {
                *with_it = None;
            }
        }
    }
    let mut ranks: HashMap<(Url, String), usize> = HashMap::new();
    for decision in &decisions {
        let rank = match &decision.place {
            VariantPlace::Names { variants, .. } if variants.len() == 1 => 2,
            VariantPlace::TakenBy { .. } => 1,
            _ => 0,
        };
        let of_declaration = ranks
            .entry((decision.uri.clone(), decision.declaration.clone()))
            .or_insert(rank);
        *of_declaration = rank.min(*of_declaration);
    }
    decisions.sort_by_cached_key(|decision| {
        let declaration = (decision.uri.clone(), decision.declaration.clone());
        (ranks[&declaration], declaration.0, decision.at)
    });
    decisions
}

/// The variants of a type of the module, as the resolver looks for them
fn constructors<'a>(module: &'a str, variants: &'a [String]) -> Vec<Target<'a>> {
    variants
        .iter()
        .map(|name| Target {
            module,
            name,
            namespace: Namespace::Constructor,
        })
        .collect()
}

/// The places of a module that use a variant as a value, and those that name
/// one in a pattern, each with the index of the variant
pub(super) type Uses<'t> = Vec<(usize, tree_sitter::Node<'t>)>;

pub(super) fn uses_in<'t>(module: &'t ModuleUsesOfEach) -> (Uses<'t>, Uses<'t>) {
    module
        .places
        .iter()
        .filter(|(_, _, is_declaration)| !is_declaration)
        .filter_map(|(index, range, _)| Some((*index, holder_of(&module.tree, range)?)))
        .partition(|(_, name)| {
            name.parent()
                .is_some_and(|holder| holder.kind() == "value_expr")
        })
}

/// One step from a pattern into a part of it: the part at `index` of a
/// tuple of `arity` items, or of the arguments of the variant written `name`
#[derive(Clone, PartialEq)]
struct Step {
    name: Option<String>,
    arity: usize,
    index: usize,
}

/// How a module has to write a new variant where it has the others of the type bare
enum BesideBare {
    Bare,
    /// By this qualifier, as its bare name is another one there
    Qualified(String),
    /// Not at all: with each qualifier it is another one as well
    Ambiguous,
}

/// The case expressions in one module that branch on the variants, the last of
/// which is new. Each gets the patterns of the branches that the new variant
/// needs. A case where this tool cannot tell those, and a pattern outside a
/// case that takes the type apart, go to `unhandled`.
fn cases_in_module(
    module: &ModuleUsesOfEach,
    variants: &[String],
    beside_bare: &BesideBare,
    cases: &mut Vec<super::CaseExpressionInfo>,
    unhandled: &mut Vec<String>,
) {
    let content = &*module.source;
    let line_of = |node: tree_sitter::Node| {
        let line = content.lines().nth(node.start_position().row);
        line.unwrap_or("").trim().to_string()
    };
    let place = |node: tree_sitter::Node| {
        format!(
            "{}:{} `{}`",
            module.module_name,
            node.start_position().row + 1,
            line_of(node)
        )
    };
    let (_, pattern_uses) = uses_in(module);
    let in_patterns: HashMap<usize, String> = pattern_uses
        .iter()
        .map(|(index, name)| (name.start_byte(), variants[*index].clone()))
        .collect();

    let mut case_nodes = Vec::new();
    collect_kind(module.tree.root_node(), "case_of_expr", &mut case_nodes);
    for case_node in case_nodes {
        let mut cursor = case_node.walk();
        let branches: Vec<tree_sitter::Node> = case_node
            .children_by_field_name("branch", &mut cursor)
            .collect();
        let patterns: Vec<tree_sitter::Node> = branches
            .iter()
            .filter_map(|branch| branch.child_by_field_name("pattern"))
            .collect();

        // Each path to a place of the variants, with the index of a pattern that has it
        let mut paths = Vec::new();
        let mut found_in = Vec::new();
        let mut tellable = true;
        for (index, pattern) in patterns.iter().enumerate() {
            tellable &= variant_paths(*pattern, content, &in_patterns, &mut Vec::new(), &mut paths);
            found_in.resize(paths.len(), index);
        }
        for (_, qualifier) in paths.iter_mut().filter(|(_, it)| it.is_none()) {
            match beside_bare {
                BesideBare::Bare => {}
                BesideBare::Qualified(by) => *qualifier = Some(by.clone()),
                BesideBare::Ambiguous => tellable = false,
            }
        }
        let Some(last_branch) = branches.last().filter(|_| !paths.is_empty() || !tellable) else {
            continue;
        };

        let mut new_patterns = Vec::new();
        let mut rows: Vec<Vec<Pat>> = patterns
            .iter()
            .map(|pattern| vec![read_pattern(*pattern, module, &in_patterns, variants)])
            .collect();
        // The patterns of those branches with the new variant in the place of theirs
        let mut wanted: Vec<Pat> = Vec::new();
        for ((path, _), index) in paths.iter().zip(&found_in) {
            let row = with_new_variant(&rows[*index][0], path, variants);
            if !wanted.contains(&row) {
                wanted.push(row);
            }
        }
        let taking: Vec<usize> = match wanted.is_empty() {
            true => patterns
                .iter()
                .position(|pattern| is_catch_all(*pattern))
                .into_iter()
                .collect(),
            false => branches_that_take(&wanted, &rows),
        };
        let own = paths.first();
        let own = own.map(|(path, qualifier)| branch_pattern(path, qualifier.clone()));
        if !patterns.iter().any(|pattern| is_catch_all(*pattern)) {
            for ((path, qualifier), index) in paths.iter().zip(found_in) {
                let row = vec![with_new_variant(&rows[index][0], path, variants)];
                match usefulness(&rows, &row) {
                    Some((true, _)) => {
                        rows.push(row);
                        new_patterns.push(branch_pattern(path, qualifier.clone()));
                    }
                    Some((false, false)) => {}
                    _ => tellable = false,
                }
            }
            if !tellable {
                unhandled.push(place(case_node));
                continue;
            }
        }

        // The new branches go below the last one, lined up with it, and
        // below a comment at the end of its last line
        let at = to_position(behind_the_line_comment(code_end(*last_branch), content));
        cases.push(super::CaseExpressionInfo {
            uri: module.uri.clone(),
            line: case_node.start_position().row as u32,
            context: line_of(case_node),
            module_name: module.module_name.clone(),
            has_wildcard: new_patterns.is_empty(),
            insert_range: Range::new(at, at),
            indentation: " ".repeat(last_branch.start_position().column),
            taken_by: taking.first().map(|first| super::TakenBy {
                patterns: taking
                    .iter()
                    .map(|index| content[patterns[*index].byte_range()].to_string())
                    .collect(),
                at: to_position(branches[*first].start_position()),
                // The new branch of the case has that pattern already
                own: own.filter(|_| new_patterns.is_empty()),
                declaration: name_of_declaration(case_node, content),
            }),
            patterns: new_patterns,
        });
    }

    // A pattern outside a case, of a function's argument, a lambda's or a
    // let, takes the type apart where the type has one variant. A second
    // one makes it incomplete, and no branch can complete it.
    for (_, name) in pattern_uses {
        if branch_of(name).is_none() {
            unhandled.push(place(name));
        }
    }
}

/// The branch of a case whose pattern holds the node. None where a pattern
/// of a function's argument, a lambda's or a let does.
pub(super) fn branch_of(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut owner = node.parent()?;
    while !matches!(
        owner.kind(),
        "case_of_branch"
            | "function_declaration_left"
            | "anonymous_function_expr"
            | "value_declaration"
    ) {
        owner = owner.parent()?;
    }
    (owner.kind() == "case_of_branch").then_some(owner)
}

/// Collect the path to each place in a pattern where one of the variants
/// stands, with the qualifier it is written with, each path once. Returns
/// false where one stands in a part that this tool writes no pattern for,
/// as in a list.
fn variant_paths(
    pattern: tree_sitter::Node,
    content: &str,
    in_patterns: &HashMap<usize, String>,
    path: &mut Vec<Step>,
    found: &mut Vec<(Vec<Step>, Option<String>)>,
) -> bool {
    let node = bare_pattern(pattern);
    let (name, parts) = match node.kind() {
        "union_pattern" | "nullary_constructor_argument_pattern" => {
            let mut parts = code_children(node).into_iter();
            let Some(constructor) = parts.next() else {
                return true;
            };
            let written = &content[constructor.byte_range()];
            if in_patterns.contains_key(&constructor.start_byte())
                && !found.iter().any(|(known, _)| known == path)
            {
                let qualifier = written.rsplit_once('.').map(|(q, _)| q.to_string());
                found.push((path.clone(), qualifier));
            }
            (Some(written.to_string()), parts.collect())
        }
        "tuple_pattern" => (None, tuple_items(node)),
        _ => return !names_one(node, in_patterns),
    };
    let mut readable = true;
    for (index, part) in parts.iter().enumerate() {
        path.push(Step {
            name: name.clone(),
            arity: parts.len(),
            index,
        });
        readable &= variant_paths(*part, content, in_patterns, path, found);
        path.pop();
    }
    readable
}

/// Whether a pattern names one of the variants anywhere in it
fn names_one(pattern: tree_sitter::Node, in_patterns: &HashMap<usize, String>) -> bool {
    in_patterns
        .keys()
        .any(|at| pattern.byte_range().contains(at))
}

/// The pattern of a new branch with the new variant at the end of `path`
/// and a wildcard for every other part
fn branch_pattern(path: &[Step], qualifier: Option<String>) -> super::BranchPattern {
    // Stands for the variant while the parts around it are written
    const HOLE: &str = "\u{0}";
    let mut text = HOLE.to_string();
    let mut is_application = false;
    for step in path.iter().rev() {
        let inner = if is_application {
            format!("({})", text)
        } else {
            text.clone()
        };
        let parts: Vec<String> = (0..step.arity)
            .map(|at| {
                if at == step.index {
                    inner.clone()
                } else {
                    "_".to_string()
                }
            })
            .collect();
        (text, is_application) = match &step.name {
            None => (format!("( {} )", parts.join(", ")), false),
            Some(name) => (format!("{} {}", name, parts.join(" ")), true),
        };
    }
    let (before, after) = text.split_once(HOLE).unwrap_or(("", ""));
    super::BranchPattern {
        before: before.to_string(),
        qualifier,
        after: after.to_string(),
        in_argument: path.last().is_some_and(|step| step.name.is_some()),
    }
}

/// A pattern without the brackets around it and the "as" behind it
fn bare_pattern(mut node: tree_sitter::Node) -> tree_sitter::Node {
    while node.kind() == "pattern" {
        let mut cursor = node.walk();
        let parts: Vec<tree_sitter::Node> = node
            .children(&mut cursor)
            .take_while(|part| part.kind() != "as")
            .filter(|part| !is_comment(*part))
            .collect();
        node = match parts.as_slice() {
            [only] => *only,
            [open, inner, close] if open.kind() == "(" && close.kind() == ")" => *inner,
            _ => return node,
        };
    }
    node
}

/// Whether a pattern takes every value, as `_` and a name do
fn is_catch_all(pattern: tree_sitter::Node) -> bool {
    matches!(
        bare_pattern(pattern).kind(),
        "anything_pattern" | "lower_pattern"
    )
}

/// The items of a tuple pattern
fn tuple_items(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut cursor = node.walk();
    let items = node
        .children(&mut cursor)
        .filter(|child| child.kind() == "pattern")
        .collect();
    items
}

/// The named children of a node that are no comments: of a variant's
/// pattern its constructor and its arguments, without their brackets
fn code_children(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut cursor = node.walk();
    let children = node
        .children(&mut cursor)
        .filter(|child| child.is_named() && !is_comment(*child))
        .collect();
    children
}

/// Whether a node is a comment, which the parser can put among the parts
/// of any node
pub(super) fn is_comment(node: tree_sitter::Node) -> bool {
    node.is_extra() || matches!(node.kind(), "line_comment" | "block_comment")
}

/// The code in front of a node beside it, past the comments
pub(super) fn code_before(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut before = std::iter::successors(node.prev_sibling(), tree_sitter::Node::prev_sibling);
    before.find(|node| !is_comment(*node))
}

/// The code behind a node beside it, past the comments
pub(super) fn code_behind(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let mut behind = std::iter::successors(node.next_sibling(), tree_sitter::Node::next_sibling);
    behind.find(|node| !is_comment(*node))
}

/// Where the code of a node ends. The parser can hang the comments below a
/// node's last line on it, and a new line of code goes above those.
pub(super) fn code_end(node: tree_sitter::Node) -> tree_sitter::Point {
    last_of_the_code(node).end_position()
}

/// The bytes of the code of a node, without the comments behind it
pub(super) fn code_bytes(node: tree_sitter::Node) -> std::ops::Range<usize> {
    node.start_byte()..last_of_the_code(node).end_byte()
}

/// Code from one node to another behind it, or a node alone, without the
/// comments behind it
#[derive(Debug, Clone, Copy)]
pub(super) struct Stretch<'t>(pub tree_sitter::Node<'t>, pub tree_sitter::Node<'t>);

impl Stretch<'_> {
    pub fn bytes(&self) -> std::ops::Range<usize> {
        self.0.start_byte()..code_bytes(self.1).end
    }

    pub fn range(&self) -> Range {
        Range::new(
            to_position(self.0.start_position()),
            to_position(code_end(self.1)),
        )
    }
}

fn last_of_the_code(node: tree_sitter::Node) -> tree_sitter::Node {
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node> = node.children(&mut cursor).collect();
    let last = children
        .iter()
        .rev()
        .find(|child| !is_comment(**child) && child.end_byte() > child.start_byte());
    last.map_or(node, |child| last_of_the_code(*child))
}

/// The end of the line of `at` where only a line comment or blanks follow
/// it there, and `at` itself otherwise. A new line goes below the comment,
/// which belongs to the line above it.
pub(super) fn behind_the_line_comment(at: tree_sitter::Point, content: &str) -> tree_sitter::Point {
    let line = content.lines().nth(at.row).unwrap_or("");
    let rest = line.get(at.column..).unwrap_or("").trim_start();
    if rest.is_empty() || rest.starts_with("--") {
        tree_sitter::Point {
            row: at.row,
            column: line.len(),
        }
    } else {
        at
    }
}

/// The declaration of a custom type of this name at the top of a file
pub(super) fn type_declaration<'t>(
    tree: &'t tree_sitter::Tree,
    content: &str,
    type_name: &str,
) -> Option<tree_sitter::Node<'t>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let found = root.children(&mut cursor).find(|declaration| {
        declaration.kind() == "type_declaration"
            && child_of_kind(*declaration, "upper_case_identifier")
                .is_some_and(|name| &content[name.byte_range()] == type_name)
    });
    found
}

/// Whether `new_variant_name` clashes with another custom type's variant or a
/// record alias constructor declared in the same module.
fn module_constructor_clash(
    tree: &tree_sitter::Tree,
    content: &str,
    target_type: &str,
    new_variant_name: &str,
) -> Option<String> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    for declaration in root.children(&mut cursor) {
        match declaration.kind() {
            "type_declaration" => {
                let Some(name_node) = child_of_kind(declaration, "upper_case_identifier") else {
                    continue;
                };
                let other_type = &content[name_node.byte_range()];
                if other_type == target_type {
                    continue;
                }
                if variant_names(declaration, content)
                    .iter()
                    .any(|v| v == new_variant_name)
                {
                    return Some(format!(
                        "Constructor '{}' is already declared by type '{}' in this module",
                        new_variant_name, other_type
                    ));
                }
            }
            "type_alias_declaration" => {
                let Some(name_node) = child_of_kind(declaration, "upper_case_identifier") else {
                    continue;
                };
                let alias_name = &content[name_node.byte_range()];
                if alias_name == new_variant_name
                    && declaration
                        .child_by_field_name("typeExpression")
                        .is_some_and(is_record_type_expr)
                {
                    return Some(format!(
                        "Constructor '{}' is already declared by record type alias '{}' in this module",
                        new_variant_name, alias_name
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

fn is_record_type_expr(node: tree_sitter::Node) -> bool {
    match node.kind() {
        "record_type" => true,
        "type_expression" => {
            let mut cursor = node.walk();
            let parts: Vec<_> = node
                .named_children(&mut cursor)
                .filter(|c| {
                    matches!(
                        c.kind(),
                        "type_expression" | "type_ref" | "type_variable" | "record_type" | "tuple_type"
                    )
                })
                .collect();
            matches!(parts.as_slice(), [only] if is_record_type_expr(*only))
        }
        _ => false,
    }
}

/// The edit that puts a new variant behind the last one of a type. It takes
/// the column of the bar or the equals sign in front of the last variant,
/// and goes below a comment at the end of the last variant's line. A type
/// on one line gets it on that line.
fn new_variant_edit(
    declaration: tree_sitter::Node,
    content: &str,
    variant: &str,
) -> Option<TextEdit> {
    let mut cursor = declaration.walk();
    let parts: Vec<tree_sitter::Node> = declaration
        .children(&mut cursor)
        .filter(|part| !is_comment(*part))
        .collect();
    let last = parts
        .iter()
        .rposition(|part| part.kind() == "union_variant")?;
    let separator = parts[..last].last()?;
    let type_row = declaration.start_position().row;
    let end = code_end(parts[last]);
    let (at, text) = if end.row == type_row {
        (end, format!(" | {}", variant))
    } else {
        let column = if separator.start_position().row == type_row {
            4
        } else {
            separator.start_position().column
        };
        (
            behind_the_line_comment(end, content),
            format!("\n{}| {}", " ".repeat(column), variant),
        )
    };
    Some(TextEdit {
        range: Range::new(to_position(at), to_position(at)),
        new_text: text,
    })
}

/// The edits that remove a variant and the places that they change, in
/// the order of the files' paths and of the places in each file
#[derive(Debug, Default)]
pub struct VariantRemoval {
    pub changes: Changes,
    /// The uses that become Debug.todo
    pub replaced: Vec<VariantUsage>,
    /// The branches whose patterns name the variant
    pub removed: Vec<VariantUsage>,
    /// The branches that would match nothing once the variant is gone
    pub redundant: Vec<VariantUsage>,
}

/// The variant that a removal takes out of its type
struct TypeVariant<'a> {
    type_name: &'a str,
    /// All the variants of the type, the removed one among them
    variants: &'a [String],
    /// The index of the removed one in `variants`
    removed: usize,
    /// The variants that the type keeps
    remaining: &'a [String],
}

/// Whether `inner` lies within `outer`, or is it
fn contains_node(outer: tree_sitter::Node, inner: tree_sitter::Node) -> bool {
    outer.start_byte() <= inner.start_byte() && inner.end_byte() <= outer.end_byte()
}

/// The edit that takes a variant out of the declaration of its type, with
/// its arguments, one separator and the comments about it. None where the
/// type has no such variant or no other.
fn variant_removal_edit(
    declaration: tree_sitter::Node,
    content: &str,
    name: &str,
) -> Option<TextEdit> {
    let mut cursor = declaration.walk();
    let mut variants = declaration.children_by_field_name("unionVariant", &mut cursor);
    let variant = variants.find(|variant| {
        let written = variant.child_by_field_name("name");
        written.is_some_and(|written| &content[written.byte_range()] == name)
    })?;
    let (from, to, left) = removal_from_others(variant, "|", content)?;
    Some(TextEdit {
        range: Range::new(to_position(from), to_position(to)),
        new_text: left,
    })
}

/// The edits that take the branches at the indices `going`, in ascending
/// order, out of a case. A run of branches that another one follows goes
/// from the start of its first line to the next line of code behind it, so
/// the blank lines go with it and a comment above the next branch stays. A
/// run at the end goes from the end of the line of the branch above it.
/// `Err` holds the index of a branch that does not begin its line, which
/// Elm's layout allows and these edits cannot take out.
fn branch_removal_edits(
    branches: &[tree_sitter::Node],
    going: &[usize],
    content: &str,
) -> Result<Vec<TextEdit>, usize> {
    let lines: Vec<&str> = content.split('\n').collect();
    let begins_its_line = |node: tree_sitter::Node| {
        let start = node.start_position();
        lines
            .get(start.row)
            .and_then(|line| line.get(..start.column))
            .is_some_and(|before| before.trim().is_empty())
    };
    let mut edits = Vec::new();
    let mut at = 0;
    while at < going.len() {
        let first = going[at];
        let mut last = first;
        while going.get(at + 1) == Some(&(last + 1)) {
            at += 1;
            last += 1;
        }
        at += 1;
        if !begins_its_line(branches[first]) {
            return Err(first);
        }
        let (start, end) = match branches.get(last + 1) {
            Some(next) => {
                if !begins_its_line(*next) {
                    return Err(last + 1);
                }
                let mut row = code_end(branches[last]).row + 1;
                while row < next.start_position().row
                    && lines.get(row).is_some_and(|line| line.trim().is_empty())
                {
                    row += 1;
                }
                (
                    tree_sitter::Point::new(branches[first].start_position().row, 0),
                    tree_sitter::Point::new(row, 0),
                )
            }
            // Not every branch goes, so one stands above the run
            None => (
                behind_the_line_comment(code_end(branches[first - 1]), content),
                behind_the_line_comment(code_end(branches[last]), content),
            ),
        };
        edits.push(TextEdit {
            range: Range {
                start: to_position(start),
                end: to_position(end),
            },
            new_text: String::new(),
        });
    }
    Ok(edits)
}

/// A pattern as the check for branches that match nothing reads it
#[derive(Debug, Clone, PartialEq)]
enum Pat {
    /// Takes every value: `_`, a name or a record
    Any,
    /// A variant, a tuple, a unit, `[]`, `::` or a literal, with its arguments
    Con {
        name: String,
        sig: Sig,
        args: Vec<Pat>,
    },
}

/// The constructors that the values of a pattern's type are made with
#[derive(Debug, Clone, PartialEq)]
enum Sig {
    /// These and no others
    Finite(Vec<String>),
    /// More than a case can name, as the numbers and the strings
    Infinite,
    /// The tool cannot find them
    Unknown,
}

/// The most steps that one check of a branch takes, so that a case with
/// very many branches over tuples of large types cannot hang the server
const MOST_STEPS: usize = 100_000;

/// A pattern of a branch for the check. `in_patterns` has the variants of
/// the type that changes, by where their names begin, and their type then
/// has `variants`. The resolver gives those of any other variant's type.
fn read_pattern(
    node: tree_sitter::Node,
    module: &ModuleUsesOfEach,
    in_patterns: &HashMap<usize, String>,
    variants: &[String],
) -> Pat {
    let content = &*module.source;
    let read = |part: tree_sitter::Node| read_pattern(part, module, in_patterns, variants);
    let list = || Sig::Finite(vec!["[]".to_string(), "::".to_string()]);
    let node = bare_pattern(node);
    let single = |name: String, args: Vec<Pat>| Pat::Con {
        sig: Sig::Finite(vec![name.clone()]),
        name,
        args,
    };
    match node.kind() {
        "anything_pattern" | "lower_pattern" | "record_pattern" => Pat::Any,
        "unit_expr" => single("()".to_string(), Vec::new()),
        "tuple_pattern" => {
            let items = tuple_items(node);
            single(
                format!("({})", items.len()),
                items.into_iter().map(read).collect(),
            )
        }
        "union_pattern" | "nullary_constructor_argument_pattern" => {
            let parts = code_children(node);
            let Some((constructor, arguments)) = parts.split_first() else {
                return Pat::Any;
            };
            let args = arguments.iter().map(|argument| read(*argument)).collect();
            match in_patterns.get(&constructor.start_byte()) {
                Some(name) => Pat::Con {
                    name: name.clone(),
                    sig: Sig::Finite(variants.to_vec()),
                    args,
                },
                None => {
                    let (qualifier, name) =
                        split_qid(*constructor, content).unwrap_or((None, *constructor));
                    let name = &content[name.byte_range()];
                    let known = module.variants_beside(qualifier, name);
                    Pat::Con {
                        name: name.to_string(),
                        sig: known.map_or(Sig::Unknown, Sig::Finite),
                        args,
                    }
                }
            }
        }
        "list_pattern" | "cons_pattern" => {
            let parts = code_children(node);
            let (items, tail) = if node.kind() == "list_pattern" {
                let nil = Pat::Con {
                    name: "[]".to_string(),
                    sig: list(),
                    args: Vec::new(),
                };
                (&parts[..], nil)
            } else {
                match parts.split_last() {
                    Some((tail, items)) => (items, read(*tail)),
                    None => return Pat::Any,
                }
            };
            items.iter().rev().fold(tail, |tail, item| Pat::Con {
                name: "::".to_string(),
                sig: list(),
                args: vec![read(*item), tail],
            })
        }
        "char_constant_expr" | "string_constant_expr" | "number_constant_expr" => Pat::Con {
            name: content[node.byte_range()].to_string(),
            sig: Sig::Infinite,
            args: Vec::new(),
        },
        _ => Pat::Con {
            name: content[node.byte_range()].to_string(),
            sig: Sig::Unknown,
            args: Vec::new(),
        },
    }
}

/// `pattern` with the last of the variants at the end of `path`, and with
/// parts that take every value beside it
fn with_new_variant(pattern: &Pat, path: &[Step], variants: &[String]) -> Pat {
    match (pattern, path.split_first()) {
        (Pat::Con { name, sig, args }, Some((step, rest))) => Pat::Con {
            name: name.clone(),
            sig: sig.clone(),
            args: args
                .iter()
                .enumerate()
                .map(|(at, part)| {
                    if at == step.index {
                        with_new_variant(part, rest, variants)
                    } else {
                        Pat::Any
                    }
                })
                .collect(),
        },
        _ => Pat::Con {
            name: variants.last().cloned().unwrap_or_default(),
            sig: Sig::Finite(variants.to_vec()),
            args: Vec::new(),
        },
    }
}

/// The branches of a case, by their indices, that can get a value of one of
/// the patterns `wanted`, as those above them may leave some of it
fn branches_that_take(wanted: &[Pat], branches: &[Vec<Pat>]) -> Vec<usize> {
    let takes_one = |index: &usize| {
        let (above, branch) = (&branches[..*index], &branches[*index][0]);
        wanted.iter().any(|wanted| {
            let taken = both(branch, wanted);
            taken.is_some_and(|taken| usefulness(above, &[taken]) != Some((false, false)))
        })
    };
    (0..branches.len()).filter(takes_one).collect()
}

/// The pattern of the values that match both of two patterns, if there are any
fn both(one: &Pat, other: &Pat) -> Option<Pat> {
    match (one, other) {
        (Pat::Any, it) | (it, Pat::Any) => Some(it.clone()),
        (
            Pat::Con { name, sig, args },
            Pat::Con {
                name: other_name,
                args: other_args,
                ..
            },
        ) if name == other_name => {
            let args = args.iter().zip(other_args);
            let args: Option<Vec<Pat>> = args.map(|(one, other)| both(one, other)).collect();
            Some(Pat::Con {
                name: name.clone(),
                sig: sig.clone(),
                args: args?,
            })
        }
        _ => None,
    }
}

/// Whether a value surely matches `row` and none of `rows`, and whether one
/// may. None where the check takes too many steps.
fn usefulness(rows: &[Vec<Pat>], row: &[Pat]) -> Option<(bool, bool)> {
    let mut steps = MOST_STEPS;
    let surely = useful(rows, row, true, &mut steps);
    let maybe = useful(rows, row, false, &mut steps);
    (steps > 0).then_some((surely, maybe))
}

/// Whether a value matches `row` and none of `rows`, by Maranget's check of
/// usefulness. A type whose constructors the tool does not know counts as
/// having just the ones the patterns name where `unknown_complete` holds,
/// so that a row useful then is useful in any case, and as having more
/// otherwise, so that a row useless then is useless in any case. Each call
/// takes a step, and a check out of steps counts as useful.
fn useful(rows: &[Vec<Pat>], row: &[Pat], unknown_complete: bool, steps: &mut usize) -> bool {
    if *steps == 0 {
        return true;
    }
    *steps -= 1;
    let Some((head, rest)) = row.split_first() else {
        return rows.is_empty();
    };
    if rows.is_empty() {
        return true;
    }
    let then = |arguments: Vec<Pat>| -> Vec<Pat> {
        arguments.into_iter().chain(rest.iter().cloned()).collect()
    };
    match head {
        Pat::Con { name, args, .. } => {
            let specialized = specialize(rows, name, args.len());
            useful(&specialized, &then(args.clone()), unknown_complete, steps)
        }
        Pat::Any => {
            // The constructors that the first column names, each once
            let mut heads: Vec<(&str, usize, &Sig)> = Vec::new();
            for each in rows {
                if let Pat::Con { name, sig, args } = &each[0] {
                    if !heads.iter().any(|(known, ..)| known == name) {
                        heads.push((name, args.len(), sig));
                    }
                }
            }
            let complete = heads.first().is_some_and(|(_, _, sig)| match sig {
                Sig::Finite(all) => all
                    .iter()
                    .all(|constructor| heads.iter().any(|(known, ..)| known == constructor)),
                Sig::Infinite => false,
                Sig::Unknown => unknown_complete,
            });
            if complete {
                heads.iter().any(|(name, arity, _)| {
                    let specialized = specialize(rows, name, *arity);
                    useful(
                        &specialized,
                        &then(vec![Pat::Any; *arity]),
                        unknown_complete,
                        steps,
                    )
                })
            } else {
                let default: Vec<Vec<Pat>> = rows
                    .iter()
                    .filter(|each| matches!(each[0], Pat::Any))
                    .map(|each| each[1..].to_vec())
                    .collect();
                useful(&default, rest, unknown_complete, steps)
            }
        }
    }
}

/// The rows that take a value made with the constructor, with its
/// arguments in place of their first pattern
fn specialize(rows: &[Vec<Pat>], name: &str, arity: usize) -> Vec<Vec<Pat>> {
    rows.iter()
        .filter_map(|each| {
            let arguments = match &each[0] {
                Pat::Con {
                    name: other, args, ..
                } if other == name => args.clone(),
                Pat::Con { .. } => return None,
                Pat::Any => vec![Pat::Any; arity],
            };
            Some(
                arguments
                    .into_iter()
                    .chain(each[1..].iter().cloned())
                    .collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{edited, project, uri_of};
    use super::super::{BranchConfig, Changes, CodeVariant, VariantUsage};
    use tempfile::TempDir;

    const GEO_SHAPE: &str = r#"module Geo.Shape exposing (Kind(..), Shape(..), area, circles)


type Shape
    = Circle Float
    | Square Float


type Kind
    = Flat
    | Round


area : Shape -> Float
area shape =
    case shape of
        Circle r ->
            r * r

        Square s ->
            s * s


circles : List Float -> List Shape
circles =
    let
        make =
            \r -> Circle r
    in
    List.map make
"#;

    const STAMP: &str = r#"module Stamp exposing (Stamp(..), ink)


type Stamp
    = Circle
    | Star


ink : Stamp -> String
ink stamp =
    case stamp of
        Circle ->
            "round"

        Star ->
            "pointy"
"#;

    // Kind(..) lets out Flat and Round and no Circle, the bare Circle is
    // Stamp's, and Shape is the alias of Stamp
    const MAIN: &str = r#"module Main exposing (main)

import Geo.Shape as S exposing (Kind(..))
import Html exposing (Html, text)
import Stamp as Shape exposing (Stamp(..))


{-| A Circle in a comment
-}
label : Stamp -> String
label stamp =
    case stamp of
        Circle ->
            "Circle"

        Shape.Star ->
            -- Circle
            "star"


main : Html msg
main =
    text (label Shape.Circle ++ String.fromFloat (S.area (S.Circle 1)) ++ kind Flat)


kind : Kind -> String
kind k =
    if k == Round then
        "round"

    else
        "flat"
"#;

    #[test]
    fn test_the_uses_of_a_variant_are_the_ones_that_name_it() {
        let (dir, mut workspace) = project(&[
            ("Geo/Shape.elm", GEO_SHAPE),
            ("Stamp.elm", STAMP),
            ("Main.elm", MAIN),
        ]);
        // A test module, which elm-test compiles beside the source directories
        let check = dir.path().join("tests").join("ShapeCheck.elm");
        std::fs::create_dir_all(check.parent().unwrap()).unwrap();
        std::fs::write(
            &check,
            "module ShapeCheck exposing (unit)\n\nimport Geo.Shape\n\n\nunit : Geo.Shape.Shape\nunit =\n    Geo.Shape.Circle 1\n",
        )
        .unwrap();
        workspace.take_disk_changes();
        workspace.index_all_files().unwrap();

        let places = |file: &str, type_name: &str| {
            let removal = workspace
                .plan_variant_removal(&uri_of(&dir, file), type_name, "Circle")
                .unwrap();
            let shown = |usage: &VariantUsage| format!("{}:{}", usage.module_name, usage.line);
            let removed: Vec<_> = removal.removed.iter().map(shown).collect();
            let replaced: Vec<_> = removal.replaced.iter().map(shown).collect();
            (removed.join(" "), replaced.join(" "))
        };
        let (removed, replaced) = places("Geo/Shape.elm", "Shape");
        assert_eq!(removed, "Geo.Shape:16");
        assert_eq!(replaced, "Geo.Shape:27 Main:22 ShapeCheck:7");

        // Stamp's variant is found in the modules where it is Stamp's
        let (removed, replaced) = places("Stamp.elm", "Stamp");
        assert_eq!(removed, "Main:12 Stamp:11");
        assert_eq!(replaced, "Main:22");
    }

    /// Add the variant, with arguments where given, and the text of each file
    /// afterwards, or the message where the tool changed nothing
    fn add(
        files: &[(&str, &str)],
        file: &str,
        type_name: &str,
        variant: &str,
        arguments: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let (dir, workspace) = project(files);
        let uri = uri_of(&dir, file);
        let added = workspace.add_variant(&uri, type_name, variant, arguments, None, false);
        let added = added.map_err(|reason| reason.to_string())?;
        Ok(texts(&dir, files, &added.changes))
    }

    /// The text of each file with the changes made
    fn texts(dir: &TempDir, files: &[(&str, &str)], changes: &Changes) -> Vec<String> {
        files
            .iter()
            .map(|(path, _)| edited(dir, changes, path))
            .collect()
    }

    const DESCRIBE: &str = r#"

describe : Command -> String
describe command =
    case command of
        FetchAll ->
            "all"

        FetchOne id ->
            String.fromInt id

        Save text ->
            "save " ++ text
"#;

    const DESCRIBE_DELETE: &str = r#"

        Delete ->
            Debug.todo "Handle Delete""#;

    fn command_module(declaration: &str) -> String {
        format!(
            "module Command exposing (..)\n\n\n{}{}",
            declaration, DESCRIBE
        )
    }

    #[test]
    fn test_a_new_variant_goes_behind_the_last_one_past_comments() {
        let cases = [
            // A comment behind the equals sign, as elm-format writes a heading
            (
                "type Command\n    = -- Reading\n      FetchAll\n    | FetchOne Int\n    | Save String\n",
                "type Command\n    = -- Reading\n      FetchAll\n    | FetchOne Int\n    | Save String\n    | Delete\n",
            ),
            // A comment line between two variants
            (
                "type Command\n    = FetchAll\n    | FetchOne Int\n      -- Writing\n    | Save String\n",
                "type Command\n    = FetchAll\n    | FetchOne Int\n      -- Writing\n    | Save String\n    | Delete\n",
            ),
            // A comment behind the last variant stays on its line
            (
                "type Command\n    = FetchAll\n    | FetchOne Int\n    | Save String -- the last\n",
                "type Command\n    = FetchAll\n    | FetchOne Int\n    | Save String -- the last\n    | Delete\n",
            ),
            // and so does a comment below the type, which belongs to what follows
            (
                "type Command\n    = FetchAll\n    | FetchOne Int\n    | Save\n        String\n\n\n\n-- DESCRIBE\n",
                "type Command\n    = FetchAll\n    | FetchOne Int\n    | Save\n        String\n    | Delete\n\n\n\n-- DESCRIBE\n",
            ),
            // A type on one line
            (
                "type Command = FetchAll | FetchOne Int | Save String\n",
                "type Command = FetchAll | FetchOne Int | Save String | Delete\n",
            ),
        ];
        for (declaration, expected) in cases {
            let source = command_module(declaration);
            let texts = add(
                &[("Command.elm", &source)],
                "Command.elm",
                "Command",
                "Delete",
                None,
            )
            .unwrap();
            assert_eq!(
                texts[0],
                format!(
                    "{}{}\n",
                    command_module(expected).trim_end(),
                    DESCRIBE_DELETE
                ),
                "{}",
                declaration
            );
        }
    }

    const ROUTE: &str = "module Route exposing (Route(..), title)\n\n\ntype Route\n    = Start\n    | Settings\n    | Profile String\n\n\ntitle : Route -> String\ntitle route =\n    case route of\n        Start ->\n            \"start\"\n\n        Settings ->\n            \"settings\"\n\n        Profile name ->\n            name\n";

    const ROUTE_HELP: &str = "\n\n        Help ->\n            Debug.todo \"Handle Help\"\n";

    fn route_with_help() -> String {
        ROUTE
            .replace(
                "    | Profile String\n",
                "    | Profile String\n    | Help\n",
            )
            .trim_end()
            .to_string()
            + ROUTE_HELP
    }

    #[test]
    fn test_a_case_on_a_namesake_variant_of_another_type_gets_no_branch() {
        let panel = "module Panel exposing (Panel(..), width)\n\n\ntype Panel\n    = Start Int\n    | Hidden\n\n\nwidth : Panel -> Int\nwidth panel =\n    case panel of\n        Start size ->\n            size\n\n        Hidden ->\n            0\n";
        // Page takes Panel's variants along and qualifies Route's
        let page = "module Page exposing (size, name)\n\nimport Panel exposing (Panel(..))\nimport Route\n\n\nsize : Panel -> Int\nsize panel =\n    case panel of\n        Start n ->\n            n\n\n        Hidden ->\n            0\n\n\nname : Route.Route -> String\nname =\n    Route.title\n";
        // Here Start is the file's own variant, though Route's come along too
        let shadow = "module Shadow exposing (count)\n\nimport Route exposing (Route(..))\n\n\ntype Step\n    = Start\n    | Stop\n\n\ncount : Step -> Int\ncount step =\n    case step of\n        Start ->\n            1\n\n        Stop ->\n            0\n";
        let files = [
            ("Route.elm", ROUTE),
            ("Panel.elm", panel),
            ("Page.elm", page),
            ("Shadow.elm", shadow),
        ];
        let texts = add(&files, "Route.elm", "Route", "Help", None).unwrap();
        assert_eq!(
            texts,
            vec![
                route_with_help(),
                panel.to_string(),
                page.to_string(),
                shadow.to_string()
            ]
        );
    }

    #[test]
    fn test_a_new_branch_is_qualified_as_the_other_branches_of_its_case() {
        let qualified = "module Main exposing (main)\n\nimport Route\n\n\nmain : Route.Route -> String\nmain route =\n    case route of\n        Route.Start ->\n            \"start\"\n\n        Route.Settings ->\n            \"settings\"\n\n        Route.Profile name ->\n            name\n";
        let aliased = "module Other exposing (other)\n\nimport Route as R exposing (Route(..))\n\n\nother : R.Route -> Int\nother route =\n    let\n        count =\n            \\r ->\n                case r of\n                    R.Start ->\n                        1\n\n                    Settings ->\n                        2\n\n                    R.Profile _ ->\n                        3\n    in\n    count route\n";
        let files = [
            ("Route.elm", ROUTE),
            ("Main.elm", qualified),
            ("Other.elm", aliased),
        ];
        let texts = add(&files, "Route.elm", "Route", "Help", None).unwrap();
        assert_eq!(texts[0], route_with_help());
        assert_eq!(
            texts[1],
            format!(
                "{}\n\n        Route.Help ->\n            Debug.todo \"Handle Help\"\n",
                qualified.trim_end()
            )
        );
        // The first branch on the type decides, here R.Start
        assert_eq!(
            texts[2],
            aliased.replace(
                "                        3\n",
                "                        3\n\n                    R.Help ->\n                        Debug.todo \"Handle Help\"\n"
            )
        );
    }

    const LANG: &str =
        "module Lang exposing (Lang(..))\n\n\ntype Lang\n    = En\n    | Fr\n    | De\n";

    #[test]
    fn test_a_case_on_a_tuple_or_a_wrapper_gets_a_branch_around_the_new_variant() {
        let words = r#"module Words exposing (greet, maybe, any)

import Lang exposing (Lang(..))


greet : Lang -> Bool -> String
greet lang formal =
    case ( lang, formal ) of
        ( En, True ) ->
            "Good day"

        ( En, False ) ->
            "Hi"

        ( Fr, _ ) ->
            "Bonjour"

        ( De, _ ) ->
            "Hallo"


maybe : Maybe Lang -> String
maybe lang =
    case lang of
        Just En ->
            "en"

        Just Fr ->
            "fr"

        Just De ->
            "de"

        Nothing ->
            ""


any : Maybe Lang -> String
any lang =
    case lang of
        Just En ->
            "en"

        Just _ ->
            "other"

        Nothing ->
            ""
"#;
        let files = [("Lang.elm", LANG), ("Words.elm", words)];
        let texts = add(&files, "Lang.elm", "Lang", "It", Some("Int (List String)")).unwrap();
        assert_eq!(texts[0], format!("{}    | It Int (List String)\n", LANG));
        let todo = "Debug.todo \"Handle It\"";
        assert_eq!(
            texts[1],
            words
                .replace(
                    "            \"Hallo\"\n",
                    &format!("            \"Hallo\"\n\n        ( It _ _, _ ) ->\n            {}\n", todo)
                )
                .replace(
                    "        Nothing ->\n            \"\"\n\n\nany",
                    &format!("        Nothing ->\n            \"\"\n\n        Just (It _ _) ->\n            {}\n\n\nany", todo)
                )
        );
    }

    #[test]
    fn test_branches_that_take_part_of_the_values_get_a_branch_where_they_miss_one() {
        let words = r#"module Words exposing (both, counted, flagged, paced, polite)

import Lang exposing (Lang(..))


type Speed
    = Slow
    | Fast


both : ( Lang, Lang ) -> Int
both pair =
    case pair of
        ( En, En ) ->
            0

        ( _, En ) ->
            1

        ( _, Fr ) ->
            1

        ( _, De ) ->
            1


counted : ( Lang, Lang, Int ) -> Int
counted triple =
    case triple of
        ( En, En, _ ) ->
            0

        ( _, _, 0 ) ->
            1

        ( En, _, _ ) ->
            2

        ( Fr, _, _ ) ->
            3

        ( De, _, _ ) ->
            4


flagged : Maybe Int -> Lang -> Int
flagged flag lang =
    case ( flag, lang ) of
        ( Just _, _ ) ->
            0

        ( Nothing, En ) ->
            1

        ( Nothing, Fr ) ->
            2

        ( Nothing, De ) ->
            3


paced : ( Speed, Lang ) -> Int
paced pair =
    case pair of
        ( Slow, _ ) ->
            0

        ( Fast, En ) ->
            1

        ( Fast, _ ) ->
            2


polite : ( Lang, Bool ) -> String
polite pair =
    case pair of
        ( En, _ ) ->
            "Hi"

        ( Fr, _ ) ->
            "Salut"

        ( _, True ) ->
            "Good day"

        ( De, False ) ->
            "Hallo"
"#;
        let files = [("Lang.elm", LANG), ("Words.elm", words)];
        let texts = add(&files, "Lang.elm", "Lang", "It", None).unwrap();
        let branch = |pattern: &str| {
            format!(
                "\n\n        {} ->\n            Debug.todo \"Handle It\"",
                pattern
            )
        };
        // ( _, En ) and its like miss ( It, It ), and nothing takes ( _, It ).
        // In counted ( It, _, _ ) takes all that ( _, It, _ ) would.
        // ( Just _, _ ) misses ( Nothing, It ), and ( _, True ) misses
        // ( It, False ). ( Slow, _ ) and ( Fast, _ ) take every Speed.
        assert_eq!(
            texts[1],
            words
                .replace(
                    "        ( _, De ) ->\n            1\n",
                    &format!(
                        "        ( _, De ) ->\n            1{}{}\n",
                        branch("( It, _ )"),
                        branch("( _, It )")
                    )
                )
                .replace(
                    "        ( De, _, _ ) ->\n            4\n",
                    &format!(
                        "        ( De, _, _ ) ->\n            4{}\n",
                        branch("( It, _, _ )")
                    )
                )
                .replace(
                    "        ( Nothing, De ) ->\n            3\n",
                    &format!(
                        "        ( Nothing, De ) ->\n            3{}\n",
                        branch("( _, It )")
                    )
                )
                .replace(
                    "            \"Hallo\"\n",
                    &format!("            \"Hallo\"{}\n", branch("( It, _ )"))
                )
        );
    }

    #[test]
    fn test_a_case_whose_new_branch_the_tool_cannot_tell_changes_nothing() {
        // Whether ( _, Http.Timeout ) takes all of ( It, _ ) depends on the
        // variants of Http.Error, which the tool does not know
        let partly = "module Words exposing (greet)\n\nimport Http\nimport Lang exposing (Lang(..))\n\n\ngreet : ( Lang, Http.Error ) -> String\ngreet pair =\n    case pair of\n        ( En, _ ) ->\n            \"Hi\"\n\n        ( Fr, _ ) ->\n            \"Salut\"\n\n        ( _, Http.Timeout ) ->\n            \"None\"\n\n        ( De, _ ) ->\n            \"Hallo\"\n";
        let listed = "module Words exposing (first)\n\nimport Lang exposing (Lang(..))\n\n\nfirst : List Lang -> String\nfirst langs =\n    case langs of\n        [] ->\n            \"\"\n\n        En :: _ ->\n            \"en\"\n\n        Fr :: _ ->\n            \"fr\"\n\n        De :: _ ->\n            \"de\"\n";
        for (words, line) in [(partly, 9), (listed, 8)] {
            let message = add(
                &[("Lang.elm", LANG), ("Words.elm", words)],
                "Lang.elm",
                "Lang",
                "It",
                None,
            )
            .unwrap_err();
            assert!(
                message.contains(&format!("Words:{} `case", line)),
                "{}",
                message
            );
        }

        // A type of one variant that a function's argument takes apart
        let only = "module Only exposing (Only(..), value)\n\n\ntype Only\n    = Only Int\n\n\nvalue : Only -> Int\nvalue (Only n) =\n    n\n";
        let message = add(&[("Only.elm", only)], "Only.elm", "Only", "Other", None).unwrap_err();
        assert!(message.contains("Only:9 `value (Only n) =`"), "{}", message);
    }

    #[test]
    fn test_a_case_in_the_last_branch_of_another_gets_its_branch_first() {
        let route = r#"module Route exposing (Route(..), pair)


type Route
    = Start
    | Settings


pair : Route -> Route -> Int
pair one other =
    case one of
        Start ->
            0

        Settings ->
            case other of
                Start ->
                    1

                Settings ->
                    2
"#;
        let texts = add(&[("Route.elm", route)], "Route.elm", "Route", "Help", None).unwrap();
        assert_eq!(
            texts[0],
            route.replace("    | Settings\n", "    | Settings\n    | Help\n").trim_end().to_string()
                + "\n\n                Help ->\n                    Debug.todo \"Handle Help\"\n\n        Help ->\n            Debug.todo \"Handle Help\"\n"
        );
    }

    #[test]
    fn test_the_code_of_a_branch_goes_to_the_case_of_its_index_in_the_order_of_paths() {
        let user = |name: &str| {
            format!("module {} exposing (f)\n\nimport Lang exposing (Lang(..))\n\n\nf : Lang -> Int\nf lang =\n    case lang of\n        En ->\n            1\n\n        Fr ->\n            2\n\n        De ->\n            3\n", name)
        };
        let (first, second, third) = (user("A.First"), user("B"), user("C"));
        // Listed in another order than their paths
        let files = [
            ("C.elm", third.as_str()),
            ("Lang.elm", LANG),
            ("A/First.elm", first.as_str()),
            ("B.elm", second.as_str()),
        ];
        let (dir, workspace) = project(&files);
        let codes: Vec<BranchConfig> = ["10", "20", "30"]
            .iter()
            .map(|code| BranchConfig::Code(CodeVariant::AddCode(code.to_string())))
            .collect();
        let result = workspace
            .add_variant(
                &uri_of(&dir, "Lang.elm"),
                "Lang",
                "It",
                None,
                Some(&codes),
                false,
            )
            .unwrap();
        let texts = texts(&dir, &files, &result.changes);
        for (text, code) in [(&texts[2], "10"), (&texts[3], "20"), (&texts[0], "30")] {
            assert!(
                text.ends_with(&format!("        It ->\n            {}\n", code)),
                "{}",
                text
            );
        }
    }

    #[test]
    fn test_a_new_branch_takes_a_wildcard_for_each_argument_of_the_variant() {
        let texts = add(
            &[("Route.elm", ROUTE)],
            "Route.elm",
            "Route",
            "Help",
            Some(" Int (List String) "),
        )
        .unwrap();
        assert_eq!(
            texts[0],
            route_with_help()
                .replace("    | Help\n", "    | Help Int (List String)\n")
                .replace("        Help ->", "        Help _ _ ->")
        );

        // Blank arguments are none
        let texts = add(
            &[("Route.elm", ROUTE)],
            "Route.elm",
            "Route",
            "Help",
            Some(" "),
        )
        .unwrap();
        assert_eq!(texts[0], route_with_help());
    }

    #[test]
    fn test_imports_of_a_branch_go_below_the_last_import() {
        let user = "module User exposing (f)\n\n{-\nimport Lost\n-}\nimport Lang\n    exposing\n        ( Lang(..)\n        )\n\n\nf : Lang -> Int\nf lang =\n    case lang of\n        En ->\n            1\n\n        Fr ->\n            2\n\n        De ->\n            3\n";
        let files = [("Lang.elm", LANG), ("User.elm", user)];
        let (dir, workspace) = project(&files);
        let codes = [BranchConfig::CodeWithImports(
            super::super::CodeWithImportsVariant::AddCodeWithImports {
                imports: vec!["Dict".to_string()],
                code: "Dict.size Dict.empty".to_string(),
            },
        )];
        let result = workspace
            .add_variant(
                &uri_of(&dir, "Lang.elm"),
                "Lang",
                "It",
                None,
                Some(&codes),
                false,
            )
            .unwrap();
        let texts = texts(&dir, &files, &result.changes);
        assert_eq!(
            texts[1],
            user.replace("        )\n\n", "        )\nimport Dict\n\n")
                + "\n        It ->\n            Dict.size Dict.empty\n"
        );
    }

    #[test]
    fn test_arguments_that_do_not_read_as_a_variant_s_change_nothing() {
        let message = add(
            &[("Lang.elm", LANG)],
            "Lang.elm",
            "Lang",
            "It",
            Some("Int |"),
        )
        .unwrap_err();
        assert!(message.contains("'Int |'"), "{}", message);
    }

    /// Remove the variant, and the text of each file afterwards with the
    /// tool's message, or the message where the tool changed nothing
    fn remove(
        files: &[(&str, &str)],
        file: &str,
        type_name: &str,
        variant: &str,
    ) -> Result<(Vec<String>, String), String> {
        let (dir, workspace) = project(files);
        let removed = workspace
            .remove_variant(&uri_of(&dir, file), type_name, variant)
            .map_err(|reason| reason.to_string())?;
        Ok((texts(&dir, files, &removed.changes), removed.message))
    }

    const SHAPE: &str = r#"module Shape exposing (Shape(..), area)


type Shape
    = Dot
    | Square
        { side : Float
        }
    | Circle Float


area : Shape -> Float
area shape =
    case shape of
        Dot ->
            0

        Square { side } ->
            side * side

        Circle radius ->
            3 * radius * radius
"#;

    #[test]
    fn test_a_variant_goes_with_the_lines_of_its_arguments() {
        let (texts, _) = remove(&[("Shape.elm", SHAPE)], "Shape.elm", "Shape", "Square").unwrap();
        assert_eq!(
            texts[0],
            SHAPE
                .replace("    | Square\n        { side : Float\n        }\n", "")
                .replace(
                    "        Square { side } ->\n            side * side\n\n",
                    ""
                )
        );

        // The first variant leaves the equals sign to the next one
        let first = "module Shape exposing (Shape(..))\n\n\ntype Shape\n    = Square\n        { side : Float\n        }\n    | Dot\n";
        let (texts, _) = remove(&[("Shape.elm", first)], "Shape.elm", "Shape", "Square").unwrap();
        assert_eq!(
            texts[0],
            "module Shape exposing (Shape(..))\n\n\ntype Shape\n    = Dot\n"
        );

        // A comment at the end of a variant's line goes with it, and the one above stays
        let commented = "module Shape exposing (Shape(..))\n\n\ntype Shape\n    = Dot\n    | Square Float -- four sides\n    | Circle Float -- round\n";
        let (texts, _) =
            remove(&[("Shape.elm", commented)], "Shape.elm", "Shape", "Circle").unwrap();
        assert_eq!(texts[0], "module Shape exposing (Shape(..))\n\n\ntype Shape\n    = Dot\n    | Square Float -- four sides\n");

        // A type on one line keeps its line
        let line = "module Size exposing (Size(..))\n\n\ntype Size = Small | Medium | Large\n";
        let removed = |variant: &str| {
            remove(&[("Size.elm", line)], "Size.elm", "Size", variant)
                .unwrap()
                .0[0]
                .clone()
        };
        assert_eq!(removed("Small"), line.replace("Small | ", ""));
        assert_eq!(removed("Medium"), line.replace(" | Medium", ""));
        assert_eq!(removed("Large"), line.replace(" | Large", ""));
    }

    #[test]
    fn the_comments_of_a_type_stay_with_the_variants_that_they_are_about() {
        // As elm-format lays them out
        let titled = "type Msg\n    = -- of A\n      A\n      -- of B\n      -- and more\n    | B Int\n      -- Of C and D\n    | C\n    | D -- of D\n";
        let cases = [
            ("A", "type Msg\n    = -- of B\n      -- and more\n      B Int\n      -- Of C and D\n    | C\n    | D -- of D\n"),
            ("B", "type Msg\n    = -- of A\n      A\n      -- Of C and D\n    | C\n    | D -- of D\n"),
            ("C", "type Msg\n    = -- of A\n      A\n      -- of B\n      -- and more\n    | B Int\n      -- Of C and D\n    | D -- of D\n"),
            ("D", "type Msg\n    = -- of A\n      A\n      -- of B\n      -- and more\n    | B Int\n      -- Of C and D\n    | C\n"),
        ];
        let module = |of_type: &str| format!("module Main exposing (..)\n\n\n{of_type}");
        for (variant, left) in cases {
            let files = [("Main.elm", &*module(titled))];
            let (texts, _) = remove(&files, "Main.elm", "Msg", variant).unwrap();
            assert_eq!(texts, [module(left)], "{variant}");
        }
    }

    const LIGHT: &str = r#"module Light exposing (Light(..), describe)


type Light
    = Walk
    | Wait
    | Halt


describe : Light -> Light -> String
describe first second =
    case first of
        Walk ->
            case second of
                Walk ->
                    "both walk"

                _ ->
                    "one walks"

        Wait ->
            "wait"

        Halt ->
            "halt"
"#;

    const LIGHT_WITHOUT_WALK: &str = r#"module Light exposing (Light(..), describe)


type Light
    = Wait
    | Halt


describe : Light -> Light -> String
describe first second =
    case first of
        Wait ->
            "wait"

        Halt ->
            "halt"
"#;

    #[test]
    fn test_a_branch_inside_a_removed_branch_goes_with_it() {
        let (texts, message) =
            remove(&[("Light.elm", LIGHT)], "Light.elm", "Light", "Walk").unwrap();
        assert_eq!(texts[0], LIGHT_WITHOUT_WALK);
        assert!(
            message.contains("removed 1 pattern match branch(es)"),
            "{}",
            message
        );

        // In another module, qualified, with a case in a let and a lambda in
        // the removed branch, and a use in a case inside a branch that stays
        let main = r#"module Main exposing (main, pace)

import Light


pace : Light.Light -> Light.Light -> Int
pace first second =
    case first of
        Light.Walk ->
            let
                again =
                    \light ->
                        case light of
                            Light.Walk ->
                                Light.Walk

                            _ ->
                                light
            in
            List.length [ again second ]

        _ ->
            case second of
                Light.Halt ->
                    0

                _ ->
                    pace Light.Walk second


main : Int
main =
    pace Light.Wait Light.Halt
"#;
        let (texts, message) = remove(
            &[
                (
                    "Light.elm",
                    LIGHT_WITHOUT_WALK
                        .replace("= Wait", "= Walk\n    | Wait")
                        .as_str(),
                ),
                ("Main.elm", main),
            ],
            "Light.elm",
            "Light",
            "Walk",
        )
        .unwrap();
        assert_eq!(texts[0], LIGHT_WITHOUT_WALK);
        let start = main.find("        Light.Walk ->").unwrap();
        let end = main.find("        _ ->\n            case second").unwrap();
        let expected = format!("{}{}", &main[..start], &main[end..]).replace(
            "pace Light.Walk second",
            "pace (Debug.todo \"FIXME: Variant Removal: Walk\") second",
        );
        assert_eq!(texts[1], expected);
        assert!(
            message.contains("replaced 1 constructor usage(s)"),
            "{}",
            message
        );
        assert!(
            message.contains("removed 1 pattern match branch(es)"),
            "{}",
            message
        );
    }

    #[test]
    fn test_an_application_inside_a_replaced_one_goes_with_it() {
        let tree = "module Tree exposing (Tree(..), deep)\n\n\ntype Tree\n    = Leaf\n    | Node Tree\n\n\ndeep : Tree\ndeep =\n    Node (Node Leaf)\n\n\nwide : List Tree\nwide =\n    [ (Node Leaf), Leaf ]\n";
        let (texts, message) = remove(&[("Tree.elm", tree)], "Tree.elm", "Tree", "Node").unwrap();
        assert_eq!(
            texts[0],
            "module Tree exposing (Tree(..), deep)\n\n\ntype Tree\n    = Leaf\n\n\ndeep : Tree\ndeep =\n    (Debug.todo \"FIXME: Variant Removal: Node\")\n\n\nwide : List Tree\nwide =\n    [ (Debug.todo \"FIXME: Variant Removal: Node\"), Leaf ]\n"
        );
        assert!(
            message.contains("replaced 2 constructor usage(s)"),
            "{}",
            message
        );
    }

    #[test]
    fn test_a_line_that_begins_like_a_variant_of_the_type_is_a_use() {
        // The lines `|> Go` and `= Go n` stand above the type, and read like
        // the lines of its variants
        let signal = r#"module Signal exposing (Signal(..), start, twice)


start : Int -> Signal
start n =
    n
        |> Go


twice : Int -> Signal
twice n =
    let
        first
            = Go n
    in
    first


type Signal
    = Go Int
    | Stop
"#;
        let main = "module Main exposing (main)\n\nimport Signal exposing (Signal(..))\n\n\nmain : Int\nmain =\n    case Signal.start 3 of\n        Go n ->\n            n\n\n        Stop ->\n            0\n";
        let (texts, _) = remove(
            &[("Signal.elm", signal), ("Main.elm", main)],
            "Signal.elm",
            "Signal",
            "Go",
        )
        .unwrap();
        let todo = "(Debug.todo \"FIXME: Variant Removal: Go\")";
        assert_eq!(
            texts[0],
            signal
                .replace("        |> Go\n", &format!("        |> {}\n", todo))
                .replace("            = Go n\n", &format!("            = {}\n", todo))
                .replace("    = Go Int\n    | Stop\n", "    = Stop\n")
        );
        assert_eq!(
            texts[1],
            main.replace("        Go n ->\n            n\n\n", "")
        );
    }

    #[test]
    fn test_a_module_named_like_the_variant_is_no_use_of_it() {
        let route = "module Route exposing (Route(..))\n\n\ntype Route\n    = Home\n    | About\n";
        let page = "module Page.About exposing (view)\n\nimport Html exposing (Html, text)\n\n\nview : Html msg\nview =\n    text \"about\"\n";
        let main = r#"module Main exposing (main)

import Html exposing (Html, div, text)
import Html.Attributes as About
import Page.About
import Route exposing (Route(..))


page : Route -> Html msg
page route =
    case route of
        Home ->
            text "home"

        About ->
            text "about"


main : Html msg
main =
    div [ About.class "page" ] [ page Home, Page.About.view ]
"#;
        let (texts, _) = remove(
            &[
                ("Route.elm", route),
                ("Page/About.elm", page),
                ("Main.elm", main),
            ],
            "Route.elm",
            "Route",
            "About",
        )
        .unwrap();
        assert_eq!(texts[0], route.replace("\n    | About", ""));
        assert_eq!(texts[1], page);
        assert_eq!(
            texts[2],
            main.replace("\n\n        About ->\n            text \"about\"", "")
        );
    }

    #[test]
    fn test_uses_through_an_alias_an_exposing_list_and_a_port_module_are_replaced() {
        let light = "module Light exposing (Light(..))\n\n\ntype Light\n    = Walk\n    | Wait\n";
        let ports = r#"port module Ports exposing (send)

import Light as L exposing (Light(..))


port out : String -> Cmd msg


send : { config : { light : L.Light } } -> Cmd msg
send state =
    if state.config.light == L.Walk || state == { config = { light = Walk } } then
        out "walk"

    else
        out "wait"
"#;
        let main = "module Main exposing (lights)\n\nimport Light exposing (Light)\n\n\nlights : List Light\nlights =\n    [ Light.Walk, Light.Wait ]\n";
        let (texts, message) = remove(
            &[
                ("Light.elm", light),
                ("Ports.elm", ports),
                ("Main.elm", main),
            ],
            "Light.elm",
            "Light",
            "Walk",
        )
        .unwrap();
        let todo = "(Debug.todo \"FIXME: Variant Removal: Walk\")";
        assert_eq!(texts[0], light.replace("Walk\n    | ", ""));
        assert_eq!(
            texts[1],
            ports
                .replace("== L.Walk", &format!("== {}", todo))
                .replace("light = Walk", &format!("light = {}", todo))
        );
        assert_eq!(texts[2], main.replace("Light.Walk", todo));
        assert!(
            message.contains("replaced 3 constructor usage(s)"),
            "{}",
            message
        );
    }

    #[test]
    fn test_a_branch_that_would_match_nothing_goes_too() {
        let light = r#"module Light exposing (Light(..), name, order, pair, wrapped)


type Light
    = Walk
    | Wait
    | Halt


name : Light -> String
name light =
    case light of
        Wait ->
            "wait"

        Halt ->
            "halt"

        _ ->
            "walk"


order : Int -> Int -> String
order a b =
    case compare a b of
        LT ->
            "less"

        GT ->
            "more"

        _ ->
            "same"


pair : Light -> Int -> Bool -> String
pair light n flag =
    case ( light, n ) of
        ( Wait, _ ) ->
            "wait"

        ( Halt, _ ) ->
            "halt"

        ( _, 0 ) ->
            "zero"

        _ ->
            case ( light, flag ) of
                ( Wait, True ) ->
                    "yes"

                _ ->
                    "no"


wrapped : Maybe Light -> String
wrapped maybe =
    case maybe of
        Just Wait ->
            "wait"

        Just Halt ->
            "halt"

        Nothing ->
            "none"

        Just _ ->
            "walk"
"#;
        let (texts, message) =
            remove(&[("Light.elm", light)], "Light.elm", "Light", "Walk").unwrap();
        let mut expected = light.replace("    = Walk\n    | Wait\n", "    = Wait\n");
        for branch in [
            "\n\n        _ ->\n            \"walk\"",
            "        ( _, 0 ) ->\n            \"zero\"\n\n",
            "\n\n        Just _ ->\n            \"walk\"",
        ] {
            assert!(expected.contains(branch), "{}", branch);
            expected = expected.replacen(branch, "", 1);
        }
        // The catch-all of pair stays as the last branch, and loses its case
        let tail = "\n\n        _ ->\n            case ( light, flag ) of\n                ( Wait, True ) ->\n                    \"yes\"\n\n                _ ->\n                    \"no\"";
        expected = expected.replacen(tail, "", 1);
        assert_eq!(texts[0], expected);
        assert!(
            message.contains("removed 4 branch(es) that would match nothing"),
            "{}",
            message
        );
    }

    #[test]
    fn test_a_branch_that_may_match_nothing_changes_nothing() {
        // Whether `_` still matches a value depends on the variants of
        // Http.Error, which the tool does not know
        let light = r#"module Light exposing (Light(..), problem)

import Http


type Light
    = Walk
    | Wait
    | Halt


problem : Light -> Http.Error -> String
problem light error =
    case ( light, error ) of
        ( Wait, _ ) ->
            "wait"

        ( _, Http.Timeout ) ->
            "slow"

        ( Halt, Http.NetworkError ) ->
            "down"

        _ ->
            "other"
"#;
        let message = remove(&[("Light.elm", light)], "Light.elm", "Light", "Walk").unwrap_err();
        assert!(message.starts_with("No file was changed."), "{}", message);
        assert!(
            message.contains("the branch at src/Light.elm:24 may match nothing"),
            "{}",
            message
        );

        // A type of the project with variants of the same names is not
        // Http.Error, so it tells nothing either
        let net =
            "module Net exposing (Fault(..))\n\n\ntype Fault\n    = Timeout\n    | NetworkError\n";
        let importing = light.replace(
            "import Http\n",
            "import Http\nimport Net exposing (Fault(..))\n",
        );
        let message = remove(
            &[("Light.elm", &importing), ("Net.elm", net)],
            "Light.elm",
            "Light",
            "Walk",
        )
        .unwrap_err();
        assert!(
            message.contains("the branch at src/Light.elm:25 may match nothing"),
            "{}",
            message
        );

        // Through an alias of its module the project's type is told, and the
        // catch-all goes, since (Walk, N.NetworkError) was all that it took
        let told = importing
            .replace("import Net exposing (Fault(..))", "import Net as N")
            .replace("Http.Error", "N.Fault")
            .replace("Http.Timeout", "N.Timeout")
            .replace("Http.NetworkError", "N.NetworkError");
        let (texts, message) = remove(
            &[("Light.elm", &told), ("Net.elm", net)],
            "Light.elm",
            "Light",
            "Walk",
        )
        .unwrap();
        assert_eq!(
            texts[0],
            told.replace("    = Walk\n    | Wait\n", "    = Wait\n")
                .replace("\n\n        _ ->\n            \"other\"", "")
        );
        assert!(
            message.contains("removed 1 branch(es) that would match nothing"),
            "{}",
            message
        );
    }

    #[test]
    fn test_an_alias_of_a_custom_type_leaves_its_name_to_the_imported_variant() {
        // Only a record alias is a constructor, so `Ticket "x"` is the variant of Tickets
        let tickets = "module Tickets exposing (Ticket(..))\n\n\ntype Ticket\n    = Ticket String\n    | Closed\n";
        let main = "module Main exposing (Ticket, make)\n\nimport Tickets exposing (Ticket(..))\n\n\ntype alias Ticket =\n    Tickets.Ticket\n\n\nmake : Ticket\nmake =\n    Ticket \"x\"\n";
        let (texts, _) = remove(
            &[("Tickets.elm", tickets), ("Main.elm", main)],
            "Tickets.elm",
            "Ticket",
            "Ticket",
        )
        .unwrap();
        assert_eq!(texts[0], tickets.replace("Ticket String\n    | ", ""));
        assert_eq!(
            texts[1],
            main.replace(
                "Ticket \"x\"",
                "(Debug.todo \"FIXME: Variant Removal: Ticket\")"
            )
        );
    }

    #[test]
    fn test_add_variant_refuses_module_constructor_clash() {
        let src = "module Main exposing (Color(..), Other(..), Box)\n\n\ntype Color\n    = Red\n    | Blue\n\n\ntype Other\n    = Shared\n\n\ntype alias Box =\n    { size : Int }\n";
        let (dir, workspace) = project(&[("Main.elm", src)]);
        let uri = uri_of(&dir, "Main.elm");

        for (name, clash) in [
            ("Shared", "already declared by type 'Other'"),
            ("Box", "already declared by record type alias 'Box'"),
        ] {
            let prepared = workspace.prepare_add_variant(&uri, "Color", name);
            let reason = prepared.unwrap_err().to_string();
            assert!(reason.contains(clash), "{reason}");
        }
    }

    #[test]
    fn a_new_variant_takes_the_place_of_nothing_else() {
        let kinds = "module Kinds exposing (Kind(..))\n\n\ntype Kind\n    = New\n    | Old\n";
        let items = "module Items exposing (Item(..), a)\n\nimport Kinds exposing (Kind(..))\n\n\ntype Item\n    = Item\n    | Part\n\n\na =\n    Just New\n";
        let shop = "module Shop exposing (b, c)\n\nimport Items exposing (Item(..))\nimport Kinds exposing (Kind(..))\n\n\nb =\n    New\n\n\nc item =\n    case item of\n        Item ->\n            1\n\n        Part ->\n            2\n";
        let files = [
            ("Kinds.elm", kinds),
            ("Items.elm", items),
            ("Shop.elm", shop),
        ];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Items.elm");
        let refusal = |variant: &str| {
            let prepared = workspace.prepare_add_variant(&uri, "Item", variant);
            prepared.unwrap_err().to_string()
        };
        assert_eq!(
            refusal("Just"),
            "at src/Items.elm:12 Just names something else, which the new variant would take the place of"
        );
        assert_eq!(
            refusal("New"),
            "at src/Items.elm:12 New names something else, which the new variant would take the place of"
        );

        // Where its own module does not use the other one, a module that has both can
        let quiet = items.replace("Just New", "1");
        let files = [
            ("Kinds.elm", kinds),
            ("Items.elm", &quiet),
            ("Shop.elm", shop),
        ];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Items.elm");
        let prepared = workspace.prepare_add_variant(&uri, "Item", "New");
        assert_eq!(
            prepared.unwrap_err().to_string(),
            "at src/Shop.elm:8 New names something else, which the new variant would take the place of"
        );

        // One that has both and uses neither names the new one by its module
        let added = workspace.add_variant(&uri, "Item", "Old", None, None, false);
        let changes = added.unwrap().changes;
        assert!(edited(&dir, &changes, "Shop.elm").contains("\n\n        Items.Old ->\n"));
        assert!(edited(&dir, &changes, "Items.elm").contains("    | Old\n"));
        let alike = shop
            .replace("import Items ", "import Items as K ")
            .replace("import Kinds ", "import Kinds as K ");
        let files = [
            ("Kinds.elm", kinds),
            ("Items.elm", &quiet),
            ("Shop.elm", &alike),
        ];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Items.elm");
        let added = workspace.add_variant(&uri, "Item", "Old", None, None, false);
        assert_eq!(
            added.unwrap_err().to_string(),
            "No file was changed. 1 place(s) need a branch for Old that this tool cannot write: Shop:12 `case item of`. Add the variant and these branches by hand."
        );
    }
}
