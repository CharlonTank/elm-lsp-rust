//! A declaration as somebody reads it who is going to use it or to change it:
//! its whole text, the types that it names, and every place that uses it.

use lsp_types::{Position, Url};
use std::collections::BTreeMap;
use std::ops::Range as Span;
use std::path::Path;
use tree_sitter::Tree;

use super::declarations::{top_level, TopLevel};
use super::file_operations::position_of;
use super::folding::{folded, Subject};
use super::resolve::{walk, Declared, ModuleView, Namespace, Occurrence, Target};
use super::{ElmModule, Workspace};
use crate::elm_scan::{code_of, contains_whole_word, place_in, scan_elm_decls, DeclKind};
use crate::failure::Outcome;
use crate::field_inference::words;
use crate::parallel::in_parallel;
use crate::parser::line_end;
use crate::text::changes::line_starts;

/// Who reads the declarations that are shown
#[derive(Debug, Default)]
pub struct Reader {
    /// The names of what they work on, each with the file that it is looked for
    /// from. Of a long declaration only what is about these is shown.
    pub about: Vec<(Url, String)>,
    /// The declarations that they want whole all the same, as Page.Home.view
    pub whole: Vec<String>,
}

/// What there is to show for some names, and why there is nothing for others
#[derive(Debug, Default)]
pub struct ShownNames {
    pub shown: Vec<Shown>,
    pub missing: Vec<String>,
}

#[derive(Debug)]
pub struct Shown {
    pub declaration: ShownDeclaration,
    /// The types of the project that its own type names, or that it consists of
    pub types: Vec<ShownDeclaration>,
    /// The variant or the field of the type that was asked for, whose uses these
    /// are then. Those of a type are the ones of its variants too.
    pub part: Option<String>,
    pub uses: Vec<ShownUse>,
}

#[derive(Debug, PartialEq)]
pub struct ShownDeclaration {
    pub uri: Url,
    pub module: String,
    pub name: String,
    /// The line on which it begins, with its doc comment
    pub line: u32,
    /// Its text, or that with "…" for the parts of a long one that are left out
    pub text: String,
    pub is_folded: bool,
}

impl ShownDeclaration {
    /// Its name with that of its module in front
    pub fn full_name(&self) -> String {
        format!("{}.{}", self.module, self.name)
    }
}

impl Shown {
    /// The name of what was asked for
    pub fn name(&self) -> &str {
        self.part.as_deref().unwrap_or(&self.declaration.name)
    }
}

#[derive(Debug, PartialEq)]
pub struct ShownUse {
    pub uri: Url,
    pub line: u32,
    /// The top-level declaration that it stands in
    pub declaration: String,
    /// The code of its line
    pub code: String,
    /// The variant that it uses of the type that is shown, where it does not
    /// name the type
    pub variant: Option<String>,
    /// Whether it stands in one of the project's tests, which come last
    pub in_tests: bool,
}

/// The most types that an answer names which have a field of the same name
const NAMED_TYPES: usize = 10;

/// What a name stands for that somebody wants to see
struct Meant<'w> {
    view: ModuleView<'w>,
    declaration: TopLevel,
    /// What of the type was asked for, where it was not all of it
    part: Option<Part>,
}

/// A part of a type that has a name
enum Part {
    Variant(String),
    /// A field, and where the type names it
    Field(String, Position),
}

impl Part {
    fn name(&self) -> &str {
        match self {
            Part::Variant(name) | Part::Field(name, _) => name,
        }
    }
}

/// Why there is nothing to show for a name
enum NotShown {
    /// Its module does not declare it, and no other one that could be meant does
    Undeclared {
        module: String,
        name: String,
    },
    Because(String),
}

impl From<String> for NotShown {
    fn from(reason: String) -> Self {
        NotShown::Because(reason)
    }
}

impl Workspace {
    /// Show what each of the names stands for: a declaration of the file at
    /// `uri`, or of another module where that has it in front or is the only
    /// one to declare such a name. For a variant it is the type that has it, and
    /// for a field too, which can have its type in front, as in Ticket.status.
    /// A file that is no module of the project, as its elm.json, stands for
    /// the project as a whole.
    pub fn show(&self, uri: &Url, names: &[String], reader: &Reader) -> ShownNames {
        let declared = self.all_declarations();
        let mut told = ShownNames::default();
        let mut found: Vec<Meant> = Vec::new();
        let mut undeclared: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in names {
            match self.meant_by(uri, name, &declared) {
                Ok(meant) => found.push(meant),
                Err(NotShown::Because(reason)) => told.missing.push(reason),
                Err(NotShown::Undeclared { module, name }) => {
                    undeclared.entry(module).or_default().push(name)
                }
            }
        }
        for (module, names) in undeclared {
            let declares: Vec<&str> = self
                .modules
                .get(&module)
                .into_iter()
                .flat_map(|indexed| &indexed.symbols)
                .map(|symbol| symbol.name.as_str())
                .take(60)
                .collect();
            told.missing.push(format!(
                "{module} declares no {}. It declares {}",
                names.join(", "),
                declares.join(", ")
            ));
        }
        let subject = self.subject_of(reader, &declared);
        let mut uses = match self.uses_shown(&found) {
            Ok(uses) => uses,
            Err(error) => {
                told.missing.push(error.to_string());
                return told;
            }
        };
        for (meant, uses) in found.iter().zip(&mut uses) {
            if let Some(Part::Field(name, at)) = &meant.part {
                told.missing
                    .extend(self.add_uses_of_field(name, *at, meant, uses));
            }
        }
        let shown = found.iter().zip(uses).map(|(meant, uses)| Shown {
            types: self.types_named_in(meant, &declared),
            declaration: shown_to(reader, meant, &found, &subject),
            part: meant.part.as_ref().map(|part| part.name().to_string()),
            uses,
        });
        told.shown.extend(shown);
        told
    }

