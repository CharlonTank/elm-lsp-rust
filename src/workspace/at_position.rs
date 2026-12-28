//! What stands at a position of a file, for the calls that start from one: its
//! definition, its uses, and what a rename of it changes.

use lsp_types::{Location, Position, Range, TextEdit, Url};
use std::collections::{BTreeSet, HashMap};

use super::{CodeFix, Namespace, Target, VariantRemoval, Workspace};
use crate::field_inference::Found;
use crate::parser::LONG_SOURCE;
use crate::symbol::{ElmSymbol, SymbolKind};

pub(crate) type Changes = HashMap<Url, Vec<TextEdit>>;

/// What a name stands for
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Variant,
    Field,
    Type,
    Function,
    /// What a function or a branch names for itself
    Local,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Variant => "variant",
            Kind::Field => "field",
            Kind::Type => "type",
            Kind::Function => "function",
            Kind::Local => "local",
        }
    }
}

/// A rename that can be made
pub(crate) struct Renaming {
    pub kind: Kind,
    pub old_name: String,
    /// The type of a variant
    pub type_name: Option<String>,
    pub changes: Changes,
    /// Why there can be more uses of a field than the ones that change
    pub doubt: Option<String>,
    /// Whether it is a port, which JavaScript reaches by its name
    pub is_port: bool,
}

/// A custom type of a file, and one of its variants by its place among them
pub(crate) struct VariantAt {
    pub of: ElmSymbol,
    pub index: usize,
}