    /// The names of what somebody works on, and of a type those of its variants:
    /// code that works on a record names its fields, and seldom the record. A name
    /// that the project does not declare stands for itself.
    fn subject_of(&self, reader: &Reader, declared: &BTreeMap<String, Declared>) -> Subject {
        let mut subject = Subject::default();
        for (uri, name) in &reader.about {
            let Ok(meant) = self.meant_by(uri, name, declared) else {
                subject.add(name.rsplit('.').next().unwrap_or(name));
                continue;
            };
            if let Some(Part::Field(name, _)) = &meant.part {
                subject.add(name);
            }
            if meant.is_alias() {
                continue;
            }
            for target in meant.targets() {
                match target.namespace {
                    Namespace::Constructor => subject.add_variant(target.name),
                    _ => subject.add(target.name),
                }
            }
        }
        subject
    }

    fn meant_by(
        &self,
        uri: &Url,
        name: &str,
        declared: &BTreeMap<String, Declared>,
    ) -> Result<Meant<'_>, NotShown> {
        self.declared_by(uri, name, declared).or_else(|reason| {
            let field = self.field_meant_by(uri, name, declared)?;
            field.ok_or(reason)
        })
    }

    /// The record type with the field that a name stands for, which can have the
    /// type in front, and that its module. It is `None` where none has it.
    fn field_meant_by(
        &self,
        uri: &Url,
        name: &str,
        declared: &BTreeMap<String, Declared>,
    ) -> Result<Option<Meant<'_>>, String> {
        let name = name.trim();
        let (of_type, field) = match name.rsplit_once('.') {
            Some((of_type, field)) => (Some(of_type), field),
            None => (None, name),
        };
        if !field.starts_with(char::is_lowercase) {
            return Ok(None);
        }
        let types = match of_type {
            Some(of_type) => self.named(uri, of_type, declared).into_iter().collect(),
            None => self.types_with_field(field),
        };
        let mut found = Vec::new();
        for (module, type_name) in types {
            let Some(indexed) = self.modules.get(&module) else {
                continue;
            };
            let Some((view, declarations)) = self.read_for(&type_name, indexed) else {
                continue;
            };
            let named = declarations
                .into_iter()
                .find(|one| one.is_type && one.name == type_name);
            let Some(declaration) = named else {
                continue;
            };
            let Some(at) = place_of_field(&view.source, &declaration, field) else {
                continue;
            };
            found.push(Meant {
                view,
                declaration,
                part: Some(Part::Field(field.to_string(), at)),
            });
        }
        if found.len() > 1 {
            let named = found.iter().take(NAMED_TYPES).map(|one| {
                let (module, name) = (&one.view.module.module_name, &one.declaration.name);
                format!("{module}.{name}.{field}")
            });
            let named: Vec<String> = named.collect();
            let more = if found.len() > named.len() {
                ", …"
            } else {
                ""
            };
            return Err(format!(
                "Several types have a field {field}: {}{more}",
                named.join(", ")
            ));
        }
        Ok(found.pop())
    }

    /// The module and the name of each type of the project that has a field
    fn types_with_field(&self, field: &str) -> Vec<(String, String)> {
        let modules: Vec<_> = self.iter_non_evergreen_modules().collect();
        let in_each = in_parallel(&modules, |(module, uri)| {
            let source = self.source_arc(uri.as_str());
            let source = source.filter(|source| contains_whole_word(source, field));
            let scanned = source.as_deref().and_then(scan_elm_decls);
            let (Some(source), Some(scanned)) = (source, scanned) else {
                return Vec::new();
            };
            let types = scanned.entries.into_iter().filter(|one| {
                matches!(one.kind, DeclKind::Type | DeclKind::TypeAlias)
                    && field_in(&source[one.span.start_byte..one.span.end_byte], field).is_some()
            });
            types
                .map(|one| (module.module_name.clone(), one.name))
                .collect()
        });
        let mut types: Vec<(String, String)> = in_each.into_iter().flatten().collect();
        types.sort();
        types
    }

    fn declared_by(
        &self,
        uri: &Url,
        name: &str,
        declared: &BTreeMap<String, Declared>,
    ) -> Result<Meant<'_>, NotShown> {
        let (module, name) = self.named(uri, name, declared)?;
        let indexed = self
            .modules
            .get(&module)
            .ok_or(format!("There is no module {module}"))?;
        let (view, declarations) = self
            .read_for(&name, indexed)
            .ok_or(format!("The module {module} could not be read"))?;
        let (name, part) = match indexed.type_of_variant(&name) {
            Some(type_name) if !indexed.declares(Namespace::Type, &name) => {
                (type_name.to_string(), Some(Part::Variant(name)))
            }
            _ => (name, None),
        };
        let declaration = declarations
            .into_iter()
            .find(|one| one.name == name)
            .ok_or(NotShown::Undeclared { module, name })?;
        Ok(Meant {
            view,
            declaration,
            part,
        })
    }

    /// The name of the module that a file of the project has
    fn module_at_uri(&self, uri: &Url) -> Option<&String> {
        let module = self.find_module_by_path(&uri.to_file_path().ok()?)?;
        Some(&module.module_name)
    }

    /// The module and the name that are meant by a name with or without a
    /// module in front. The `Err` lists the modules that can be meant.
    fn named(
        &self,
        uri: &Url,
        name: &str,
        declared: &BTreeMap<String, Declared>,
    ) -> Result<(String, String), String> {
        let Some((qualifier, name)) = name.trim().rsplit_once('.') else {
            let (own, name) = (self.module_at_uri(uri), name.trim());
            let spaces = [Namespace::Value, Namespace::Type, Namespace::Constructor];
            let has_it = |module: &Declared| spaces.iter().any(|space| module.has(*space, name));
            let there: Vec<&String> = declared
                .iter()
                .filter(|(_, module)| has_it(module))
                .map(|(module, _)| module)
                .collect();
            return match (own, &there[..]) {
                (_, [only]) => Ok((only.to_string(), name.to_string())),
                (Some(own), _) if there.is_empty() || there.contains(&own) => {
                    Ok((own.clone(), name.to_string()))
                }
                (_, []) => Err(format!("No module of the project declares {name}")),
                (own, _) => {
                    let first = there.iter().take(10);
                    let first: Vec<String> =
                        first.map(|module| format!("{module}.{name}")).collect();
                    let more = if there.len() > first.len() {
                        ", …"
                    } else {
                        ""
                    };
                    let first = first.join(", ");
                    Err(match own {
                        Some(own) => format!("{own} declares no {name}. There is {first}{more}"),
                        None => format!("Several modules declare {name}: {first}{more}"),
                    })
                }
            };
        };
        if declared.contains_key(qualifier) {
            return Ok((qualifier.to_string(), name.to_string()));
        }
        // The file may call the module by another name
        let module = self
            .module_at_uri(uri)
            .and_then(|own| self.modules.get(own));
        let imports = module.map(|module| &module.imports);
        let called_so = imports.into_iter().flatten().find(|import| {
            import.alias.as_deref() == Some(qualifier) && declared.contains_key(&import.module_name)
        });
        match called_so {
            Some(import) => Ok((import.module_name.clone(), name.to_string())),
            None => Err(format!("The project has no module {qualifier}")),
        }
    }

    /// The declarations of the types that the type of a value names, or that a
    /// type or the field of one consists of, in the order in which it names them
    fn types_named_in(
        &self,
        meant: &Meant,
        declared: &BTreeMap<String, Declared>,
    ) -> Vec<ShownDeclaration> {
        let (shown, view) = (&meant.declaration, &meant.view);
        let stretch = match (&shown.annotation, &meant.part) {
            (Some(annotation), _) => annotation.clone(),
            (None, Some(Part::Field(name, _))) => type_of_field(&view.source, shown, name),
            (None, _) if shown.is_type => shown.code..shown.end,
            (None, _) => return Vec::new(),
        };
        let [start, end] = [stretch.start, stretch.end].map(|at| position_of(&view.source, at));
        let named_there = start..end;
        let mut named: Vec<(String, String)> = Vec::new();
        let mut visit = |occurrence: Occurrence, bound: &[&str]| {
            let is_type = occurrence.namespace == Namespace::Type;
            if !is_type || !named_there.contains(&occurrence.range.start) {
                return;
            }
            let Some(module) = self.resolve_occurrence(declared, view.module, &occurrence, bound)
            else {
                return;
            };
            let type_name = (module.to_string(), occurrence.name.to_string());
            let is_itself = module == view.module.module_name && occurrence.name == shown.name;
            if !is_itself && !named.contains(&type_name) {
                named.push(type_name);
            }
        };
        // The tree of a long file can lack most fields of a type
        let is_cut = shown.is_type && !view.is_whole;
        let stretches = std::slice::from_ref(&stretch);
        let whole = is_cut.then(|| self.parser.parse_stretches(&view.source, stretches));
        let whole = whole.flatten();
        let root = whole.as_ref().unwrap_or(&view.tree).root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            if stretch.start < node.end_byte() && node.start_byte() < stretch.end {
                walk(node, &view.source, &mut Vec::new(), &mut visit);
            }
        }

        named
            .into_iter()
            .filter_map(|(module, name)| {
                let (view, declarations) = self.read_for(&name, self.modules.get(&module)?)?;
                let named = declarations.iter().find(|one| one.name == name)?;
                Some(shown_as(named, &view))
            })
            .collect()
    }

    /// A module and its declarations, of which those of a long file are read
    /// that have a name in their code
    fn read_for(&self, name: &str, module: &ElmModule) -> Option<(ModuleView<'_>, Vec<TopLevel>)> {
        let is_wanted = |code: &str| code.contains(name);
        let view = self.view_at(&module.path, is_wanted).ok()??;
        let declarations = top_level(&view.tree, &view.source).unwrap_or_default();
        Some((view, declarations))
    }

    /// For each declaration, the places outside it that use what it declares, or
    /// the `variant` that it has. The project is read once for all of them.
    fn uses_shown(&self, found: &[Meant]) -> Outcome<Vec<Vec<ShownUse>>> {
        // By target, the place in `found` of the one that it is of
        let mut owners = Vec::new();
        let mut targets = Vec::new();
        for (at, meant) in found.iter().enumerate() {
            targets.extend(meant.targets());
            owners.resize(targets.len(), at);
        }
        let none = || -> Vec<Vec<ShownUse>> { found.iter().map(|_| Vec::new()).collect() };
        let is_test = self.is_test();
        let in_each = self.map_uses_of_each(&targets, |module| {
            let file = UsedIn::of(&module.uri, &module.tree, &module.source, &is_test);
            let mut uses = none();
            for (index, range, is_declaration) in &module.places {
                let shown = &found[owners[*index]].declaration;
                let view = &found[owners[*index]].view;
                let uses = &mut uses[owners[*index]];
                // An import or an exposing list is no use
                let Some((holder, there)) = file.at(range.start).filter(|_| !is_declaration) else {
                    continue;
                };
                if module.uri == view.uri && holder.start == shown.start {
                    continue;
                }
                let name = targets[*index].name;
                let variant = (shown.is_type && name != shown.name).then_some(name);
                if let Some(last) = uses.last_mut().filter(|last| last.line == there.line) {
                    last.variant.take_if(|_| variant.is_none());
                    continue;
                }
                uses.push(ShownUse {
                    variant: variant.map(str::to_string),
                    ..there
                });
            }
            uses
        })?;
        let mut all = none();
        for in_one in in_each {
            for (uses, there) in all.iter_mut().zip(in_one) {
                uses.extend(there);
            }
        }
        for uses in &mut all {
            uses.sort_by_key(|one| one.in_tests);
        }
        Ok(all)
    }

    /// Add the places outside a type that give or read its field, which stands
    /// at a place of that type, one for each line. Returns why there can be more.
    fn add_uses_of_field(
        &self,
        name: &str,
        at: Position,
        meant: &Meant,
        uses: &mut Vec<ShownUse>,
    ) -> Option<String> {
        let owner = &meant.declaration;
        let unknown = |reason: String| Some(format!("The uses of {}.{name}: {reason}", owner.name));
        let found = match self.field_references_at(&meant.view.uri, at)? {
            Ok(found) => found,
            Err(reason) => return unknown(reason),
        };
        let mut places: BTreeMap<Url, Vec<Position>> = BTreeMap::new();
        for location in found.uses {
            places
                .entry(location.uri)
                .or_default()
                .push(location.range.start);
        }
        let is_test = self.is_test();
        for (uri, mut places) in places {
            let is_wanted = |code: &str| code.contains(name);
            let Some((tree, source)) = self.parse_wanted(uri.as_str(), is_wanted) else {
                continue;
            };
            let file = UsedIn::of(&uri, &tree, &source, &is_test);
            places.sort();
            places.dedup_by_key(|place| place.line);
            let there = places.into_iter().filter_map(|place| file.at(place));
            let is_elsewhere =
                |holder: &TopLevel| uri != meant.view.uri || holder.start != owner.start;
            uses.extend(
                there
                    .filter(|(holder, _)| is_elsewhere(holder))
                    .map(|(_, there)| there),
            );
        }
        uses.sort_by_key(|one| one.in_tests);
        found.doubt.and_then(|doubt| unknown(doubt.reason))
    }
}

/// A file with places that use something
struct UsedIn<'f> {
    uri: &'f Url,
    source: &'f str,
    starts: Vec<usize>,
    declarations: Vec<TopLevel>,
    in_tests: bool,
}

impl<'f> UsedIn<'f> {
    fn of(uri: &'f Url, tree: &Tree, source: &'f str, is_test: &impl Fn(&Path) -> bool) -> Self {
        UsedIn {
            uri,
            source,
            starts: line_starts(source),
            declarations: top_level(tree, source).unwrap_or_default(),
            in_tests: uri.to_file_path().is_ok_and(|path| is_test(&path)),
        }
    }

    /// The use at a place, with the declaration that it stands in, if any does
    fn at(&self, place: Position) -> Option<(&TopLevel, ShownUse)> {
        let start = *self.starts.get(place.line as usize)?;
        let at = start + place.character as usize;
        let mut declarations = self.declarations.iter();
        let holder = declarations.find(|one| (one.start..one.end).contains(&at))?;
        let there = ShownUse {
            uri: self.uri.clone(),
            line: place.line,
            declaration: holder.name.clone(),
            code: self.source[start..line_end(self.source, at)]
                .trim()
                .to_string(),
            variant: None,
            in_tests: self.in_tests,
        };
        Some((holder, there))
    }
}