impl VariantAt {
    fn in_symbols(symbols: Vec<ElmSymbol>, position: Position) -> Option<Self> {
        symbols.into_iter().find_map(|of| {
            let mut variants = of.variants.iter();
            let index = variants.position(|variant| holds(&variant.range, position))?;
            Some(Self { of, index })
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.of.variants[self.index].name
    }

    /// The variants of the type but this one
    pub(crate) fn others(&self) -> Vec<&str> {
        let names = self.of.variants.iter().enumerate();
        let others = names.filter(|(index, _)| *index != self.index);
        others.map(|(_, variant)| variant.name.as_str()).collect()
    }
}

/// Whether a position is on a name, or right behind it
fn holds(name: &Range, position: Position) -> bool {
    name.start <= position && position <= name.end
}

/// The edits that write a name at each of these places
fn renamed(places: Vec<Location>, new_name: &str) -> Changes {
    let mut changes = Changes::new();
    for place in places {
        let edit = TextEdit::new(place.range, new_name.to_string());
        changes.entry(place.uri).or_default().push(edit);
    }
    changes
}

impl Workspace {
    /// The symbols of a file, with those that its declarations hold in
    /// themselves, unless it is so long that its syntax tree takes seconds
    pub(crate) fn symbols_in(&self, uri: &Url) -> Vec<ElmSymbol> {
        let source = self.source_of(uri.as_str());
        if source.is_some_and(|source| source.len() > LONG_SOURCE) {
            let path = uri.to_file_path().ok();
            let module = path.and_then(|path| self.find_module_by_path(&path));
            return module.map_or(Vec::new(), |module| module.symbols.clone());
        }
        let parsed = self.parse_uri(uri.as_str());
        parsed.map_or(Vec::new(), |(tree, source)| {
            self.parser.extract_symbols(&tree, &source)
        })
    }

    /// Why no call can start from a file that waits for its module name, such as
    /// a copy that still declares the module it was made from. The index holds
    /// nothing of that file, so the answer would come from other files: a rename
    /// that starts in the copy would edit the original.
    pub(crate) fn why_it_waits(&self, uri: &Url) -> Option<String> {
        let path = uri.to_file_path().ok()?;
        let (module_name, holder) = self.waits_behind(&path)?;
        let (path_name, holder) = (path.display(), holder.display());
        // Below a source directory the compiler never reads such a file, so it is a
        // copy, or misnamed. Elsewhere it can be a program of its own that the
        // compiler builds when given its path, and has to be told so with more care.
        Some(if self.is_in_source_directory(&path) {
            format!("{path_name} declares module {module_name}, which is the module of {holder}. Give it a name of its own with elm_rename_file, or edit its module line, and repeat the call.")
        } else {
            format!("{path_name} declares module {module_name}, and so does {holder}, which lies where a source directory spells that name. The index keeps one file for each module name, so it keeps nothing of this file, which is in no source directory, and no tool can start from it. If it is a copy, give it a name of its own with elm_rename_file and repeat the call.")
        })
    }

    /// The word at a position, with its qualifier if `qualified` says so
    fn word_at(&self, uri: &Url, position: Position, qualified: bool) -> Option<String> {
        let line = self.source_of(uri.as_str())?;
        let line = line.lines().nth(position.line as usize)?;
        let column = position.character as usize;
        // A column counts bytes. One past the end of the line names no word. One
        // inside a character of several bytes means that character.
        if column >= line.len() {
            return None;
        }
        let column = (0..=column).rev().find(|at| line.is_char_boundary(*at))?;
        let is_of_word = |c: char| c.is_alphanumeric() || c == '_' || (qualified && c == '.');
        let start = line[..column].trim_end_matches(is_of_word).len();
        let behind = line[column..].trim_start_matches(is_of_word).len();
        let word = &line[start..line.len() - behind];
        (!word.is_empty()).then(|| word.to_string())
    }

    pub(crate) fn variant_at(&self, uri: &Url, position: Position) -> Option<VariantAt> {
        VariantAt::in_symbols(self.symbols_in(uri), position)
    }

    /// What a rename finds at the position, with its name
    fn renamed_at(&self, uri: &Url, position: Position) -> Option<(Kind, String)> {
        if let Some(variant) = self.variant_at(uri, position) {
            return Some((Kind::Variant, variant.name().to_string()));
        }
        if let Some((name, _)) = self.field_name_at_position(uri, position) {
            return Some((Kind::Field, name));
        }
        self.symbols_in(uri).into_iter().find_map(|symbol| {
            let kind = match symbol.kind {
                SymbolKind::Type | SymbolKind::Alias => Kind::Type,
                SymbolKind::Function | SymbolKind::Port => Kind::Function,
            };
            let annotation = symbol.type_annotation_range;
            let is_on_it = annotation.is_some_and(|name| holds(&name, position))
                || symbol.is_position_on_name(position);
            is_on_it.then_some((kind, symbol.name))
        })
    }

    /// The namespaces in which a declaration has its name. A record alias takes
    /// along its constructor, which is the alias itself. A variant called like
    /// its type is not, and keeps its name.
    fn namespaces_of(&self, module: &str, name: &str, namespace: Namespace) -> Vec<Namespace> {
        if namespace != Namespace::Value && self.is_record_alias(module, name) {
            vec![Namespace::Type, Namespace::Constructor]
        } else {
            vec![namespace]
        }
    }

    pub(crate) fn definition_at(&self, uri: &Url, position: Position) -> Option<Location> {
        // The name of a field is no name of a declaration, so where type inference
        // cannot tell its record there is no definition to offer
        if self.field_name_at_position(uri, position).is_some() {
            return self.field_definition_at(uri, position);
        }
        // A parameter, a pattern variable, a `let` binding, or a declaration of the file
        if let Some(range) = self.local_definition(uri, position) {
            return Some(Location::new(uri.clone(), range));
        }
        let symbols = self.symbols_in(uri);
        if let Some(symbol) = symbols.iter().find(|it| it.is_position_on_name(position)) {
            return Some(Location::new(uri.clone(), symbol.definition_range));
        }
        let word = self.word_at(uri, position, false)?;
        let qualifier = self.qualifier_at(uri, position);
        let found = self.find_definition_from(uri, qualifier.as_deref(), &word)?;
        Some(Location::new(
            found.definition_uri.clone(),
            found.definition_range,
        ))
    }

    /// The uses of what stands at a position. Of a field, type inference tells
    /// which record each use belongs to, and where it cannot be sure the answer
    /// says so instead of a list.
    pub(crate) fn references_at(
        &self,
        uri: &Url,
        mut position: Position,
    ) -> Result<Vec<Location>, String> {
        // The first word of a declaration can be a keyword, and then stands for the name
        let symbols = self.symbols_in(uri);
        if let Some(symbol) = symbols.iter().find(|it| it.range.start == position) {
            position = symbol.definition_range.start;
        }
        if let Some(places) = self.resolved_references(uri, position) {
            return Ok(places);
        }
        if let Some(found) = self.field_references_at(uri, position) {
            return found.and_then(Found::all);
        }
        if let Some(places) = self.local_references(uri, position) {
            return Ok(places);
        }
        // Anything else by its text, such as a name of a package or the use of a local variable
        let word = self.word_at(uri, position, true);
        let name = word.as_deref().and_then(|word| word.rsplit('.').next());
        Ok(name.map_or(Vec::new(), |name| self.namesakes(name)))
    }

    /// The references of the function, the type or the variant that the name at
    /// the position resolves to: the places that its rename changes, and no
    /// namesake. A record alias and its constructor are one name. `None` for
    /// anything else, such as a local variable or a field.
    fn resolved_references(&self, uri: &Url, position: Position) -> Option<Vec<Location>> {
        let (module, name, namespace) = self.target_at(uri, position).ok()??;
        // In the order of the files and of the places in each. The name of a
        // record alias is both a type and a constructor, and counts once.
        let mut places = BTreeSet::new();
        for namespace in self.namespaces_of(&module, &name, namespace) {
            let target = Target {
                module: &module,
                name: &name,
                namespace,
            };
            for uses in self.uses_of(&target).ok()? {
                let ranges = uses
                    .places
                    .into_iter()
                    .map(|(range, _)| (range.start, range.end));
                places.extend(ranges.map(|(start, end)| (uses.uri.clone(), start, end)));
            }
        }
        let places = places.into_iter();
        let places = places.map(|(uri, start, end)| Location::new(uri, Range::new(start, end)));
        Some(places.collect())
    }

    /// What a rename of the name at a position changes, where that is what is
    /// `wanted`. In a draft, which is compiled before it is written, a field is
    /// renamed where the server can tell its record, and `doubt` says why there
    /// can be more uses of it.
    pub(crate) fn rename_at(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
        wanted: Option<Kind>,
        in_draft: bool,
    ) -> Result<Renaming, String> {
        if matches!(wanted, None | Some(Kind::Function)) {
            if let Some(local) = self.rename_local(uri, position, new_name) {
                return Ok(Renaming {
                    kind: Kind::Local,
                    old_name: local.old_name,
                    type_name: None,
                    changes: Changes::from([(uri.clone(), local.edits?)]),
                    doubt: None,
                    is_port: false,
                });
            }
        }
        let found = self.renamed_at(uri, position);
        let found_kind = found.as_ref().map(|(kind, _)| *kind);
        if let Some(wanted) = wanted.filter(|wanted| Some(*wanted) != found_kind) {
            let found = found_kind.map_or("unknown", Kind::name);
            return Err(format!(
                "Position is not on a {}. Found '{found}' instead. Use elm_rename_{} for this symbol.",
                wanted.name(),
                found_kind.map_or("...", Kind::name)
            ));
        }
        let (kind, old_name) = found.ok_or("No symbol found at this position")?;
        let not_possible = || format!("Rename not possible for this {}", kind.name());
        let mut doubt = None;
        let changes = if kind == Kind::Field {
            let found = self.rename_field_at(uri, position, new_name);
            let found = found.ok_or_else(not_possible)??.in_draft(in_draft)?;
            doubt = found.doubt.map(|doubt| doubt.reason);
            renamed(found.uses, new_name)
        } else {
            self.rename_declared(uri, kind, &old_name, new_name)?
        };
        if changes.is_empty() {
            return Err(not_possible());
        }
        let variant = self.variant_at(uri, position);
        let mut symbols = self.symbols_in(uri).into_iter();
        let is_port = |it: ElmSymbol| it.kind == SymbolKind::Port && it.name == old_name;
        Ok(Renaming {
            kind,
            is_port: symbols.any(is_port),
            old_name,
            type_name: variant.map(|variant| variant.of.name),
            changes,
            doubt,
        })
    }

    /// The edits that rename a variant, a type or a function that the file
    /// declares: its declaration and the uses that resolve to it, and no
    /// namesake. None for what is declared in no module of the index, such as a
    /// function in a `let`, and an error, which names the place, for a rename
    /// that would change what a name means.
    fn rename_declared(
        &self,
        uri: &Url,
        kind: Kind,
        name: &str,
        new_name: &str,
    ) -> Result<Changes, String> {
        let module = self.get_module_name_from_uri(uri);
        if kind != Kind::Variant && self.is_needed_by_lamdera(&module, name) {
            return Err(format!(
                "Cannot rename {name}: Lamdera needs it in {module}. No file was changed"
            ));
        }
        let namespaces = match kind {
            Kind::Variant => vec![Namespace::Constructor],
            Kind::Type => self.namespaces_of(&module, name, Namespace::Type),
            _ => vec![Namespace::Value],
        };
        let mut changes = Changes::new();
        for namespace in namespaces {
            let target = Target {
                module: &module,
                name,
                namespace,
            };
            let places = self.rename_references(&target, new_name);
            let places = places.unwrap_or_else(|error| Err(error.to_string()));
            let places = places.map_err(|reason| {
                format!("Cannot rename {name} to {new_name}: {reason}. No file was changed")
            })?;
            for (uri, edits) in renamed(places, new_name) {
                let known = changes.entry(uri).or_default();
                // The name of a record alias is found as a type and as a constructor
                known.extend(
                    edits
                        .into_iter()
                        .filter(|edit| !known.contains(edit))
                        .collect::<Vec<_>>(),
                );
            }
        }
        Ok(changes)
    }

    /// What the removal of a variant changes, or why it cannot be made
    pub(crate) fn removal_of(
        &self,
        uri: &Url,
        variant: &VariantAt,
    ) -> Result<VariantRemoval, String> {
        let planned = self.plan_variant_removal(uri, &variant.of.name, variant.name());
        planned.map_err(|reason| reason.to_string())
    }

    /// The code actions at a position: the imports that are missing there, then
    /// what the module can expose
    pub(crate) fn fixes_at(&self, uri: &Url, position: Position) -> Vec<CodeFix> {
        let imports = self.import_fixes(uri, position).into_iter();
        imports.chain(self.expose_fixes(uri, position)).collect()
    }
}