/// Where the code of a type names a field that it has
fn field_in(code: &str, field: &str) -> Option<usize> {
    let mut before = "";
    for piece in code_of(code) {
        for name in words(piece).filter(|name| *name == field) {
            let start = place_in(piece, name);
            let behind = piece[start + name.len()..].trim_start();
            // A comment can stand between the comma and the name
            let above = Some(piece[..start].trim_end()).filter(|above| !above.is_empty());
            let is_field = above.unwrap_or(before).ends_with(['{', ',', '|']);
            if is_field && behind.starts_with(':') {
                return Some(place_in(code, name));
            }
        }
        before = Some(piece.trim_end())
            .filter(|piece| !piece.is_empty())
            .unwrap_or(before);
    }
    None
}

/// The type that a declaration has for a field: up to the line on which the next
/// one begins, or to where the record ends
fn type_of_field(source: &str, declaration: &TopLevel, field: &str) -> Span<usize> {
    let code = &source[declaration.code..declaration.end];
    let start = field_in(code, field).unwrap_or(0);
    let mut depth = 0;
    let end = code[start..].char_indices().find(|(_, letter)| {
        match letter {
            '(' | '{' => depth += 1,
            ')' | '}' => depth -= 1,
            _ => {}
        }
        depth < 0 || depth == 0 && *letter == ','
    });
    let end = end.map_or(code.len(), |(at, _)| start + at);
    declaration.code + start..declaration.code + end
}

/// The position of the field in the type that declares it
fn place_of_field(source: &str, declaration: &TopLevel, field: &str) -> Option<Position> {
    let at = field_in(&source[declaration.code..declaration.end], field)?;
    Some(position_of(source, declaration.code + at))
}

impl Meant<'_> {
    fn is_of_same(&self, other: &Meant) -> bool {
        self.view.uri == other.view.uri && self.declaration.start == other.declaration.start
    }

    fn is_alias(&self) -> bool {
        let mut words = self.view.source[self.declaration.code..].split_whitespace();
        self.declaration.is_type && words.nth(1) == Some("alias")
    }

    /// What the uses of it name: the variant that somebody asks for, or the
    /// declaration itself and all its variants. A field has none, as only the
    /// types of the records tell which it is.
    fn targets(&self) -> Vec<Target<'_>> {
        let module = &self.view.module;
        let target = |namespace, name| Target {
            module: &module.module_name,
            name,
            namespace,
        };
        let name = self.declaration.name.as_str();
        match &self.part {
            Some(Part::Variant(variant)) => {
                return vec![target(Namespace::Constructor, variant)];
            }
            Some(Part::Field(..)) => return Vec::new(),
            None => {}
        }
        if !self.declaration.is_type {
            return vec![target(Namespace::Value, name)];
        }
        let mut targets = vec![target(Namespace::Type, name)];
        let constructors = module.constructors_of(name).into_iter();
        targets.extend(constructors.map(|name| target(Namespace::Constructor, name)));
        targets
    }
}

/// A declaration for somebody who asks for it by its name: a long one without
/// what says nothing of their `subject`, unless they want it whole. Who asks for
/// fields of a type reads what is around those, `all` that were asked for.
fn shown_to(reader: &Reader, meant: &Meant, all: &[Meant], subject: &Subject) -> ShownDeclaration {
    let shown = shown_as(&meant.declaration, &meant.view);
    let name = format!("{}.{}", shown.module, shown.name);
    if reader.whole.contains(&name) {
        return shown;
    }
    let mut fields = Subject::default();
    for one in all.iter().filter(|one| one.is_of_same(meant)) {
        if let Some(Part::Field(name, _)) = &one.part {
            fields.add(name);
        }
    }
    let subject = match &meant.part {
        Some(Part::Field(..)) => &fields,
        _ => subject,
    };
    let line = shown.line as usize;
    match folded(&meant.view.source, &meant.declaration, line, subject) {
        Some(text) => ShownDeclaration {
            is_folded: true,
            text,
            ..shown
        },
        None => shown,
    }
}

fn shown_as(declaration: &TopLevel, view: &ModuleView) -> ShownDeclaration {
    ShownDeclaration {
        uri: view.uri.clone(),
        module: view.module.module_name.clone(),
        name: declaration.name.clone(),
        line: view.source[..declaration.start].matches('\n').count() as u32,
        text: view.source[declaration.start..declaration.end]
            .trim_end()
            .to_string(),
        is_folded: false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{project, uri_of};
    use super::{Reader, Shown, ShownNames, Url, Workspace};

    /// What there is to show for some names to somebody who reads all of it
    fn show(workspace: &Workspace, uri: &Url, names: &[&str]) -> ShownNames {
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        workspace.show(uri, &names, &Reader::default())
    }

    fn only(mut told: ShownNames) -> Shown {
        assert_eq!((told.shown.len(), &told.missing[..]), (1, &[][..]));
        told.shown.remove(0)
    }

    const TICKET: &str = "module Ticket exposing (..)


type Status
    = Open
    | Closed


type alias Ticket =
    { title : String
    , status : { now : Status, before : List Status }
    , {- who has it -} owner : Maybe Owner
    , age : Int
    }


type alias Owner =
    { name : String }


close : Ticket -> Ticket
close ticket =
    { ticket | owner = Nothing }


ownerOf : Ticket -> String
ownerOf { owner, title } =
    Maybe.withDefault title (Maybe.map .name owner)
";
    const DESK: &str = "module Desk exposing (..)

import Ticket exposing (Ticket)


type alias Desk =
    { title : String, owner : String }


new : Ticket
new =
    { title = \"\"
    , status = { now = Ticket.Open, before = [] }
    , owner =
        Just { name = \"Ann\" }
    , age = 0
    }


label : Desk -> Ticket -> String
label desk ticket =
    desk.owner
        ++ (case ticket.owner of
                Just { name } ->
                    name

                Nothing ->
                    \"\"
           )
";

    #[test]
    fn a_field_shows_its_type_and_the_code_that_gives_and_reads_it() {
        let (dir, workspace) = project(&[("Ticket.elm", TICKET), ("Desk.elm", DESK)]);
        let uri = uri_of(&dir, "Desk.elm");
        for name in ["Ticket.Ticket.owner", "Ticket.owner"] {
            let shown = only(show(&workspace, &uri, &[name]));
            assert_eq!(shown.declaration.name, "Ticket", "{name}");
            assert_eq!(shown.part.as_deref(), Some("owner"), "{name}");
            let types: Vec<_> = shown.types.iter().map(|one| one.name.as_str()).collect();
            assert_eq!(types, ["Owner"], "{name}");
            let uses = shown.uses.into_iter();
            let uses: Vec<_> = uses.map(|one| (one.declaration, one.code)).collect();
            let expected = [
                ("new", ", owner ="),
                ("label", "++ (case ticket.owner of"),
                ("close", "{ ticket | owner = Nothing }"),
                ("ownerOf", "ownerOf { owner, title } ="),
                ("ownerOf", "Maybe.withDefault title (Maybe.map .name owner)"),
            ];
            let expected = expected.map(|(name, code)| (name.to_string(), code.to_string()));
            assert_eq!(uses, expected, "{name}");
        }
        // A name that one type has needs none in front, and a field in another field is one too
        for (name, types) in [("age", &[][..]), ("before", &["Status"])] {
            let shown = only(show(&workspace, &uri, &[name]));
            assert_eq!(shown.declaration.name, "Ticket", "{name}");
            let named: Vec<_> = shown.types.iter().map(|one| one.name.as_str()).collect();
            assert_eq!(named, types, "{name}");
        }
        let told = show(&workspace, &uri, &["owner", "Ticket.color", "color"]);
        assert_eq!(told.shown.len(), 0);
        assert_eq!(
            told.missing,
            [
                "Several types have a field owner: Desk.Desk.owner, Ticket.Ticket.owner",
                "Desk declares no color. It declares Desk, new, label",
                "Ticket declares no color. It declares Status, Ticket, Owner, close, ownerOf",
            ]
        );
    }

    #[test]
    fn of_a_long_type_the_fields_are_shown_that_were_asked_for() {
        let field =
            |n: usize| format!("    , text{n} : String -- the text of number {n} in this app\n");
        let fields = |numbers: std::ops::Range<usize>| numbers.map(field).collect::<String>();
        let long = format!(
            "module Words exposing (..)\n\n\ntype alias Words =\n    {{ first : String\n{}    , open : String\n{}    , closed : String\n{}    }}\n",
            fields(0..40),
            fields(40..80),
            fields(80..120)
        );
        let (dir, workspace) = project(&[("Words.elm", &long)]);
        let uri = uri_of(&dir, "Words.elm");
        let told = show(&workspace, &uri, &["Words.open", "Words.closed"]);
        for shown in &told.shown {
            assert!(shown.declaration.is_folded);
            assert_eq!(
                shown.declaration.text,
                "type alias Words =
    … 5-45
    , open : String
    … 47-86
    , closed : String
    … 88-128"
            );
        }
        assert_eq!(told.shown.len(), 2);

        // All of it for who asks for all of it, and for who works on something else
        let whole = |about: &[&str], whole: &[&str]| {
            let reader = Reader {
                about: about
                    .iter()
                    .map(|name| (uri.clone(), name.to_string()))
                    .collect(),
                whole: whole.iter().map(|name| name.to_string()).collect(),
            };
            let names = ["Words".to_string()];
            !only(workspace.show(&uri, &names, &reader))
                .declaration
                .is_folded
        };
        assert!(whole(&[], &[]));
        assert!(whole(&["Words"], &[]));
        assert!(!whole(&["Words.open"], &[]));
        assert!(!whole(&["closed"], &["Words.Other"]));
        assert!(whole(&["closed"], &["Words.Words"]));
    }

    const SHAPE: &str = "module Shape exposing (Shape(..), area)

import Unit exposing (Length)


type Shape
    = Square Length
    | Round Length


{-| How much it covers
-}
area : Shape -> Float -> Unit.Area
area shape factor =
    case shape of
        Square length ->
            length * length * factor

        Round length ->
            area (Square length) factor
";

    const UNIT: &str = "module Unit exposing (..)


type alias Length =
    Float


type alias Area =
    Float
";

    const MAIN: &str = "module Main exposing (main)

import Shape as S exposing (area)


main =
    S.area (S.Round 1) 2


all =
    List.map2 area [] []
";

    #[test]
    fn a_function_comes_with_its_types_and_its_callers() {
        let files = [("Shape.elm", SHAPE), ("Unit.elm", UNIT), ("Main.elm", MAIN)];
        let (dir, workspace) = project(&files);
        for name in ["S.area", "Shape.area", "area"] {
            let file = if name == "area" {
                "Shape.elm"
            } else {
                "Main.elm"
            };
            let shown = only(show(&workspace, &uri_of(&dir, file), &[name]));
            assert_eq!(shown.declaration.line, 10);
            assert!(shown.declaration.text.starts_with("{-| How much"));
            assert!(shown
                .declaration
                .text
                .ends_with("area (Square length) factor"));
            let types: Vec<(&str, u32, usize)> = shown
                .types
                .iter()
                .map(|one| (one.name.as_str(), one.line, one.text.lines().count()))
                .collect();
            assert_eq!(types, [("Shape", 5, 3), ("Area", 7, 2)]);
            let uses: Vec<(&str, u32, &str)> = shown
                .uses
                .iter()
                .map(|one| (one.declaration.as_str(), one.line, one.code.as_str()))
                .collect();
            assert_eq!(
                uses,
                [
                    ("main", 6, "S.area (S.Round 1) 2"),
                    ("all", 10, "List.map2 area [] []"),
                ]
            );
        }
    }

    #[test]
    fn the_uses_in_tests_come_last() {
        let check =
            "module AreaTest exposing (..)\n\nimport Shape\n\n\nchecked =\n    Shape.area\n";
        let files = [
            ("../tests/AreaTest.elm", check),
            ("Shape.elm", SHAPE),
            ("Unit.elm", UNIT),
            ("Main.elm", MAIN),
        ];
        let (dir, workspace) = project(&files);
        let shown = only(show(&workspace, &uri_of(&dir, "Shape.elm"), &["area"]));
        let uses = shown.uses.into_iter();
        assert_eq!(
            uses.map(|one| (one.declaration, one.in_tests))
                .collect::<Vec<_>>(),
            [
                ("main".to_string(), false),
                ("all".to_string(), false),
                ("checked".to_string(), true)
            ]
        );
    }

    #[test]
    fn a_type_is_used_where_its_constructors_are() {
        let id = "module Id exposing (..)\n\n\ntype Id\n    = Id Int\n    | None\n\n\ntype alias Named =\n    { id : Id, name : String }\n\n\nfirst =\n    Id 1\n";
        let main = "module Main exposing (..)\n\nimport Id exposing (Named)\n\n\nnext id =\n    case id of\n        Id.Id n -> Id.Id (n + 1)\n        Id.None -> Id.None\n\n\nnone : () -> Id.Id\nnone () = Id.None\n\n\nall =\n    [ Named Id.first \"first\" ]\n";
        let (dir, workspace) = project(&[("Id.elm", id), ("Main.elm", main)]);
        let uses = |name: &str| {
            let shown = only(show(&workspace, &uri_of(&dir, "Id.elm"), &[name]));
            let uses = shown.uses.into_iter();
            uses.map(|one| [one.declaration, one.code, one.variant.unwrap_or_default()].join(" | "))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            uses("Id"),
            [
                "Named | { id : Id, name : String } | ",
                "first | Id 1 | ",
                "next | Id.Id n -> Id.Id (n + 1) | ",
                "next | Id.None -> Id.None | None",
                "none | none : () -> Id.Id | ",
                "none | none () = Id.None | None",
            ]
        );
        assert_eq!(uses("Named"), ["all | [ Named Id.first \"first\" ] | "]);
    }

    #[test]
    fn names_asked_for_together_have_the_uses_that_each_has_alone() {
        // Another module's `area` and `Round` are no uses
        let other = "module Other exposing (..)\n\nimport Shape\n\n\ntype Trip\n    = Round\n\n\narea =\n    Round\n\n\nround =\n    Shape.Round area\n";
        let files = [
            ("Shape.elm", SHAPE),
            ("Unit.elm", UNIT),
            ("Main.elm", MAIN),
            ("Other.elm", other),
        ];
        let (dir, workspace) = project(&files);
        let names = [
            "Shape.area",
            "Round",
            "Square",
            "Shape",
            "Shape",
            "Other.area",
            "Unit.Length",
        ];
        let uses = |shown: Shown| {
            let uses = shown.uses.into_iter();
            let named = uses.map(|one| (one.uri, one.line, one.declaration, one.variant));
            (shown.part, named.collect::<Vec<_>>())
        };
        let uri = uri_of(&dir, "Shape.elm");
        let alone = names.map(|name| uses(only(show(&workspace, &uri, &[name]))));
        let together = show(&workspace, &uri, &names).shown;
        assert_eq!(Vec::from_iter(together.into_iter().map(uses)), alone);
        assert_eq!(alone.map(|(_, uses)| uses.len()), [2, 3, 2, 6, 6, 1, 2]);
    }

    #[test]
    fn the_uses_in_a_long_module_are_those_of_a_short_one() {
        let words = (0..25_000).map(|n| format!("\n\n\nword{n} =\n    \"é {n}\"\n"));
        let (head, rest) = MAIN.split_once("\n\n\n").unwrap();
        let long = format!("{head}{}\n\n{rest}", words.collect::<String>());
        assert!(long.len() > 500_000);
        let lines = |text: &str| text.lines().count() as u32;
        let below = lines(&long) - lines(MAIN);
        let [uses, expected] = [(long.as_str(), below), (MAIN, 0)].map(|(main, below)| {
            let files = [("Shape.elm", SHAPE), ("Unit.elm", UNIT), ("Main.elm", main)];
            let (dir, workspace) = project(&files);
            let shown = only(show(&workspace, &uri_of(&dir, "Shape.elm"), &["area"]));
            let uses = shown.uses.into_iter();
            uses.map(|one| (one.line - below, one.declaration, one.code))
                .collect::<Vec<_>>()
        });
        assert_eq!(uses, expected);
        assert_eq!(expected.len(), 2);
    }

    #[test]
    fn a_variant_shows_its_type_and_a_missing_name_where_there_is_one() {
        let other = "module Other exposing (..)\n\n\ntype alias Length =\n    Int\n";
        let files = [
            ("Shape.elm", SHAPE),
            ("Unit.elm", UNIT),
            ("Other.elm", other),
        ];
        let (dir, workspace) = project(&files);
        let uri = uri_of(&dir, "Shape.elm");
        let of_shape = |names: &[&str]| show(&workspace, &uri, names);
        let shown = only(of_shape(&["Round"]));
        assert_eq!(shown.declaration.name, "Shape");
        assert_eq!(shown.types.len(), 1);
        assert_eq!(shown.part.as_deref(), Some("Round"));
        assert_eq!(shown.uses.len(), 1);
        assert_eq!(shown.uses[0].code, "Round length ->");

        // A name that a single module declares is the one of that module
        assert_eq!(only(of_shape(&["Area"])).declaration.module, "Unit");
        // One that is not there keeps nothing from being shown
        let some = of_shape(&["side", "Length", "area", "corner", "Line.side", "Unit.side"]);
        assert_eq!(some.shown.len(), 1);
        assert_eq!(some.shown[0].declaration.name, "area");
        assert_eq!(
            some.missing,
            [
                "Shape declares no Length. There is Other.Length, Unit.Length",
                "The project has no module Line",
                "Shape declares no side, corner. It declares Shape, area",
                "Unit declares no side. It declares Length, Area",
            ]
        );

        // For the project as a whole a name of several modules needs one of them in front
        let uri = Url::from_file_path(dir.path().join("elm.json")).unwrap();
        let some = show(
            &workspace,
            &uri,
            &["area", "Unit.Length", "Length", "corner"],
        );
        let shown = some.shown.iter().map(|one| one.declaration.module.as_str());
        assert_eq!(shown.collect::<Vec<_>>(), ["Shape", "Unit"]);
        assert_eq!(
            some.missing,
            [
                "Several modules declare Length: Other.Length, Unit.Length",
                "No module of the project declares corner",
            ]
        );
    }
}
