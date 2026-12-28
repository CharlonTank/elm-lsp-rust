//! The plan of moving a function to another module: the names that the move
//! writes anew, the imports it adds, and the reasons it would be wrong, such
//! as an import cycle. The MCP server moves the lines by the plan.

use lsp_types::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tree_sitter::Node;

use super::declarations::{covers, imports_in, Exposing, Import};
use super::defaults::{default_home, is_default_import, DEFAULT_IMPORTS, DEFAULT_OPERATORS};
use super::names::Names;
use super::resolve::{
    holder_of, local_binding, walk, Declared, ModuleView, Occurrence, Reading, Site,
};
use super::unused_imports::{ImportedItem, Unused};
use super::{is_evergreen, ElmModule, ExposingInfo, ImportInfo, KeptType, Namespace, Workspace};
use crate::failure::{Failure, Outcome};
use crate::field_inference::text;
use crate::parser::range_of;
use crate::symbol::{ElmSymbol, SymbolKind};
use crate::wording::name_from;

/// What a move of declarations to another module changes beyond their own lines,
/// worked out the way the compiler reads each name. The MCP server cuts and
/// pastes the lines and edits the imports by it.
#[derive(Debug, Default)]
pub struct MovePlan {
    /// What moves, in the order of the file: what was asked for, and what only
    /// that uses of all that its module keeps to itself
    pub moved: Vec<String>,
    /// How the destination exposes what was asked for and has a use beyond it, a
    /// type with its variants where these are used as well
    pub exposed: Vec<String>,
    /// Names written anew, by the path of their file: in what moves, in the
    /// destination and in every module that uses it. Columns count bytes.
    pub edits: BTreeMap<String, Vec<TextEdit>>,
    /// What the destination imports anew, each as it goes behind the word `import`
    pub target_imports: Vec<String>,
    /// What the imports that the destination has already expose from then on
    pub target_listed: BTreeSet<ImportedItem>,
    /// The edits that take the imports, and their aliases, out of the old module
    /// that only what moves used
    pub home_edits: Vec<TextEdit>,
    /// What only that used of imports that stay in the old module
    pub home_unlisted: Vec<ImportedItem>,
    /// How the old module names what it still uses of it
    pub home: NewCalls,
    /// The same of every other module that uses it, by its path
    pub users: BTreeMap<String, NewCalls>,
    /// The text that the destination begins with, where it has no file yet
    pub new_target: Option<String>,
    /// The types that Lamdera keeps or sends whose values the move affects
    pub kept: Vec<KeptType>,
    /// The paths of the modules that the move is nothing to: they do not import
    /// the old one
    pub unrelated: Vec<String>,
}

/// How a module names what moved in the destination
#[derive(Debug, Default, PartialEq)]
pub struct NewCalls {
    /// What its import of the destination exposes: what it names bare, or lists
    /// in an import
    pub bare: BTreeSet<String>,
    /// The import of the destination that it lacks for what it names with a
    /// qualifier, as it goes behind the word `import`
    pub import: Option<String>,
}

/// The most declarations that a refusal gives to move along
const MOST_ALONG: usize = 30;

/// Why there is no plan
enum Stop {
    /// The move cannot be made right, and what would change that
    Refused(String, Remedy),
    /// The project could not be read
    Failed(Failure),
}

/// What would make a move right that is not
enum Remedy {
    /// Nothing that a call could ask for
    Nothing,
    /// To expose these entries in the old module, or to move more along
    Exposing(BTreeSet<String>),
    /// To move these along, or to expose one of them in the old module, which
    /// shows nothing without
    Emptying(BTreeSet<String>),
    /// To move more along, so that one of the two modules needs the other no more
    Parting,
}

/// Which declarations of the old module go with those that move
#[derive(Clone, Copy, PartialEq)]
enum Along {
    /// Those that would be out of reach otherwise
    Needed,
    /// These and all that what moves uses
    Used,
    /// These and all that use what moves
    Users,
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Stop::Refused(reason, Remedy::Nothing)
    }
}

impl From<Failure> for Stop {
    fn from(error: Failure) -> Self {
        Stop::Failed(error)
    }
}

/// Declarations that go from one module to another
#[derive(Clone)]
struct Move<'a> {
    workspace: &'a Workspace,
    declared: &'a BTreeMap<String, Declared>,
    source: &'a ModuleView<'a>,
    target: &'a ModuleView<'a>,
    /// Whether the destination has no file yet
    is_new: bool,
    /// What was asked for
    asked: BTreeSet<&'a str>,
    /// What the destination exposes of it, as entries of its list
    exposed: Vec<String>,
    /// What moves, by its name: these, and what only they use
    moved: Code<'a>,
    /// All that could move of the old module
    code: Arc<Code<'a>>,
    /// Where the declarations of the old module name each other
    uses: Arc<[HomeUse<'a>]>,
    /// What a remedy has the old module expose as well
    shown_as_well: BTreeSet<String>,
    /// The alias that most modules of the project give the destination, which is
    /// none where they write its name. `None` where no import of it tells
    usual_alias: Option<Option<String>>,
}

/// Declarations by their names, each with its nodes: the type annotation and
/// the definition of a function, or a type
type Code<'v> = BTreeMap<&'v str, Vec<Node<'v>>>;

/// A place where one declaration of a module names another one of it
#[derive(Clone)]
struct HomeUse<'v> {
    holder: &'v str,
    /// The declaration that it names, for a variant the type
    used: &'v str,
    /// The name as it stands there
    name: &'v str,
    /// The entry of an exposing list that gives other modules the name
    entry: String,
    /// The module does not expose the name
    is_hidden: bool,
    /// Both declarations can move, as a port cannot
    is_movable: bool,
    /// The named one can, and the module exposes nothing of it
    is_private: bool,
    range: Range,
}

/// How the destination writes a name of what moves
#[derive(Default)]
struct Written {
    /// The text, where it differs from the old one
    text: Option<String>,
    /// The import that the destination gets for it, which it can need for a
    /// name that keeps its text
    import: Option<Import>,
    /// What an import that it has already exposes for it from then on
    listed: Option<ImportedItem>,
}

/// The names in what moves, as the destination has to write them
#[derive(Default)]
struct Rewritten {
    edits: Vec<TextEdit>,
    /// What the destination gets bare of each module and alias that it imports anew
    imports: BTreeMap<(String, Option<String>), BTreeSet<String>>,
    /// What the imports that it has already expose from then on
    listed: BTreeSet<ImportedItem>,
}

/// The imports that a move adds, each from the first module to the second, and
/// those that go, by the module that has them
#[derive(Default)]
struct Edges {
    new: Vec<(String, String)>,
    gone: HashMap<String, Vec<String>>,
}

/// How a module names what moves.
#[derive(Default)]
struct Uses<'v> {
    /// The names that stand bare, and those that its imports list
    bare: Vec<(Range, Namespace, &'v str)>,
    /// Those with a qualifier, each with the place of the two
    qualified: Vec<(Range, Namespace, &'v str)>,
    /// A bare use of a namesake that the module declares or imports
    namesake: Option<(Range, String)>,
}

impl MovePlan {
    fn edit(&mut self, view: &ModuleView, edits: Vec<TextEdit>) {
        if !edits.is_empty() {
            self.edits.entry(path_of(view)).or_default().extend(edits);
        }
    }
}

/// The entries of an exposing list without those that another one of them gives as well
fn widest(entries: impl Iterator<Item = String>) -> BTreeSet<String> {
    let mut entries: BTreeSet<String> = entries.collect();
    let all = entries.clone();
    entries.retain(|entry| {
        let mut others = all.iter().filter(|other| *other != entry);
        !others.any(|other| covers(other, entry))
    });
    entries
}

impl Rewritten {
    /// The new imports, each as it goes behind the word `import`
    fn written_imports(self) -> Vec<String> {
        let imports = self.imports.into_iter().map(|((module, alias), bare)| {
            let exposing = match bare.is_empty() {
                true => Exposing::Nothing,
                false => Exposing::These(widest(bare.into_iter()).into_iter().collect()),
            };
            Import {
                module,
                alias,
                exposing,
            }
        });
        imports.map(|import| import.written()).collect()
    }
}

/// Declarations with what they use, directly or by way of each other, that
/// their module keeps to itself and that nothing else in it uses
fn with_helpers<'v>(asked: &BTreeSet<&'v str>, uses: &[HomeUse<'v>]) -> BTreeSet<&'v str> {
    let mut moved = asked.clone();
    loop {
        let reached = uses
            .iter()
            .filter(|it| it.is_private && moved.contains(it.holder) && !moved.contains(it.used));
        let reached: Vec<&str> = reached.map(|it| it.used).collect();
        if reached.is_empty() {
            break;
        }
        moved.extend(reached);
    }
    loop {
        let stays = uses.iter().filter(|it| {
            let is_helper = moved.contains(it.used) && !asked.contains(it.used);
            is_helper && !moved.contains(it.holder)
        });
        let stays: Vec<&str> = stays.map(|it| it.used).collect();
        if stays.is_empty() {
            return moved;
        }
        moved.retain(|name| !stays.contains(name));
    }
}

/// Whether something that no other module sees is used, and by nothing but what
/// moves, so that the destination keeps it to itself as well
fn is_helper(name: &str, moved: &BTreeSet<&str>, uses: &[HomeUse]) -> bool {
    let mut its_uses = uses.iter().filter(|it| it.used == name).peekable();
    its_uses.peek().is_some() && its_uses.all(|it| it.is_private && moved.contains(it.holder))
}

/// Declarations with those that have to move along. `None` where one of these
/// cannot, as a port.
fn with_all<'v>(
    asked: &BTreeSet<&'v str>,
    uses: &[HomeUse<'v>],
    along: Along,
) -> Option<BTreeSet<&'v str>> {
    let mut moved = asked.clone();
    loop {
        let mut next: Vec<&HomeUse> = Vec::new();
        for it in uses {
            next.extend(match (moved.contains(it.holder), moved.contains(it.used)) {
                // The destination does not see what the old module keeps to itself
                (true, false) => (it.is_hidden || along == Along::Used).then_some(it),
                // Nor does that see the variants that a type goes on to keep
                (false, true) => {
                    let is_variant_of_shown = it.is_hidden && !it.is_private;
                    (is_variant_of_shown || along == Along::Users).then_some(it)
                }
                _ => None,
            });
        }
        if next.is_empty() {
            return Some(moved);
        }
        if next.iter().any(|it| !it.is_movable) {
            return None;
        }
        moved.extend(next.iter().flat_map(|it| [it.holder, it.used]));
    }
}

/// Names as a sentence lists them
fn listed<'n>(names: impl IntoIterator<Item = &'n &'n str>) -> String {
    Vec::from_iter(names.into_iter().copied()).join(", ")
}

/// Two ways to do something as a sentence gives them, or the one that there is
fn either(ways: [Option<String>; 2]) -> Option<String> {
    let ways: Vec<String> = ways.into_iter().flatten().collect();
    (!ways.is_empty()).then(|| ways.join(", or "))
}

/// The pronoun for so many things
fn them(count: usize) -> &'static str {
    if count == 1 {
        "it"
    } else {
        "them"
    }
}

impl Workspace {
    /// Where a name of the project stands, for a reason given to the agent
    pub(super) fn place(&self, path: &Path, range: &Range) -> String {
        let file = name_from(&self.root_path, path);
        format!("{file}:{}", range.start.line + 1)
    }

    /// The plan of moving these top-level functions and types from the module of
    /// `source_path` to the module of `target_path`. `Err` within holds the
    /// reason the move cannot be made right, which names the place. Every name
    /// in them keeps its meaning in the destination, and all code that uses
    /// them names them in their new module afterwards.
    pub fn plan_move(
        &self,
        source_path: &Path,
        asked: &[String],
        target_path: &Path,
    ) -> Outcome<Result<MovePlan, String>> {
        let mut declared = self.all_declarations();
        let no_module =
            |path: &Path| Failure::from(format!("{} is no module of the project", path.display()));
        let source = self
            .module_view_at(source_path)?
            .ok_or_else(|| no_module(source_path))?;
        let made: ElmModule;
        let present = self.module_view_at(target_path)?;
        let is_new = present.is_none();
        let target = match present {
            Some(target) => target,
            None if target_path.exists() || is_evergreen(target_path) => {
                return Err(no_module(target_path))
            }
            None => {
                made = self.module_to_make(target_path, asked)?;
                if declared.contains_key(&made.module_name) {
                    return Ok(Err(format!(
                        "the project has another module called {}",
                        made.module_name
                    )));
                }
                declared.insert(made.module_name.clone(), Declared::from_module(&made));
                let text = head_of_new(&made.module_name, asked);
                let tree = self
                    .parser
                    .parse(&text)
                    .ok_or_else(|| no_module(target_path))?;
                ModuleView {
                    module: &made,
                    uri: Url::from_file_path(target_path).map_err(|()| no_module(target_path))?,
                    tree: Arc::new(tree),
                    source: Arc::from(text.as_str()),
                    is_whole: true,
                }
            }
        };
        let nothing = Move::between(self, &declared, &source, &target, is_new);
        match nothing.plan_with(asked) {
            Ok(plan) => Ok(Ok(MovePlan {
                new_target: is_new.then(|| head_of_new(&target.module.module_name, &plan.exposed)),
                kept: self.kept_types_moved(nothing.source_name(), &plan.moved)?,
                unrelated: self.not_importing(nothing.source_name(), &plan.users),
                ..plan
            })),
            Err(Stop::Refused(reason, remedy)) => Ok(Err(nothing.advised(asked, reason, remedy))),
            Err(Stop::Failed(error)) => Err(error),
        }
    }

    /// The paths of the modules that have no import of another one, without its `users`
    fn not_importing(&self, name: &str, users: &BTreeMap<String, NewCalls>) -> Vec<String> {
        let modules = self.modules.values();
        let others = modules.filter(|it| it.imports.iter().all(|it| it.module_name != name));
        let paths = others.map(|it| it.path.to_string_lossy().into_owned());
        paths.filter(|path| !users.contains_key(path)).collect()
    }

    /// A module that has no file yet and is there for what moves
    fn module_to_make(&self, path: &Path, asked: &[String]) -> Outcome<ElmModule> {
        Ok(ElmModule {
            path: path.to_path_buf(),
            module_name: self.module_name_at(path)?,
            symbols: Vec::new(),
            imports: Vec::new(),
            exposing: ExposingInfo::Explicit(asked.to_vec()),
            symbol_numbers: 0..0,
            named_by_types: OnceLock::new(),
        })
    }

    /// The alias that most modules of the project import a module by, which is
    /// none where they write its name. `None` where no import of it tells.
    fn usual_alias(&self, module: &str) -> Option<Option<String>> {
        let mut counts: BTreeMap<Option<&String>, usize> = BTreeMap::new();
        for (importer, _) in self.iter_non_evergreen_modules() {
            let imports = importer.imports.iter();
            let imports = imports.filter(|import| import.module_name == module);
            // One that only takes names from it tells nothing
            let takes_names = |import: &ImportInfo| match &import.exposing {
                ExposingInfo::All => true,
                ExposingInfo::Explicit(names) => !names.is_empty(),
            };
            for import in imports.filter(|it| it.alias.is_some() || !takes_names(it)) {
                *counts.entry(import.alias.as_ref()).or_default() += 1;
            }
        }
        let (alias, _) = counts.into_iter().max_by_key(|(_, count)| *count)?;
        Some(alias.cloned())
    }

    /// The import cycle that the new imports would close, as the
    /// chain of modules, or `None`. A module of the project that reaches the
    /// importer through the new imports and those it has, without the ones
    /// that go, closes one.
    fn closed_cycle(&self, edges: &Edges) -> Option<Vec<String>> {
        let mut graph: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for module in self.modules.values() {
            let name = module.module_name.as_str();
            let gone = edges.gone.get(name).map_or(&[][..], Vec::as_slice);
            let imports = module.imports.iter();
            let imports = imports.map(|import| import.module_name.as_str());
            let stay = imports.filter(|import| !gone.iter().any(|one| one == import));
            graph.entry(name).or_default().extend(stay);
        }
        for (from, to) in &edges.new {
            graph.entry(from.as_str()).or_default().insert(to.as_str());
        }
        // Most of the new imports are of one module, so its ways are looked for once
        let mut ways: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
        for (from, to) in &edges.new {
            let came_from = ways.entry(to).or_insert_with(|| ways_from(&graph, to));
            if from != to && !came_from.contains_key(from.as_str()) {
                continue;
            }
            // Back from the importer to the imported module, then turned around
            let mut chain = vec![from.as_str()];
            while *chain.last()? != to.as_str() {
                chain.push(came_from[chain.last()?]);
            }
            chain.push(from.as_str());
            chain.reverse();
            return Some(chain.into_iter().map(str::to_string).collect());
        }
        None
    }
}

/// Every module that one reaches by its imports, each with the one before it on
/// the shortest way there
fn ways_from<'g>(
    graph: &BTreeMap<&'g str, BTreeSet<&'g str>>,
    start: &'g str,
) -> HashMap<&'g str, &'g str> {
    let mut came_from: HashMap<&str, &str> = HashMap::new();
    let mut pending = VecDeque::from([start]);
    while let Some(current) = pending.pop_front() {
        for next in graph.get(current).into_iter().flatten() {
            if *next != start && !came_from.contains_key(next) {
                came_from.insert(next, current);
                pending.push_back(next);
            }
        }
    }
    came_from
}

impl<'a> Move<'a> {
    /// The move between two modules of nothing yet
    fn between(
        workspace: &'a Workspace,
        declared: &'a BTreeMap<String, Declared>,
        source: &'a ModuleView<'a>,
        target: &'a ModuleView<'a>,
        is_new: bool,
    ) -> Self {
        let mut code = Code::new();
        let root = source.tree.root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            if let Some(name) = declared_name(node, &source.source) {
                code.entry(name).or_default().push(node);
            }
        }
        let mut nothing = Move {
            workspace,
            declared,
            source,
            target,
            is_new,
            asked: BTreeSet::new(),
            exposed: Vec::new(),
            moved: Code::new(),
            code: Arc::new(code),
            uses: Arc::new([]),
            shown_as_well: BTreeSet::new(),
            usual_alias: workspace.usual_alias(&target.module.module_name),
        };
        nothing.uses = nothing.uses_at_home().into();
        nothing
    }

    /// The same move of what was asked for, and of what only that uses
    fn of(&self, asked: &[String]) -> Result<Self, Stop> {
        let mut the_move = self.clone();
        let source_name = self.source_name();
        if self.source.module.path == self.target.module.path {
            let asked = asked.join(", ");
            return Err(format!("{source_name} is the module that has {asked}").into());
        }
        for name in asked {
            let Some((name, _)) = self.code.get_key_value(name.as_str()) else {
                let mut symbols = self.source.module.symbols.iter();
                let is_port = |it: &ElmSymbol| it.kind == SymbolKind::Port && it.name == *name;
                return Err(Stop::from(match symbols.any(is_port) {
                    true => format!("{name} is a port, and a port stays in its module"),
                    false => format!("{source_name} declares no function or type {name}"),
                }));
            };
            if self.workspace.is_needed_by_lamdera(source_name, name) {
                return Err(format!("Lamdera needs {name} in {source_name}").into());
            }
            the_move.asked.insert(name);
        }
        let moved = with_helpers(&the_move.asked, &self.uses);
        for name in &moved {
            let Some(clash) = self.clash_of(name) else {
                continue;
            };
            return Err(Stop::from(match the_move.asked.contains(name) {
                true => clash,
                false => {
                    format!("{name}, which only what moves uses, has to go along, and {clash}")
                }
            }));
        }
        self.check_reach(&moved)?;
        self.check_what_stays(&moved)?;
        let is_shown = |name: &&String| !is_helper(name, &moved, &self.uses);
        let mut shown: Vec<&String> = asked.iter().filter(is_shown).collect();
        if shown.is_empty() {
            shown = asked.iter().collect();
        }
        for name in shown {
            let entry = self.entry_in_target(name, &moved)?;
            the_move.exposed.push(entry);
        }
        let parts = moved.iter().map(|name| (*name, self.code[name].clone()));
        the_move.moved = parts.collect();
        Ok(the_move)
    }

    fn plan_with(&self, asked: &[String]) -> Result<MovePlan, Stop> {
        self.of(asked)?.plan()
    }

    /// The reason why something cannot move, with what would make that right.
    /// Each way that it gives has been tried. Where none is right, it says what
    /// stands in the way of one.
    fn advised(&self, asked: &[String], reason: String, remedy: Remedy) -> String {
        let source_name = self.source_name();
        let is_cycle = matches!(remedy, Remedy::Parting);
        let mut obstacle = None;
        let mut passes = |what: String, planned: Result<MovePlan, Stop>| match planned {
            Ok(_) => true,
            Err(Stop::Refused(reason, remedy)) => {
                // Another import cycle tells no more than the first one
                if !is_cycle || !matches!(remedy, Remedy::Parting) {
                    obstacle.get_or_insert(format!("With {what}, {reason}"));
                }
                false
            }
            Err(Stop::Failed(_)) => false,
        };
        let mut tried = |along: Along| {
            let more = self.more_for(asked, along)?;
            let names: Vec<String> = more.iter().map(|name| name.to_string()).collect();
            let planned = self.plan_with(&[asked, &names].concat());
            passes(format!("{} in also", listed(&more)), planned).then_some(more)
        };
        let ways = match remedy {
            Remedy::Nothing => return reason,
            Remedy::Exposing(entries) => {
                let count = |along: &Along| self.more_for(asked, *along).map_or(0, |it| it.len());
                let mut alongs = [Along::Needed, Along::Used, Along::Users];
                alongs.sort_by_key(count);
                let more = alongs.into_iter().find_map(tried);
                let planned = self.with_exposed(&entries).plan_with(asked);
                let entries = Vec::from_iter(entries).join(", ");
                let is_enough = passes(format!("{entries} exposed"), planned);
                [
                    is_enough.then(|| format!("expose {entries} in {source_name}")),
                    more.map(|more| {
                        let (names, it) = (listed(&more), them(more.len()));
                        format!("name {names} in also to move {it} too")
                    }),
                ]
            }
            Remedy::Emptying(stay) => {
                let names = Vec::from_iter(stay.iter().map(String::as_str));
                let is_short = names.len() <= MOST_ALONG;
                let as_well: Vec<String> = stay.iter().cloned().collect();
                let planned = self.plan_with(&[asked, &as_well].concat());
                let along = format!("{} in also", listed(&names));
                let can_go = is_short && passes(along.clone(), planned);
                let one = match names[..] {
                    [name] => name.to_string(),
                    _ if is_short => format!("one of {}", listed(&names)),
                    _ => "some of it".to_string(),
                };
                [
                    can_go.then(|| format!("name {along} to move {} too", them(names.len()))),
                    Some(format!("expose {one} in {source_name}")),
                ]
            }
            Remedy::Parting => {
                let mut with = |along: Along, what: &str| {
                    let more = tried(along)?;
                    Some(format!("{what} {source_name} ({})", listed(&more)))
                };
                let used = with(Along::Used, "what it uses of");
                let both = either([used, with(Along::Users, "what uses it in")]);
                [
                    both.map(|both| format!("name in also {both}, to move that too")),
                    None,
                ]
            }
        };
        let Some(advice) = either(ways).or(obstacle) else {
            return reason;
        };
        let (first, rest) = advice.split_at(1);
        format!("{reason}. {}{rest}", first.to_uppercase())
    }

    /// The same move, were the old module to expose these entries
    fn with_exposed(&self, entries: &BTreeSet<String>) -> Self {
        let mut other = self.clone();
        let uses = self.uses.iter().cloned().map(|mut it| {
            it.is_hidden &= !entries.iter().any(|entry| covers(entry, &it.entry));
            it
        });
        other.uses = uses.collect();
        other.shown_as_well = entries.clone();
        other
    }

    /// What to name as well for these to move, where that is something, and not
    /// too much for a sentence. What goes along with them anyway is no part of it.
    fn more_for(&self, asked: &[String], along: Along) -> Option<BTreeSet<&'a str>> {
        let names = asked.iter();
        let names = names.filter_map(|name| Some(*self.code.get_key_value(name.as_str())?.0));
        let names: BTreeSet<&str> = names.collect();
        let all = with_all(&names, &self.uses, along)?;
        let more = &all - &with_helpers(&names, &self.uses);
        (1..=MOST_ALONG).contains(&more.len()).then_some(more)
    }

    fn source_name(&self) -> &'a str {
        &self.source.module.module_name
    }

    fn target_name(&self) -> &'a str {
        &self.target.module.module_name
    }

    /// Where a name of the old module stands
    fn place(&self, range: &Range) -> String {
        self.workspace.place(&self.source.module.path, range)
    }

    fn parts(&self) -> impl Iterator<Item = Node<'a>> + '_ {
        self.moved.values().flatten().copied()
    }

    /// Whether a place in the old module lies in what moves
    fn holds(&self, range: &Range) -> bool {
        self.parts().any(|part| {
            let part = range_of(part);
            part.start <= range.start && range.end <= part.end
        })
    }

    /// The declaration of the old module that has a name, for a variant its type
    fn declaration_of<'v>(&self, namespace: Namespace, name: &'v str) -> &'v str
    where
        'a: 'v,
    {
        let of_variant = self.source.module.type_of_variant(name);
        match namespace {
            Namespace::Constructor => of_variant.unwrap_or(name),
            _ => name,
        }
    }

    /// The entry of an exposing list that gives other modules a name of the old one
    fn entry_for(&self, namespace: Namespace, name: &str) -> String {
        self.declared[self.source_name()].entry_for(namespace, name)
    }

    /// Whether a name of the old module is that of something that moves
    fn moves(&self, namespace: Namespace, name: &str) -> bool {
        self.moved
            .contains_key(self.declaration_of(namespace, name))
            && self.declared[self.source_name()].has(namespace, name)
    }

    /// Whether other modules can see a name of the old module
    fn is_exposed(&self, namespace: Namespace, name: &str) -> bool {
        let (workspace, module) = (self.workspace, self.source_name());
        workspace.module_exposes(self.declared, module, namespace, name)
    }

    /// Where the declarations of the old module name each other
    fn uses_at_home(&self) -> Vec<HomeUse<'a>> {
        let own = &self.declared[self.source_name()];
        let code = &self.code;
        let source = &self.source.source;
        let mut uses = Vec::new();
        let root = self.source.tree.root_node();
        let mut cursor = root.walk();
        for node in root.children(&mut cursor) {
            let Some(holder) = declared_name(node, source).or_else(|| port_name(node, source))
            else {
                continue;
            };
            let mut visit = |occurrence: Occurrence<'a>, bound: &[&'a str]| {
                let (namespace, name) = (occurrence.namespace, occurrence.name);
                let is_local = namespace == Namespace::Value && bound.contains(&name);
                if occurrence.qualifier.is_some() || is_local || !own.has(namespace, name) {
                    return;
                }
                let used = self.declaration_of(namespace, name);
                if used == holder {
                    return;
                }
                uses.push(HomeUse {
                    holder,
                    used,
                    name,
                    entry: own.entry_for(namespace, name),
                    is_hidden: !self.is_exposed(namespace, name),
                    is_movable: code.contains_key(used) && code.contains_key(holder),
                    is_private: code.contains_key(used)
                        && !self.is_exposed(Namespace::of_declaration(used), used),
                    range: occurrence.range,
                });
            };
            walk(node, source, &mut Vec::new(), &mut visit);
        }
        uses
    }

    /// Why the destination cannot have a declaration of this name: it declares
    /// one of the names itself. A name that it only imports makes way.
    fn clash_of(&self, name: &str) -> Option<String> {
        let target_name = self.target_name();
        let own = &self.declared[target_name];
        let names = self.declared[self.source_name()].names_of(name);
        let mut names = names.into_iter();
        let (_, taken) = names.find(|(namespace, name)| own.has(*namespace, name))?;
        Some(format!("{target_name} already declares a {taken}"))
    }

    /// How the destination exposes something that was asked for: a type with its
    /// variants where the old module does, or where what stays there uses them.
    /// `Err` where these were its own until now.
    fn entry_in_target(&self, name: &str, moved: &BTreeSet<&str>) -> Result<String, Stop> {
        let variants = self.source.module.constructors_of(name);
        let Some(variant) = variants.first() else {
            return Ok(name.to_string());
        };
        let open = self.entry_for(Namespace::Constructor, variant);
        if self.is_exposed(Namespace::Constructor, variant) {
            return Ok(open);
        }
        let mut staying = self.uses.iter().filter(|it| {
            it.is_hidden && it.used == name && it.entry == open && !moved.contains(it.holder)
        });
        match staying.next() {
            None => Ok(name.to_string()),
            Some(HomeUse {
                is_private: true, ..
            }) => Ok(open),
            Some(first) => {
                let reason = format!(
                    "at {} {} uses {}, a variant that {} keeps to itself",
                    self.place(&first.range),
                    first.holder,
                    first.name,
                    self.source_name(),
                );
                Err(Stop::Refused(reason, Remedy::Exposing([open].into())))
            }
        }
    }

    /// Whether the destination sees all that what moves uses. The old module can
    /// keep something to itself that other code there needs as well.
    fn check_reach(&self, moved: &BTreeSet<&str>) -> Result<(), Stop> {
        let left = self.uses.iter();
        let left =
            left.filter(|it| it.is_hidden && moved.contains(it.holder) && !moved.contains(it.used));
        let left: Vec<&HomeUse> = left.collect();
        let Some(first) = left.iter().min_by_key(|it| it.range.start) else {
            return Ok(());
        };
        let of_first = left.iter().filter(|it| it.holder == first.holder);
        let names: BTreeSet<&str> = of_first.map(|it| it.name).collect();
        let entries = widest(left.iter().map(|it| it.entry.clone()));
        let reason = format!(
            "at {} {} uses {}, which {} does not expose, so {} cannot reach {}",
            self.place(&first.range),
            first.holder,
            listed(&names),
            self.source_name(),
            self.target_name(),
            them(names.len()),
        );
        Err(Stop::Refused(reason, Remedy::Exposing(entries)))
    }

    /// Whether the old module is still one for the compiler, which takes none
    /// without a declaration, and none that exposes nothing
    fn check_what_stays(&self, moved: &BTreeSet<&str>) -> Result<(), Stop> {
        let source_name = self.source_name();
        let own = self.source.module.symbols.iter();
        let own = own.filter(|symbol| symbol.is_top_level);
        let own = own.map(|symbol| symbol.name.as_str());
        let stay: BTreeSet<&str> = own.filter(|name| !moved.contains(name)).collect();
        // All of a module can go into one that is there already
        if stay.is_empty() && !self.is_new {
            return Ok(());
        }
        if stay.is_empty() {
            return Err(Stop::from(format!(
                "{source_name} would have nothing left. Move the file itself there, with move_file"
            )));
        }
        let ExposingInfo::Explicit(shown) = &self.source.module.exposing else {
            return Ok(());
        };
        let mut shown = shown.iter().chain(&self.shown_as_well);
        if shown.any(|entry| !moved.contains(entry.trim_end_matches("(..)"))) {
            return Ok(());
        }
        let reason =
            format!("{source_name} would expose nothing, so that no module could use what stays");
        let stay = stay.into_iter().map(str::to_string);
        Err(Stop::Refused(reason, Remedy::Emptying(stay.collect())))
    }

    fn plan(&self) -> Result<MovePlan, Stop> {
        let mut rewritten = self.rewritten()?;
        self.bring_operators(&mut rewritten)?;
        self.check_local_names()?;

        let mut moved: Vec<(usize, &str)> = Vec::new();
        for (name, parts) in &self.moved {
            let start = parts.iter().map(|part| part.start_byte()).min();
            moved.push((start.unwrap_or_default(), name));
        }
        moved.sort();
        let mut plan = MovePlan {
            moved: moved.iter().map(|(_, name)| name.to_string()).collect(),
            exposed: self.exposed.clone(),
            ..MovePlan::default()
        };
        let mut edges = Edges::default();
        self.leave(&mut plan, &mut edges)?;
        self.arrive(&mut plan, &mut edges)?;
        self.redirect_the_others(&mut plan, &mut edges)?;
        let brought = rewritten.imports.keys();
        let brought = brought.map(|(module, _)| (self.target_name().to_string(), module.clone()));
        edges.new.extend(brought);
        if let Some(cycle) = self.workspace.closed_cycle(&edges) {
            let steps = cycle[2..].iter().map(|it| format!(", which imports {it}"));
            let steps: String = steps.collect();
            let [from, to] = [&cycle[0], &cycle[1]];
            let reason = format!("it would close an import cycle: {from} would import {to}{steps}");
            return Err(Stop::Refused(reason, Remedy::Parting));
        }

        plan.edit(self.source, rewritten.edits.clone());
        plan.target_listed = rewritten.listed.clone();
        plan.target_imports = rewritten.written_imports();
        Ok(plan)
    }

    /// What the old module has to change: it imports what it still uses, and
    /// no more what only that used which moves
    fn leave(&self, plan: &mut MovePlan, edges: &mut Edges) -> Result<(), String> {
        let (source_name, target_name) = (self.source_name(), self.target_name());
        // It cannot name itself with a qualifier
        let uses = self.uses_in(self.source, &|range| self.holds(range));
        let goes = |range: &Range, _: Option<&str>, _: Namespace, _: &str| self.holds(range);
        let workspace = self.workspace;
        let unused = workspace.unused_imports(self.declared, self.source, &goes);
        plan.home_edits = unused.edits;
        plan.home_unlisted = unused.unlisted;
        let mut imports = self.source.module.imports.clone();
        imports.retain(|import| !unused.modules.contains(&import.module_name));
        edges.gone.insert(source_name.to_string(), unused.modules);
        if uses.bare.is_empty() {
            return Ok(());
        }

        let named = uses.bare.iter();
        let named: Vec<_> = named
            .map(|(_, namespace, name)| (*namespace, *name))
            .collect();
        let (qualifier, lacking) =
            self.qualifier_of_target(self.source.module, &imports, &named)?;
        let mut calls = Vec::new();
        let mut listed = Vec::new();
        for (range, namespace, name) in uses.bare {
            // Its own one hid that of an import, which one by name could not
            let (module, declared) = (self.source.module, self.declared);
            let has_another = workspace.is_imported(declared, module, target_name, namespace, name);
            if !has_another {
                listed.push(self.entry_for(namespace, name));
                continue;
            }
            if is_record_base(self.source, &range) {
                return Err(format!(
                    "at {} {source_name} updates the record {name}, which the compiler takes only by a bare name, and another import of {source_name} gives that name as well",
                    self.place(&range)
                ));
            }
            calls.push(TextEdit::new(range, format!("{qualifier}.{name}")));
        }
        plan.home.bare = widest(listed.into_iter());
        if lacking.is_some() {
            let edge = (source_name.to_string(), target_name.to_string());
            edges.new.push(edge);
        }
        plan.home.import = lacking.filter(|_| !calls.is_empty());
        plan.edit(self.source, calls);
        Ok(())
    }

    /// What the destination has to change: it names bare what it has now, and
    /// imports the old module no more if it had it for that alone
    fn arrive(&self, plan: &mut MovePlan, edges: &mut Edges) -> Result<(), String> {
        let target_name = self.target_name();
        let uses = self.uses_in(self.target, &|_| false);
        if let Some((range, name)) = uses.namesake {
            let at = self.workspace.place(&self.target.module.path, &range);
            return Err(format!(
                "at {at} {target_name} names another {name}, which the moved one would take the place of"
            ));
        }
        let qualified = uses.qualified.into_iter();
        let mut edits: Vec<TextEdit> = qualified
            .map(|(range, _, name)| TextEdit::new(range, name.to_string()))
            .collect();
        if !self.names_home() {
            let unused = self.unused_with_what_moves(self.target);
            edits.extend(unused.edits);
            edges.gone.insert(target_name.to_string(), unused.modules);
        }
        plan.edit(self.target, edits);
        Ok(())
    }

    /// Have every other module that names what moves name it in the destination
    fn redirect_the_others(&self, plan: &mut MovePlan, edges: &mut Edges) -> Result<(), Stop> {
        let (source_name, target_name) = (self.source_name(), self.target_name());
        let arriving = self.arriving();
        let names = Names::of(arriving.iter().map(|(_, name)| *name))?;
        let of_both = [&self.source.module.path, &self.target.module.path];
        let is_everywhere = is_default_import(source_name);
        let can_name_one = |module: &ElmModule, code: &str| {
            let mut imports = module.imports.iter();
            !of_both.contains(&&module.path)
                && (is_everywhere
                    || self.sees_what_arrives(module)
                    || imports.any(|import| import.module_name == source_name))
                && names.is_any_in(code)
        };
        let redirected = |view: &ModuleView| -> Result<_, String> {
            if self.sees_what_arrives(view.module) {
                self.check_other_names(view, &arriving)?;
            }
            let uses = self.uses_in(view, &|_| false);
            if uses.bare.is_empty() && uses.qualified.is_empty() {
                return Ok(None);
            }
            let module = &view.module.module_name;
            let unused = self.unused_with_what_moves(view);
            let mut imports = view.module.imports.clone();
            imports.retain(|import| !unused.modules.contains(&import.module_name));
            let named = uses.qualified.iter();
            let named: Vec<_> = named
                .map(|(_, namespace, name)| (*namespace, *name))
                .collect();
            let (qualifier, lacking) = self.qualifier_of_target(view.module, &imports, &named)?;
            let has_qualified = !uses.qualified.is_empty();
            let qualified = uses.qualified.into_iter();
            let mut edits: Vec<TextEdit> = qualified
                .map(|(range, _, name)| TextEdit::new(range, format!("{qualifier}.{name}")))
                .collect();
            edits.extend(unused.edits);
            let bare = uses.bare.iter();
            let bare = bare.map(|(_, namespace, name)| self.entry_for(*namespace, name));
            let new = lacking.as_ref();
            let new = new.map(|_| (module.clone(), target_name.to_string()));
            let calls = NewCalls {
                import: lacking.filter(|_| has_qualified),
                bare: widest(bare),
            };
            let gone = (module.clone(), unused.modules);
            Ok(Some((path_of(view), calls, edits, new, gone)))
        };
        let workspace = self.workspace;
        for other in
            workspace.map_modules_naming(&names, Reading::Whole, can_name_one, redirected)?
        {
            let Some((path, calls, edits, new, (module, unused))) = other? else {
                continue;
            };
            if !edits.is_empty() {
                plan.edits.insert(path.clone(), edits);
            }
            plan.users.insert(path, calls);
            edges.new.extend(new);
            edges.gone.insert(module, unused);
        }
        Ok(())
    }

    /// The qualifier by which a module names these of the destination, of whose
    /// imports `imports` stay, and the import of it that it lacks for that, as it
    /// goes behind the word `import`
    fn qualifier_of_target(
        &self,
        module: &ElmModule,
        imports: &[ImportInfo],
        names: &[(Namespace, &str)],
    ) -> Result<(String, Option<String>), String> {
        let target_name = self.target_name();
        let is_lacking = !has_import(imports, target_name);
        if let Some(alias) = is_lacking.then(|| self.alias_in(module, imports)).flatten() {
            let import = format!("{target_name} as {alias}");
            return Ok((alias, Some(import)));
        }
        // What moves is no longer in the old module, which can share the qualifier then
        let is_other = |it: &&ImportInfo| is_lacking || it.module_name != self.source_name();
        let others: Vec<ImportInfo> = imports.iter().filter(is_other).cloned().collect();
        let (workspace, declared) = (self.workspace, self.declared);
        let qualifier = workspace.qualifier_in(declared, &others, target_name, names);
        let qualifier = qualifier.ok_or_else(|| {
            format!(
                "{} names other modules by {target_name} as well, so {} through it could mean either",
                module.module_name,
                listed(&self.asked)
            )
        })?;
        Ok((
            qualifier.to_string(),
            is_lacking.then(|| target_name.to_string()),
        ))
    }

    /// The alias under which a module imports the destination anew: the usual one
    /// of the project or, where nothing tells and it has one for the old module
    /// too, the last part of the name. None that means another module there.
    fn alias_in(&self, module: &ElmModule, imports: &[ImportInfo]) -> Option<String> {
        let of_name = || {
            let (_, last) = self.target_name().rsplit_once('.')?;
            let mut of_source = module.imports.iter();
            let is_short =
                |it: &ImportInfo| it.module_name == self.source_name() && it.alias.is_some();
            of_source.any(is_short).then(|| last.to_string())
        };
        let alias = self.usual_alias.clone().unwrap_or_else(of_name)?;
        is_free_alias(imports, &alias).then_some(alias)
    }

    /// The names that the destination exposes from then on: all that moves where it
    /// exposes everything
    fn arriving(&self) -> HashSet<(Namespace, &str)> {
        let own = &self.declared[self.source_name()];
        match self.target.module.exposing {
            ExposingInfo::All => self.moved.keys().flat_map(|it| own.names_of(it)).collect(),
            _ => self
                .exposed
                .iter()
                .flat_map(|it| own.names_in(it))
                .collect(),
        }
    }

    /// The imports of the destination in a module
    fn imports_of_the_target<'m>(
        &'m self,
        module: &'m ElmModule,
    ) -> impl Iterator<Item = &'m ImportInfo> {
        let target_name = self.target_name();
        let imports = module.imports.iter();
        imports.filter(move |import| import.module_name == target_name)
    }

    /// Whether what arrives in the destination can mean something in a module that
    /// it means already: the module takes all of the destination, or names it and
    /// another one alike
    fn sees_what_arrives(&self, module: &ElmModule) -> bool {
        let target_name = self.target_name();
        let is_shared = |qualifier: &str| {
            let mut all = module.imports.iter().chain(DEFAULT_IMPORTS.iter());
            all.any(|it| it.module_name != target_name && it.qualifier() == qualifier)
        };
        self.imports_of_the_target(module)
            .any(|it| matches!(it.exposing, ExposingInfo::All) || is_shared(it.qualifier()))
    }

    /// Elm takes no name that two imports give. A module that has all of the
    /// destination, bare or by a qualifier, cannot go on naming another module's so
    /// by a name that arrives there.
    fn check_other_names(
        &self,
        view: &ModuleView,
        arriving: &HashSet<(Namespace, &str)>,
    ) -> Result<(), String> {
        let own_name = view.module.module_name.as_str();
        let reaches_target = |qualifier: Option<&str>| {
            self.imports_of_the_target(view.module)
                .any(|import| match qualifier {
                    Some(qualifier) => import.qualifier() == qualifier,
                    None => matches!(import.exposing, ExposingInfo::All),
                })
        };
        let mut found: Option<(Range, String)> = None;
        let mut visit = |occurrence: Occurrence, bound: &[&str]| {
            let (namespace, name) = (occurrence.namespace, occurrence.name);
            let is_use = occurrence.site == Site::Use && reaches_target(occurrence.qualifier);
            if found.is_some() || !is_use || !arriving.contains(&(namespace, name)) {
                return;
            }
            let workspace = self.workspace;
            let module =
                workspace.resolve_occurrence(self.declared, view.module, &occurrence, bound);
            let is_bare = occurrence.qualifier.is_none();
            let is_local = is_bare && namespace == Namespace::Value && bound.contains(&name);
            if match module {
                Some(module) => module != own_name && module != self.source_name(),
                None => !is_local,
            } {
                found = Some((occurrence.range, name.to_string()));
            }
        };
        let root = view.tree.root_node();
        walk(root, &view.source, &mut Vec::new(), &mut visit);
        found.map_or(Ok(()), |(range, name)| {
            Err(format!(
                "at {} {own_name} names another {name}, which its import of {} would give as well",
                self.workspace.place(&view.module.path, &range),
                self.target_name()
            ))
        })
    }

    /// What the imports of another module have for what moves alone
    fn unused_with_what_moves(&self, view: &ModuleView) -> Unused {
        let source_name = self.source_name();
        let goes = |_: &Range, module: Option<&str>, namespace: Namespace, name: &str| {
            module == Some(source_name) && self.moves(namespace, name)
        };
        self.workspace.unused_imports(self.declared, view, &goes)
    }

    /// Whether what moves uses something that stays in the old module
    fn names_home(&self) -> bool {
        let moves = |name: &str| self.moved.contains_key(name);
        let mut uses = self.uses.iter();
        uses.any(|it| moves(it.holder) && !moves(it.used))
    }

    /// The names in what moves, as the destination has to write them. `Err`
    /// holds why no text means there what a name means here.
    fn rewritten(&self) -> Result<Rewritten, String> {
        let mut rewritten = Rewritten::default();
        let mut refusal: Option<String> = None;
        for part in self.parts() {
            let mut visit = |occurrence: Occurrence, bound: &[&str]| {
                if refusal.is_some() || occurrence.site != Site::Use {
                    return;
                }
                if let Err(reason) = self.rewrite(&occurrence, bound, &mut rewritten) {
                    let at = self.place(&occurrence.range);
                    refusal = Some(format!("at {at} {reason}"));
                }
            };
            walk(part, &self.source.source, &mut Vec::new(), &mut visit);
        }
        refusal.map_or(Ok(rewritten), Err)
    }

    fn rewrite(
        &self,
        occurrence: &Occurrence,
        bound: &[&str],
        all: &mut Rewritten,
    ) -> Result<(), String> {
        let Written {
            text,
            import,
            listed,
        } = self.written_in_target(occurrence, bound)?;
        if let Some(text) = text {
            // The record of an update takes no qualifier
            if is_record_base(self.source, &occurrence.range) {
                return Err(format!(
                    "the function updates the record {}, which the compiler takes only by a bare name, and {} has to write it {text}",
                    occurrence.name,
                    self.target_name()
                ));
            }
            all.edits.push(TextEdit::new(whole_name(occurrence), text));
        }
        if let Some(import) = import {
            let bare = all.imports.entry((import.module, import.alias));
            let items = import.exposing.items().iter().cloned();
            bare.or_default().extend(items);
        }
        all.listed.extend(listed);
        Ok(())
    }

    /// Elm lets no local name hide a top-level one of its module
    fn check_local_names(&self) -> Result<(), String> {
        let (source, target) = (self.source, self.target);
        let target_name = self.target_name();
        let is_there = |name: &str| self.declared[target_name].has(Namespace::Value, name);
        let mut parts = self.parts();
        if let Some(name) = parts.find_map(|part| local_binding(part, &source.source, &is_there)) {
            return Err(format!(
                "at {} the function binds {}, which {target_name} declares, and the compiler does not let one hide the other",
                self.place(&range_of(name)),
                text(name, &source.source),
            ));
        }
        let root = target.tree.root_node();
        let is_moved = |name: &str| self.moved.contains_key(name);
        if let Some(name) = local_binding(root, &target.source, &is_moved) {
            return Err(format!(
                "at {} {target_name} binds a local {}, which the moved function would be hidden by",
                self.workspace.place(&target.module.path, &range_of(name)),
                text(name, &target.source)
            ));
        }
        Ok(())
    }

    /// How a module names what moves, which it has from the old module. `skip`
    /// passes over the places in the moved code itself.
    fn uses_in<'v>(&self, view: &'v ModuleView, skip: &dyn Fn(&Range) -> bool) -> Uses<'v> {
        let mut uses = Uses::default();
        let mut visit = |occurrence: Occurrence<'v>, bound: &[&'v str]| {
            let Occurrence {
                namespace,
                qualifier,
                name,
                range,
                site,
            } = occurrence;
            if !self.moves(namespace, name) || skip(&range) {
                return;
            }
            let workspace = self.workspace;
            let module =
                workspace.resolve_occurrence(self.declared, view.module, &occurrence, bound);
            let is_moved = module == Some(self.source_name());
            let is_local = namespace == Namespace::Value && bound.contains(&name);
            match site {
                Site::Use if !is_moved => {
                    if qualifier.is_none() && !is_local {
                        uses.namesake = Some((range, name.to_string()));
                    }
                }
                Site::Use if qualifier.is_some() => {
                    let place = whole_name(&occurrence);
                    uses.qualified.push((place, namespace, name));
                }
                Site::Use | Site::ImportOf(_) if is_moved => {
                    uses.bare.push((range, namespace, name));
                }
                _ => {}
            }
        };
        let root = view.tree.root_node();
        walk(root, &view.source, &mut Vec::new(), &mut visit);
        uses
    }

    /// How the destination writes a name in what moves
    fn written_in_target(
        &self,
        occurrence: &Occurrence,
        bound: &[&str],
    ) -> Result<Written, String> {
        let as_it_is = Written::default();
        let (workspace, declared) = (self.workspace, self.declared);
        let (source_name, target_name) = (self.source_name(), self.target_name());
        let imports = &self.target.module.imports;
        let (namespace, name) = (occurrence.namespace, occurrence.name);
        let is_bare = occurrence.qualifier.is_none();
        if is_bare && namespace == Namespace::Value && bound.contains(&name) {
            return Ok(as_it_is);
        }
        let found = workspace.resolve_occurrence(declared, self.source.module, occurrence, bound);
        let of_default = || match occurrence.qualifier {
            None => default_home(namespace, name),
            Some(qualifier) => {
                let mut defaults = DEFAULT_IMPORTS.iter();
                let import = defaults.find(|import| import.qualifier() == qualifier)?;
                Some(import.module_name.as_str())
            }
        };
        let Some(module) = found.or_else(of_default) else {
            return Err(format!(
                "{name} comes from no module that the index knows, so it cannot tell how {target_name} would name it"
            ));
        };
        if module == source_name && self.moves(namespace, name) {
            return Ok(as_it_is);
        }
        if module == target_name {
            return Ok(Written {
                text: occurrence.qualifier.map(|_| name.to_string()),
                ..as_it_is
            });
        }
        let mut imported = imports.iter().chain(DEFAULT_IMPORTS.iter());
        let gives = |it: &ImportInfo| workspace.gives(declared, it, namespace, name);
        if is_bare
            && self.is_free(module, namespace, name)
            && imported.any(|it| it.module_name == module && gives(it))
        {
            return Ok(as_it_is);
        }
        let is_there = has_import(imports, module);
        // A module of the default imports has no line that could give more of it
        let import = (is_there || !is_default_import(module))
            .then(|| self.import_to_bring(module, occurrence));
        let bare = import.as_ref().and_then(|it| it.exposing.items().first());
        let bare = bare.cloned();
        let import = import.filter(|_| !is_there);
        let alias = import.as_ref().and_then(|import| import.alias.as_deref());
        let names = [(namespace, name)];
        let qualifier = alias.or_else(|| workspace.qualifier_in(declared, imports, module, &names));
        let Some(qualifier) = qualifier.map(str::to_string) else {
            return Err(format!(
                "{target_name} names other modules by {module} as well, so {name} would be ambiguous there"
            ));
        };
        if let Some(item) = bare {
            let listed = ImportedItem {
                module: module.to_string(),
                item,
            };
            return Ok(Written {
                listed: is_there.then_some(listed),
                import,
                ..as_it_is
            });
        }
        let written = format!("{qualifier}.{name}");
        let as_written = match occurrence.qualifier {
            Some(own) => format!("{own}.{name}"),
            None => name.to_string(),
        };
        Ok(Written {
            text: (written != as_written).then_some(written),
            import,
            ..as_it_is
        })
    }

    /// The import by which the destination gets a name in what moves: under the
    /// alias that the old module has for it, and bare where it stands so, unless
    /// that means something else there. It adds to one of `module` that the
    /// destination has.
    fn import_to_bring(&self, module: &str, occurrence: &Occurrence) -> Import {
        let (workspace, declared) = (self.workspace, self.declared);
        let (namespace, name) = (occurrence.namespace, occurrence.name);
        let own = self.source.module.imports.iter().find(|import| {
            import.module_name == module
                && match occurrence.qualifier {
                    Some(qualifier) => import.qualifier() == qualifier,
                    None => workspace.import_exposes(declared, import, namespace, name),
                }
        });
        let alias = own.and_then(|import| import.alias.clone());

        let of_module = workspace.declared_in(declared, module);
        let entry = of_module.map(|own| own.entry_for(namespace, name));
        let entry = entry.unwrap_or_else(|| name.to_string());
        // A type can come with its variants, and a variant with its type and the others
        let brought = of_module.map_or(vec![(namespace, name)], |own| own.names_in(&entry));
        let mut brought = brought.into_iter();
        let is_bare = occurrence.qualifier.is_none()
            && brought.all(|(namespace, name)| self.is_free(module, namespace, name));
        Import {
            module: module.to_string(),
            alias: self.alias_to_bring(alias),
            exposing: match is_bare {
                true => Exposing::These(vec![entry]),
                false => Exposing::Nothing,
            },
        }
    }

    /// Whether nothing but what `module` has goes by this name in the destination
    fn is_free(&self, module: &str, namespace: Namespace, name: &str) -> bool {
        let (workspace, target) = (self.workspace, self.target.module);
        workspace.is_free_in(self.declared, target, module, namespace, name)
    }

    /// The alias of an import of the old module, unless the destination names
    /// another module by it
    fn alias_to_bring(&self, alias: Option<String>) -> Option<String> {
        alias.filter(|alias| is_free_alias(&self.target.module.imports, alias))
    }

    /// Have the destination import the operators in what moves that no default
    /// import gives, each from the module that the old one lists it from. `Err`
    /// where the destination has another one of that name, and where the old
    /// module takes all of the module, which does not tell what it has of it.
    fn bring_operators(&self, rewritten: &mut Rewritten) -> Result<(), String> {
        let source = &self.source.source;
        let mut operators = Vec::new();
        for part in self.parts() {
            collect_kind(part, "operator_identifier", &mut operators);
        }
        let own = imports_in(&self.source.tree, source);
        let there = imports_in(&self.target.tree, &self.target.source);
        for operator in operators {
            let name = text(operator, source);
            let listed = format!("({name})");
            let lists = |import: &Import| import.exposing.items().contains(&listed);
            let may_give = |import: &Import| import.exposing == Exposing::All || lists(import);
            let is_same = |import: &Import| {
                let mut own = own.iter().filter(|(_, it)| it.module == import.module);
                may_give(import) && own.any(|(_, it)| may_give(it))
            };
            let mut there = there.iter().map(|(_, import)| import);
            if DEFAULT_OPERATORS.contains(&name) || there.clone().any(is_same) {
                continue;
            }
            let at = self.place(&range_of(operator));
            let target_name = self.target_name();
            if let Some(other) = there.clone().find(|import| lists(import)) {
                return Err(format!(
                    "at {at} the function uses the operator {name}, which {target_name} takes from another module, {}",
                    other.module
                ));
            }
            let Some((_, import)) = own.iter().find(|(_, import)| lists(import)) else {
                return Err(format!(
                    "at {at} the function uses the operator {name}, which no import of {target_name} exposes"
                ));
            };
            let module = import.module.clone();
            if there.any(|it| it.module == module) {
                let item = listed;
                rewritten.listed.insert(ImportedItem { module, item });
            } else {
                let alias = self.alias_to_bring(import.alias.clone());
                let bare = rewritten.imports.entry((module, alias));
                bare.or_default().insert(listed);
            }
        }
        Ok(())
    }
}

/// The text of a module that has nothing yet of what it exposes
fn head_of_new(module: &str, exposed: &[String]) -> String {
    format!("module {module} exposing ({})\n", exposed.join(", "))
}

fn path_of(view: &ModuleView) -> String {
    view.module.path.to_string_lossy().into_owned()
}

/// The name that a top-level declaration is one of: the type annotation or the
/// definition of a function, or a type. `None` for one that cannot move, a port
fn declared_name<'s>(node: Node, source: &'s str) -> Option<&'s str> {
    match node.kind() {
        "type_annotation" | "type_declaration" | "type_alias_declaration" => node
            .child_by_field_name("name")
            .map(|name| text(name, source)),
        "value_declaration" => node
            .child_by_field_name("functionDeclarationLeft")
            .and_then(|left| left.child(0))
            .map(|name| text(name, source)),
        _ => None,
    }
}

fn port_name<'s>(node: Node, source: &'s str) -> Option<&'s str> {
    let port = (node.kind() == "port_annotation").then_some(node)?;
    Some(text(port.child_by_field_name("name")?, source))
}

/// Whether the name at `range` is the record of a record update, as in
/// `{ record | field = 1 }`
fn is_record_base(view: &ModuleView, range: &Range) -> bool {
    holder_of(&view.tree, range).is_some_and(|parent| parent.kind() == "record_base_identifier")
}

/// The place of a name with its qualifier, which a qualified name has right
/// in front of it, with no space between.
fn whole_name(occurrence: &Occurrence) -> Range {
    let mut range = occurrence.range;
    if let Some(qualifier) = occurrence.qualifier {
        range.start.character -= qualifier.len() as u32 + 1;
    }
    range
}

/// Every node of `kind` below `node`
pub(super) fn collect_kind<'t>(node: Node<'t>, kind: &str, out: &mut Vec<Node<'t>>) {
    if node.kind() == kind {
        out.push(node);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_kind(child, kind, out);
    }
}

fn has_import(imports: &[ImportInfo], module: &str) -> bool {
    imports.iter().any(|import| import.module_name == module)
}

/// Whether no other module goes by an alias where these are imported
fn is_free_alias(imports: &[ImportInfo], alias: &str) -> bool {
    let mut all = imports.iter().chain(DEFAULT_IMPORTS.iter());
    !all.any(|import| import.qualifier() == alias)
}

#[cfg(test)]
mod tests {
    use super::super::packages::tests::package;
    use super::super::packages::PackageIndex;
    use super::super::test_support::{edited, project};
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    /// The plan of moving functions, their names parted by spaces, from one file
    /// below src to another, or the refusal
    fn plan(
        dir: &TempDir,
        workspace: &Workspace,
        from: &str,
        names: &str,
        to: &str,
    ) -> Result<MovePlan, String> {
        let path = |file: &str| dir.path().join("src").join(file);
        let names: Vec<String> = names.split(' ').map(String::from).collect();
        workspace.plan_move(&path(from), &names, &path(to)).unwrap()
    }

    /// The text of a file below src with the name edits of a plan
    fn rewritten(dir: &TempDir, plan: &MovePlan, file: &str) -> String {
        let changes: HashMap<Url, Vec<TextEdit>> = plan
            .edits
            .iter()
            .map(|(path, edits)| (Url::from_file_path(path).unwrap(), edits.clone()))
            .collect();
        edited(dir, &changes, file)
    }

    fn names(these: &[&str]) -> BTreeSet<String> {
        these.iter().map(|name| name.to_string()).collect()
    }

    fn user<'p>(dir: &TempDir, plan: &'p MovePlan, file: &str) -> Option<&'p NewCalls> {
        let path = dir.path().join("src").join(file);
        plan.users.get(path.to_str().unwrap())
    }

    const SESSION: &str = "module Session exposing (Status(..), yesNo)\n\n\ntype Status\n    = Active\n    | Gone\n\n\nyesNo : Bool -> String\nyesNo answer =\n    if answer then\n        \"yes\"\n\n    else\n        \"no\"\n";
    const MODEL: &str = "module Model exposing (Model)\n\nimport Session\n\n\ntype alias Model =\n    { status : Session.Status\n    }\n";

    #[test]
    fn test_the_old_module_imports_the_function_only_where_it_calls_it() {
        let (dir, workspace) = project(&[("Session.elm", SESSION), ("Model.elm", MODEL)]);
        let moved = plan(&dir, &workspace, "Session.elm", "yesNo", "Model.elm").unwrap();
        assert_eq!(moved.home, NewCalls::default());
        assert!(moved.users.is_empty());
        // Model imports it, for something else
        let home = dir.path().join("src").join("Session.elm");
        assert_eq!(moved.unrelated, [home.to_str().unwrap()]);
        assert!(moved.target_imports.is_empty());
        assert!(moved.edits.is_empty());

        // Where it calls the function, the import of it would close a cycle with Model's import of Session,
        // which stays for the type
        let calling = SESSION.replace(
            "    | Gone\n",
            "    | Gone\n\n\nshown : Status -> String\nshown status =\n    yesNo (status == Active)\n",
        );
        let (dir, workspace) = project(&[("Session.elm", &calling), ("Model.elm", MODEL)]);
        let refused = plan(&dir, &workspace, "Session.elm", "yesNo", "Model.elm").unwrap_err();
        assert_eq!(
            refused,
            "it would close an import cycle: Session would import Model, which imports Session. Name in also what uses it in Session (shown), to move that too"
        );

        // An import that goes closes none: here Model has only the function of Session
        let only_calls = "module Model exposing (shown)\n\nimport Session\n\n\nshown : String\nshown =\n    Session.yesNo True\n";
        let (dir, workspace) = project(&[("Session.elm", &calling), ("Model.elm", only_calls)]);
        let moved = plan(&dir, &workspace, "Session.elm", "yesNo", "Model.elm").unwrap();
        assert_eq!(moved.home.bare, names(&["yesNo"]));
        assert_eq!(
            rewritten(&dir, &moved, "Model.elm"),
            only_calls
                .replace("\nimport Session\n", "")
                .replace("Session.yesNo", "yesNo")
        );
    }

    const LABEL: &str = "module Label exposing (Tone(..), label, plain)\n\nimport Html exposing (Html, text)\nimport Html.Attributes as Attr\n\n\ntype Tone\n    = Loud\n    | Soft\n\n\nlabel : Tone -> String -> Html msg\nlabel tone words =\n    case tone of\n        Loud ->\n            Html.span [ Attr.class \"loud\" ] [ text (String.toUpper words) ]\n\n        Soft ->\n            let\n                quiet =\n                    \\text -> String.toLower text\n            in\n            plain { shown = quiet words }.shown\n\n\nplain : String -> Html msg\nplain words =\n    text words\n";
    const TEXT: &str = "module Text exposing (shout)\n\n\nshout : String -> String\nshout words =\n    String.toUpper words\n";

    #[test]
    fn test_a_moved_function_names_what_it_uses_through_the_imports_of_its_new_module() {
        let (dir, workspace) = project(&[("Label.elm", LABEL), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        // It keeps its text: the imports come along as it knows them, with one of its old module
        assert_eq!(rewritten(&dir, &moved, "Label.elm"), LABEL);
        let brought = [
            "Html exposing (Html, text)",
            "Html.Attributes as Attr",
            "Label exposing (Tone(..), plain)",
        ];
        assert_eq!(moved.target_imports, brought);

        // What means something else in the new module gets the whole name of its module there: an
        // alias, a function, and a type with a variant of a name that is taken
        let taken = TEXT.replace(
            "module Text exposing (shout)\n",
            "module Text exposing (shout)\n\nimport Other as Attr\n\n\ntype Volume\n    = Soft\n\n\ntext : Int\ntext =\n    1\n",
        );
        let other = "module Other exposing (..)\n\n\none : Int\none =\n    1\n";
        // A binding of the function could not hide the new module's text
        let label = LABEL.replace("\\text -> String.toLower text", "String.toLower");
        let files = [
            ("Label.elm", &*label),
            ("Text.elm", &*taken),
            ("Other.elm", other),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        let expected = label
            .replace("        Loud ->", "        Label.Loud ->")
            .replace("        Soft ->", "        Label.Soft ->")
            .replace(
                "[ Attr.class \"loud\" ] [ text (",
                "[ Html.Attributes.class \"loud\" ] [ Html.text (",
            );
        assert_eq!(rewritten(&dir, &moved, "Label.elm"), expected);
        let brought = [
            "Html exposing (Html)",
            "Html.Attributes",
            "Label exposing (Tone, plain)",
        ];
        assert_eq!(moved.target_imports, brought);
    }

    /// The old module with the edits of a plan that take out what only the function used
    fn home_of(dir: &TempDir, plan: &MovePlan, file: &str) -> String {
        let uri = Url::from_file_path(dir.path().join("src").join(file)).unwrap();
        edited(dir, &HashMap::from([(uri, plan.home_edits.clone())]), file)
    }

    #[test]
    fn the_imports_that_only_a_moved_function_used_go_out_of_its_old_module() {
        let (dir, workspace) = project(&[("Label.elm", LABEL), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        let left = LABEL.replace("import Html.Attributes as Attr\n", "");
        assert_eq!(home_of(&dir, &moved, "Label.elm"), left);
        assert_eq!(moved.home_unlisted, []);

        // One with a comment behind it that goes on below stays
        let noted = LABEL.replace("as Attr\n", "as Attr {- a\nnote -}\n");
        let (dir, workspace) = project(&[("Label.elm", &noted), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        assert!(moved.home_edits.is_empty());

        // Two that follow each other leave no more blank lines than there were below them
        let one = LABEL
            .replace(
                "\n\nplain : String -> Html msg\nplain words =\n    text words\n",
                "",
            )
            .replace("label, plain)", "label)")
            .replace("plain { shown = quiet words }.shown", "text (quiet words)");
        let (dir, workspace) = project(&[("Label.elm", &one), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        let left = one.replace(
            "\nimport Html exposing (Html, text)\nimport Html.Attributes as Attr\n",
            "",
        );
        assert_eq!(home_of(&dir, &moved, "Label.elm"), left);

        // Of an import that others use as well go the names, and the alias where it is not named
        let shop = "module Shop exposing (..)\n\nimport Data as D exposing (Kind(..), Size, one, two)\nimport Text\n\n\nmoved : D.Other -> Size -> Int\nmoved _ _ =\n    case New of\n        _ ->\n            one + two\n\n\nstays : Kind -> Int\nstays _ =\n    two\n";
        let data = "module Data exposing (..)\n\n\ntype Kind\n    = New\n\n\ntype alias Size =\n    Int\n\n\ntype alias Other =\n    Int\n\n\none =\n    1\n\n\ntwo =\n    2\n";
        let files = [("Shop.elm", shop), ("Data.elm", data), ("Text.elm", TEXT)];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Shop.elm", "moved", "Text.elm").unwrap();
        assert_eq!(home_of(&dir, &moved, "Shop.elm"), shop.replace(" as D", ""));
        let unlisted = |item: &str| ImportedItem {
            module: "Data".to_string(),
            item: item.to_string(),
        };
        assert_eq!(moved.home_unlisted, [unlisted("Size"), unlisted("one")]);
        assert_eq!(
            moved.target_imports,
            ["Data as D exposing (Kind(..), Size, one, two)"]
        );
    }

    #[test]
    fn test_a_moved_function_keeps_a_name_that_an_import_of_its_new_module_gives_bare() {
        let text = TEXT.replace(
            "module Text exposing (shout)\n",
            "module Text exposing (shout)\n\nimport Html exposing (Html, text)\nimport Html.Attributes as A\nimport Label as L exposing (Tone(..))\n",
        );
        let (dir, workspace) = project(&[("Label.elm", LABEL), ("Text.elm", &text)]);
        let moved = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap();
        let expected = LABEL.replace("[ Attr.class", "[ A.class");
        assert_eq!(rewritten(&dir, &moved, "Label.elm"), expected);
        assert!(moved.target_imports.is_empty());
        // One that the import does not have yet is added to it
        let listed = moved.target_listed.iter();
        let listed: Vec<(&str, &str)> = listed.map(|it| (&*it.module, &*it.item)).collect();
        assert_eq!(listed, [("Label", "plain")]);
    }

    #[test]
    fn test_a_refused_move_names_all_that_would_make_it_right() {
        let bill = "module Bill exposing (footer, lines, total)\n\n\nlines : List Int -> String\nlines all =\n    String.concat (List.map cents all)\n\n\ntotal : List Int -> String\ntotal all =\n    cents (List.sum all)\n\n\nfooter : String\nfooter =\n    pad \"\"\n\n\ncents : Int -> String\ncents n =\n    pad (String.fromInt n)\n\n\npad : String -> String\npad =\n    String.padLeft 8 ' '\n";
        let reason =
            "at src/Bill.elm:6 lines uses cents, which Bill does not expose, so Text cannot reach it";
        let refused = |bill: &str, text: &str, name: &str| {
            let (dir, workspace) = project(&[("Bill.elm", bill), ("Text.elm", text)]);
            plan(&dir, &workspace, "Bill.elm", name, "Text.elm").unwrap_err()
        };
        // What cents uses has to go with it
        assert_eq!(
            refused(bill, TEXT, "lines"),
            format!("{reason}. Expose cents in Bill, or name cents, pad in also to move them too")
        );
        let (dir, workspace) = project(&[("Bill.elm", bill), ("Text.elm", TEXT)]);
        assert!(plan(&dir, &workspace, "Bill.elm", "lines cents pad", "Text.elm").is_ok());

        // Bill would import Text for lines, and Text would import Bill for cents
        let mutual = bill.replace("cents (List.sum all)", "lines [ List.sum all ] ++ cents 0");
        assert_eq!(
            refused(&mutual, TEXT, "lines"),
            format!("{reason}. Name cents, pad in also to move them too")
        );
        // Where that cannot be either, it says why
        let text = format!("{TEXT}\n\npad : Int\npad =\n    1\n");
        assert_eq!(
            refused(&mutual, &text, "lines"),
            format!("{reason}. With cents, pad in also, Text already declares a pad")
        );
        // Another module that Text imports needs one of those that stay
        let files = [
            ("Bill.elm", &*bill.replace("cents (List.sum all)", "lines [ List.sum all ]")),
            ("Page.elm", "module Page exposing (page)\n\nimport Bill\n\n\npage : String\npage =\n    Bill.footer\n"),
            ("Text.elm", &*TEXT.replace("(shout)\n", "(shout)\n\nimport Page\n")),
        ];
        let (dir, workspace) = project(&files);
        let refused = plan(&dir, &workspace, "Bill.elm", "lines", "Text.elm").unwrap_err();
        assert_eq!(
            refused,
            "at src/Bill.elm:21 cents uses pad, which Bill does not expose, so Text cannot reach it. With pad in also, it would close an import cycle: Bill would import Text, which imports Page, which imports Bill"
        );
    }

    #[test]
    fn test_functions_move_together_with_what_only_they_use() {
        let bill = "module Bill exposing (lines, total, unused)\n\nimport Html exposing (Html)\n\n\ntype alias Line =\n    { price : Price }\n\n\ntype Price\n    = Price Int\n\n\ntotal : List Int -> Html msg\ntotal prices =\n    lines (List.map (Price >> Line) prices)\n\n\nlines : List Line -> Html msg\nlines all =\n    Html.text (joined (List.map shown all))\n\n\nunused : Int\nunused =\n    step 1\n\n\nshown : Line -> String\nshown line =\n    case line.price of\n        Price cents ->\n            String.fromInt cents\n\n\njoined : List String -> String\njoined =\n    String.join \", \"\n\n\nstep : Int -> Int\nstep n =\n    n + 1\n";
        let shop = "module Shop exposing (a, b)\n\nimport Bill exposing (lines)\nimport Html exposing (Html)\n\n\na : Html msg\na =\n    Bill.total []\n\n\nb : Html msg\nb =\n    lines []\n";
        let files = [("Bill.elm", bill), ("Text.elm", TEXT), ("Shop.elm", shop)];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Bill.elm", "total lines", "Text.elm").unwrap();
        // The two call each other, and nothing but them uses the types and the other functions
        assert_eq!(
            moved.moved,
            ["Line", "Price", "total", "lines", "shown", "joined"]
        );
        assert_eq!(rewritten(&dir, &moved, "Bill.elm"), bill);
        assert_eq!(moved.target_imports, ["Html exposing (Html)"]);
        assert_eq!(moved.home, NewCalls::default());
        assert_eq!(moved.home_edits.len(), 1);
        assert_eq!(
            rewritten(&dir, &moved, "Shop.elm"),
            shop.replace("Bill.total", "Text.total")
                .replace("import Bill exposing (lines)\n", "")
        );
        assert_eq!(
            user(&dir, &moved, "Shop.elm").unwrap().bare,
            names(&["lines"])
        );

        // One of them alone leaves what the other needs as well, and names it where it stays
        let refused = plan(&dir, &workspace, "Bill.elm", "lines", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Bill.elm:19 lines uses Line, which Bill does not expose, so Text cannot reach it. Name Line, Price in also to move them too");
        let open = bill.replace("(lines,", "(Line, Price(..), lines,");
        let files = [("Bill.elm", &*open), ("Text.elm", TEXT), ("Shop.elm", shop)];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Bill.elm", "lines", "Text.elm").unwrap_err();
        assert_eq!(
            moved,
            "it would close an import cycle: Bill would import Text, which imports Bill. Name in also what it uses of Bill (Line, Price), or what uses it in Bill (total), to move that too"
        );
        let moved = plan(&dir, &workspace, "Bill.elm", "total", "Text.elm").unwrap();
        assert_eq!(moved.moved, ["total"]);
        assert_eq!(
            moved.target_imports,
            [
                "Bill exposing (Line, Price(..), lines)",
                "Html exposing (Html)"
            ]
        );

        // What goes along needs a name that is free in the new module
        let taken = TEXT.replace("shout", "joined");
        let (dir, workspace) = project(&[("Bill.elm", bill), ("Text.elm", &taken)]);
        let refused = plan(&dir, &workspace, "Bill.elm", "total lines", "Text.elm").unwrap_err();
        assert_eq!(refused, "joined, which only what moves uses, has to go along, and Text already declares a joined");
        let taken = format!("{TEXT}\n\ntype Cost\n    = Price\n");
        let (dir, workspace) = project(&[("Bill.elm", bill), ("Text.elm", &taken)]);
        let refused = plan(&dir, &workspace, "Bill.elm", "total lines", "Text.elm").unwrap_err();
        assert_eq!(
            refused,
            "Price, which only what moves uses, has to go along, and Text already declares a Price"
        );
    }

    #[test]
    fn test_a_type_moves_with_its_variants() {
        let session = "module Session exposing (Status(..), User, label, start)\n\n\ntype Status\n    = Active\n    | Gone Reason\n\n\ntype alias User =\n    { name : String, status : Status }\n\n\ntype Reason\n    = Left\n    | Fired\n\n\nlabel : Status -> String\nlabel status =\n    case status of\n        Active ->\n            \"active\"\n\n        Gone _ ->\n            \"gone\"\n\n\nstart : User\nstart =\n    { name = \"\", status = Active }\n";
        // One module lists it, one has it from an open import, and one names it with a qualifier alone
        let shop = "module Shop exposing (a, b)\n\nimport Session exposing (Status(..), User)\n\n\na : User -> Bool\na user =\n    user.status == Active\n\n\nb : Session.Status\nb =\n    Session.Active\n";
        let open = "module Open exposing (is)\n\nimport Session exposing (..)\n\n\nis : User -> Bool\nis user =\n    case user.status of\n        Gone _ ->\n            True\n\n        _ ->\n            False\n";
        let far = "module Far exposing (c)\n\nimport Session\n\n\nc : Session.Status\nc =\n    Session.Active\n";
        // Its own Status is a variant, which the type does not meet
        let other = "module Other exposing (d)\n\nimport Session exposing (User)\n\n\ntype Kind\n    = Status\n\n\nd : ( Kind, List User )\nd =\n    ( Status, [] )\n";
        let text = TEXT.replace(
            "module Text exposing (shout)\n",
            "module Text exposing (shout)\n\nimport Session exposing (Status(..))\n",
        ) + "\n\nis : Session.Status -> Bool\nis =\n    (==) Active\n";
        let files = [
            ("Session.elm", session),
            ("Text.elm", &*text),
            ("Shop.elm", shop),
            ("Open.elm", open),
            ("Far.elm", far),
            ("Other.elm", other),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Session.elm", "Status", "Text.elm").unwrap();
        assert_eq!(moved.moved, ["Status", "Reason"]);
        assert_eq!(moved.exposed, ["Status(..)"]);
        // What goes along anyway stays private, also where it was asked for
        let both = plan(&dir, &workspace, "Session.elm", "Reason Status", "Text.elm").unwrap();
        assert_eq!(both.moved, moved.moved);
        assert_eq!(both.exposed, moved.exposed);
        assert_eq!(rewritten(&dir, &moved, "Session.elm"), session);
        assert_eq!(moved.home.bare, names(&["Status(..)"]));
        // The destination names it bare, and imports the old module no more
        assert_eq!(
            rewritten(&dir, &moved, "Text.elm"),
            text.replace("\nimport Session exposing (Status(..))\n", "")
                .replace("Session.Status", "Status")
        );
        let bare_in = |file: &str| user(&dir, &moved, file).map(|calls| calls.bare.clone());
        assert_eq!(bare_in("Shop.elm"), Some(names(&["Status(..)"])));
        assert_eq!(
            rewritten(&dir, &moved, "Shop.elm"),
            shop.replace("Session.Status", "Text.Status")
                .replace("Session.Active", "Text.Active")
        );
        assert_eq!(bare_in("Open.elm"), Some(names(&["Status(..)"])));
        assert_eq!(bare_in("Far.elm"), Some(names(&[])));
        let far = user(&dir, &moved, "Far.elm").unwrap();
        assert_eq!(far.import.as_deref(), Some("Text"));
        assert_eq!(bare_in("Other.elm"), None);

        // An alias of a record is a function too
        let make = "module Make exposing (e)\n\nimport Session exposing (User, start)\n\n\ne : List User\ne =\n    [ start, User \"\" start.status ]\n";
        let (dir, workspace) = project(&[
            ("Session.elm", session),
            ("Text.elm", TEXT),
            ("Make.elm", make),
        ]);
        let moved = plan(&dir, &workspace, "Session.elm", "User start", "Text.elm").unwrap();
        assert_eq!(moved.exposed, ["User", "start"]);
        assert_eq!(moved.target_imports, ["Session exposing (Status(..))"]);
        assert_eq!(moved.home, NewCalls::default());
        let calls = user(&dir, &moved, "Make.elm").unwrap();
        assert_eq!(calls.bare, names(&["User", "start"]));
    }

    #[test]
    fn test_a_type_keeps_its_variants_to_its_module_where_it_did() {
        let tone = "module Tone exposing (Tone, loud, step)\n\n\ntype Tone\n    = Loud\n    | Soft\n\n\ntype Step\n    = Step Int\n\n\nloud : Tone\nloud =\n    Loud\n\n\nstep : Step\nstep =\n    Step 1\n";
        let (dir, workspace) = project(&[("Tone.elm", tone), ("Text.elm", TEXT)]);
        assert_eq!(
            plan(&dir, &workspace, "Tone.elm", "Tone", "Text.elm").unwrap_err(),
            "at src/Tone.elm:15 loud uses Loud, a variant that Tone keeps to itself. Expose Tone(..) in Tone, or name loud in also to move it too"
        );
        let moved = plan(&dir, &workspace, "Tone.elm", "loud Tone", "Text.elm").unwrap();
        assert_eq!(moved.exposed, ["loud", "Tone"]);
        // One that no other module could see is exposed as far as its old module needs it
        let moved = plan(&dir, &workspace, "Tone.elm", "Step", "New.elm").unwrap();
        assert_eq!(moved.exposed, ["Step(..)"]);
        assert_eq!(moved.home.bare, names(&["Step(..)"]));
        assert_eq!(
            moved.new_target.unwrap(),
            "module New exposing (Step(..))\n"
        );
        let refused = plan(&dir, &workspace, "Tone.elm", "Loud", "Text.elm").unwrap_err();
        assert_eq!(refused, "Tone declares no function or type Loud");
    }

    #[test]
    fn test_a_long_module_keeps_its_import_of_the_old_module() {
        // Of its code only what names the function is read, so what else uses the import is not known
        let price = "module Price exposing (format, zero)\n\n\nformat : Int -> String\nformat =\n    String.fromInt\n\n\nzero : Int\nzero =\n    0\n";
        let words = "word ".repeat(crate::parser::LONG_SOURCE / 5);
        let long = format!("module Long exposing (a, b, c)\n\nimport Price\n\n\na : String\na =\n    Price.format 1\n\n\nb : Int\nb =\n    Price.zero\n\n\nc : String\nc =\n    \"{words}\"\n");
        let files = [
            ("Price.elm", price),
            ("Text.elm", TEXT),
            ("Long.elm", &*long),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Price.elm", "format", "Text.elm").unwrap();
        let there = rewritten(&dir, &moved, "Long.elm");
        assert_eq!(there, long.replace("Price.format", "Text.format"));

        // Its text tells that nothing else does. The names of another module are none of this one
        let alone = long.replace("    Price.zero", "    Price.Tags.zero + 1");
        for (import, of, stays) in [
            ("import Price\n", "Price.", false),
            ("import Price as P exposing (format)\n", "", false),
            ("import Price as P\n", "P.", false),
            ("import Price exposing (format, zero)\n", "", true),
            ("import Price exposing (..)\n", "", true),
        ] {
            let long = alone.replace("import Price\n", import);
            let long = long.replace("Price.format", &format!("{of}format"));
            let files = [
                ("Price.elm", price),
                ("Text.elm", TEXT),
                ("Long.elm", &*long),
            ];
            let (dir, workspace) = project(&files);
            let moved = plan(&dir, &workspace, "Price.elm", "format", "Text.elm").unwrap();
            let there = rewritten(&dir, &moved, "Long.elm");
            assert_eq!(there.contains("\nimport Price"), stays, "{import}");
        }
    }

    #[test]
    fn test_a_moved_function_parts_with_its_namesakes_of_other_modules() {
        // The old module's own function hid the ones that it imports, so it names the moved one
        // with a qualifier
        let tag = "module Tag exposing (header, page)\n\nimport Html exposing (..)\nimport Other exposing (label)\n\n\nheader : Int\nheader =\n    1\n\n\nlabel : Int\nlabel =\n    2\n\n\npage : Int\npage =\n    header + label\n";
        let other = "module Other exposing (label)\n\n\nlabel : String\nlabel =\n    \"\"\n";
        let files = [("Tag.elm", tag), ("Text.elm", TEXT), ("Other.elm", other)];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Tag.elm", "header label", "Text.elm").unwrap();
        assert_eq!(
            rewritten(&dir, &moved, "Tag.elm"),
            tag.replace("header + label", "Text.header + Text.label")
        );
        let calls = NewCalls {
            bare: names(&[]),
            import: Some("Text".to_string()),
        };
        assert_eq!(moved.home, calls);

        // That also where it had the new module, under a name of its own, for them alone
        let having = tag
            .replace(
                "import Html exposing (..)\n",
                "import Html exposing (..)\nimport Text as T\n",
            )
            .replace("    1\n", "    String.length (T.shout \"a\")\n");
        let files = [
            ("Tag.elm", &*having),
            ("Text.elm", TEXT),
            ("Other.elm", other),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Tag.elm", "header label", "Text.elm").unwrap();
        assert_eq!(moved.home.import.as_deref(), Some("Text as T"));
        assert!(rewritten(&dir, &moved, "Tag.elm").contains("    T.header + T.label\n"));

        // A module that takes all of the new one names another function so
        let shop = "module Shop exposing (a)\n\nimport Other exposing (label)\nimport Text exposing (..)\n\n\na : String\na =\n    label\n";
        let label = LABEL.replace("Html msg", "Int");
        let files = [
            ("Label.elm", &*label),
            ("Text.elm", TEXT),
            ("Other.elm", other),
            ("Shop.elm", shop),
        ];
        let (dir, workspace) = project(&files);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Shop.elm:9 Shop names another label, which its import of Text would give as well");
        plan(&dir, &workspace, "Label.elm", "plain", "Text.elm").unwrap();

        // The new module, or one that takes all of it, uses a function of Basics
        let basics = "module Range exposing (clamp, one)\n\n\nclamp : Int -> Int\nclamp n =\n    n\n\n\none : Int\none =\n    clamp 1\n";
        let using = TEXT.replace("String.toUpper words", "String.slice 0 (clamp 0 9 7) words");
        let (dir, workspace) = project(&[("Range.elm", basics), ("Text.elm", &using)]);
        let refused = plan(&dir, &workspace, "Range.elm", "clamp", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Text.elm:6 Text names another clamp, which the moved one would take the place of");
        let shop = "module Shop exposing (a)\n\nimport Text exposing (..)\n\n\na : Int\na =\n    clamp 0 9 7\n";
        let (dir, workspace) = project(&[
            ("Range.elm", basics),
            ("Text.elm", TEXT),
            ("Shop.elm", shop),
        ]);
        let refused = plan(&dir, &workspace, "Range.elm", "clamp", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Shop.elm:8 Shop names another clamp, which its import of Text would give as well");
    }

    #[test]
    fn test_a_move_is_refused_where_its_new_module_cannot_reach_a_name_of_it() {
        // A function that the old module does not expose, and uses elsewhere as well
        let hidden = LABEL.replace("(Tone(..), label, plain)", "(Tone(..), label, empty)")
            + "\n\nempty : Html msg\nempty =\n    plain \"\"\n";
        let (dir, workspace) = project(&[("Label.elm", &hidden), ("Text.elm", TEXT)]);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Label.elm:23 label uses plain, which Label does not expose, so Text cannot reach it. Expose plain in Label, or name Tone, plain in also to move them too");

        // Variants of a type that it exposes without them
        let closed = LABEL.replace("(Tone(..), label, plain)", "(Tone, label, plain)");
        let (dir, workspace) = project(&[("Label.elm", &closed), ("Text.elm", TEXT)]);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Label.elm:15 label uses Loud, Soft, which Label does not expose, so Text cannot reach them. Expose Tone(..) in Label, or name Tone in also to move it too");

        // A binding of the function shares a name with a function of the new module
        let quiet = format!("{}\n\nquiet : String\nquiet =\n    \"\"\n", TEXT.trim_end());
        let (dir, workspace) = project(&[("Label.elm", LABEL), ("Text.elm", &quiet)]);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Label.elm:20 the function binds quiet, which Text declares, and the compiler does not let one hide the other");

        // The new module names another function of the name bare
        let other = "module Other exposing (label)\n\n\nlabel : String\nlabel =\n    \"\"\n";
        let using = TEXT
            .replace(
                "module Text exposing (shout)\n",
                "module Text exposing (shout)\n\nimport Other exposing (label)\n",
            )
            .replace("String.toUpper words", "String.toUpper (words ++ label)");
        let (dir, workspace) = project(&[
            ("Label.elm", LABEL),
            ("Text.elm", &using),
            ("Other.elm", other),
        ]);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Text.elm:8 Text names another label, which the moved one would take the place of");

        // A qualifier that the new module gives another module as well
        let shared = TEXT.replace(
            "module Text exposing (shout)\n",
            "module Text exposing (shout)\n\nimport Other as Html\n",
        );
        let (dir, workspace) = project(&[
            ("Label.elm", LABEL),
            ("Text.elm", &shared),
            ("Other.elm", other),
        ]);
        let refused = plan(&dir, &workspace, "Label.elm", "label", "Text.elm").unwrap_err();
        assert_eq!(refused, "at src/Label.elm:12 Text names other modules by Html as well, so Html would be ambiguous there");
    }

    #[test]
    fn test_every_call_of_a_moved_function_names_its_new_module() {
        let price = "module Price exposing (Price, format)\n\n\ntype alias Price =\n    Int\n\n\nformat : Int -> String\nformat cents =\n    String.fromInt cents ++ \" cents\"\n";
        // Through the module's name, through an alias, bare through the exposing list and through (..),
        // and in a let, a lambda and a case
        let shop = "module Shop exposing (a, b)\n\nimport Price\nimport Text as T\n\n\na : Int -> String\na n =\n    let\n        shown =\n            Price.format n\n    in\n    T.shout shown\n\n\nb : Maybe Int -> String\nb m =\n    case m of\n        Just n ->\n            (\\k -> Price.format k) n\n\n        Nothing ->\n            \"\"\n";
        let till = "module Till exposing (c)\n\nimport Price as P\n\n\nc : Int -> String\nc =\n    P.format\n";
        let desk = "module Desk exposing (d, e)\n\nimport Price exposing (format)\nimport Price as Other\n\n\nd : String\nd =\n    format 1\n\n\ne : String\ne =\n    Other.format 2\n";
        let all = "module All exposing (f)\n\nimport Price exposing (..)\n\n\nf : Price -> String\nf =\n    format\n";
        let (dir, workspace) = project(&[
            ("Price.elm", price),
            ("Text.elm", TEXT),
            ("Shop.elm", shop),
            ("Till.elm", till),
            ("Desk.elm", desk),
            ("All.elm", all),
        ]);
        let moved = plan(&dir, &workspace, "Price.elm", "format", "Text.elm").unwrap();
        assert_eq!(
            rewritten(&dir, &moved, "Shop.elm"),
            shop.replace("Price.format", "T.format")
                .replace("import Price\n", "")
        );
        assert_eq!(
            rewritten(&dir, &moved, "Till.elm"),
            till.replace("P.format", "T.format")
                .replace("\nimport Price as P\n", "")
        );
        assert_eq!(
            rewritten(&dir, &moved, "Desk.elm"),
            desk.replace("Other.format", "T.format")
        );
        assert_eq!(rewritten(&dir, &moved, "All.elm"), all);
        let flags = |file| {
            let user = user(&dir, &moved, file);
            user.map(|user| (user.bare.contains("format"), user.import.is_some()))
        };
        assert_eq!(flags("Shop.elm"), Some((false, false)));
        assert_eq!(flags("Till.elm"), Some((false, true)));
        assert_eq!(flags("Desk.elm"), Some((true, true)));
        assert_eq!(flags("All.elm"), Some((true, false)));
        assert_eq!(flags("Text.elm"), None);

        // The new module's own calls name the function bare
        let calling = TEXT
            .replace(
                "module Text exposing (shout)\n",
                "module Text exposing (shout)\n\nimport Price as P\n",
            )
            .replace(
                "String.toUpper words",
                "String.toUpper (words ++ P.format 1)",
            );
        let (dir, workspace) = project(&[("Price.elm", price), ("Text.elm", &calling)]);
        let moved = plan(&dir, &workspace, "Price.elm", "format", "Text.elm").unwrap();
        assert_eq!(
            rewritten(&dir, &moved, "Text.elm"),
            calling
                .replace("P.format 1", "format 1")
                .replace("\nimport Price as P\n", "")
        );
    }

    #[test]
    fn test_a_module_imports_the_new_one_under_the_name_that_the_project_has_for_it() {
        let price = "module Price exposing (format)\n\n\nformat : Int -> String\nformat =\n    String.fromInt\n";
        let text = TEXT.replace("module Text", "module Shared.Text");
        let calling = |module: &str, imports: &str, of: &str| {
            format!("module {module} exposing (a)\n\n{imports}\n\n\na : String\na =\n    {of}.format 1\n")
        };
        let short = calling("Short", "import Price as P", "P");
        let long = calling("Long", "import Price", "Price");
        // Its own Text is another module, as is its T
        let taken = calling("Taken", "import Other as Text\nimport Price as T", "T");
        let other =
            calling("Other", "import Shared.Text as T", "T").replace("format 1", "shout \"\"");
        let mut files = vec![
            ("Price.elm", price),
            ("Shared/Text.elm", &*text),
            ("Short.elm", &*short),
            ("Long.elm", &*long),
            ("Taken.elm", &*taken),
            ("Other.elm", ""),
        ];
        let seen = |files: &[(&str, &str)]| {
            let (dir, workspace) = project(files);
            let moved = plan(&dir, &workspace, "Price.elm", "format", "Shared/Text.elm").unwrap();
            ["Short.elm", "Long.elm", "Taken.elm"].map(|file| {
                let import = user(&dir, &moved, file).unwrap().import.clone().unwrap();
                let there = rewritten(&dir, &moved, file);
                let call = there.lines().last().unwrap().trim().to_string();
                (import, call)
            })
        };
        let as_said = |said: [(&str, &str); 3]| said.map(|(a, b)| (a.to_string(), b.to_string()));

        // Where nobody imports it yet, one that has an alias for the old module gets one for the new one too
        let full = ("Shared.Text", "Shared.Text.format 1");
        files[5].1 = "module Other exposing (..)\n";
        let alone = as_said([("Shared.Text as Text", "Text.format 1"), full, full]);
        assert_eq!(seen(&files), alone);
        // The alias of the others goes before that, also one that the import of the old module gives back
        files[5].1 = &other;
        let usual = ("Shared.Text as T", "T.format 1");
        assert_eq!(seen(&files), as_said([usual; 3]));
        // And so does the whole name
        let whole = other
            .replace(" as T", "")
            .replace("T.shout", "Shared.Text.shout");
        files[5].1 = &whole;
        assert_eq!(seen(&files), as_said([full; 3]));
    }

    #[test]
    fn test_a_moved_function_of_a_port_module_names_its_records_and_ports_through_the_new_module() {
        let ports = "port module Ports exposing (Config, defaults, send, settings)\n\n\ntype alias Config =\n    { inner : { size : Int }, name : String }\n\n\nport send : String -> Cmd msg\n\n\ndefaults : Config\ndefaults =\n    { inner = { size = 1 }, name = \"\" }\n\n\nsettings : Int -> ( Config, Cmd msg )\nsettings size =\n    ( Config { size = size } \"big\", send \"go\" )\n";
        let (dir, workspace) = project(&[("Ports.elm", ports), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Ports.elm", "settings", "Text.elm").unwrap();
        assert_eq!(rewritten(&dir, &moved, "Ports.elm"), ports);
        assert_eq!(moved.target_imports, ["Ports exposing (Config, send)"]);

        // The record of an update cannot take the qualifier that a new module with one of that name would need
        let updating = ports.replace(
            "( Config { size = size } \"big\", send \"go\" )",
            "( { defaults | inner = { size = size } }, Cmd.none )",
        );
        let text = format!("{TEXT}\n\ndefaults =\n    1\n");
        let (dir, workspace) = project(&[("Ports.elm", &updating), ("Text.elm", &text)]);
        assert_eq!(
            plan(&dir, &workspace, "Ports.elm", "settings", "Text.elm").unwrap_err(),
            "at src/Ports.elm:18 the function updates the record defaults, which the compiler takes only by a bare name, and Text has to write it Ports.defaults"
        );
        let (dir, workspace) = project(&[("Ports.elm", &updating), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Ports.elm", "settings", "Text.elm").unwrap();
        assert_eq!(moved.target_imports, ["Ports exposing (Config, defaults)"]);
        // Where the new module's import gives it bare, it stays bare
        let exposing = TEXT.replace(
            "module Text exposing (shout)\n",
            "module Text exposing (shout)\n\nimport Ports exposing (Config, defaults)\n",
        );
        let (dir, workspace) = project(&[("Ports.elm", &updating), ("Text.elm", &exposing)]);
        let moved = plan(&dir, &workspace, "Ports.elm", "settings", "Text.elm").unwrap();
        assert!(moved.edits.is_empty());
        assert!(moved.target_imports.is_empty());
    }

    #[test]
    fn test_a_move_is_refused_where_a_new_import_closes_a_cycle_through_a_third_module() {
        // Text would import Shop for a name that the function takes from it, which is no cycle until Shop imports Text
        let price = "module Price exposing (format)\n\nimport Shop\n\n\nformat : Int -> String\nformat cents =\n    Shop.unit cents\n";
        let shop = "module Shop exposing (unit)\n\n\nunit : Int -> String\nunit cents =\n    String.fromInt cents\n";
        let text = "module Text exposing (shout)\n\nimport Till\n\n\nshout : String -> String\nshout words =\n    Till.loud words\n";
        let till = "module Till exposing (loud)\n\nimport Shop\n\n\nloud : String -> String\nloud words =\n    words ++ Shop.unit 0\n";
        let (dir, workspace) = project(&[
            ("Price.elm", price),
            ("Shop.elm", shop),
            ("Text.elm", text),
            ("Till.elm", till),
        ]);
        assert_eq!(
            plan(&dir, &workspace, "Price.elm", "format", "Text.elm")
                .unwrap()
                .target_imports,
            ["Shop"]
        );

        let calling = shop.replace(
            "module Shop exposing (unit)\n",
            "module Shop exposing (unit)\n\nimport Text\n",
        );
        let (dir, workspace) = project(&[
            ("Price.elm", price),
            ("Shop.elm", &calling),
            ("Text.elm", text),
            ("Till.elm", till),
        ]);
        assert_eq!(
            plan(&dir, &workspace, "Price.elm", "format", "Text.elm").unwrap_err(),
            "it would close an import cycle: Text would import Shop, which imports Text"
        );
    }

    #[test]
    fn test_a_moved_function_brings_its_operators() {
        let parse = "module Parse exposing (Parser, (|=), succeed)\n\n\ntype Parser a\n    = Parser a\n\n\n(|=) : Parser (a -> b) -> Parser a -> Parser b\n(|=) (Parser f) (Parser a) =\n    Parser (f a)\n\n\nsucceed : a -> Parser a\nsucceed =\n    Parser\n";
        let number = "module Number exposing (pair)\n\nimport Parse exposing (Parser, succeed, (|=))\n\n\npair : Parser ( Int, Int )\npair =\n    succeed Tuple.pair |= succeed 1 |= succeed 2\n";
        let (dir, workspace) = project(&[
            ("Parse.elm", parse),
            ("Number.elm", number),
            ("Text.elm", TEXT),
        ]);
        let moved = plan(&dir, &workspace, "Number.elm", "pair", "Text.elm").unwrap();
        assert_eq!(rewritten(&dir, &moved, "Number.elm"), number);
        assert_eq!(
            moved.target_imports,
            ["Parse exposing ((|=), Parser, succeed)"]
        );
        let text_with = |import: &str| {
            let head = "module Text exposing (shout)\n";
            TEXT.replace(head, &format!("{head}\n{import}\n"))
        };
        let refusal = |number: &str, text: &str| {
            let files = [
                ("Parse.elm", parse),
                ("Number.elm", number),
                ("Text.elm", text),
            ];
            let (dir, workspace) = project(&files);
            plan(&dir, &workspace, "Number.elm", "pair", "Text.elm").unwrap_err()
        };
        let open = number.replace("(Parser, succeed, (|=))", "(..)");
        assert_eq!(
            refusal(&open, TEXT),
            "at src/Number.elm:8 the function uses the operator |=, which no import of Text exposes"
        );
        assert_eq!(
            refusal(number, &text_with("import Parse.Advanced exposing ((|=))")),
            "at src/Number.elm:8 the function uses the operator |=, which Text takes from another module, Parse.Advanced"
        );

        let importing = text_with("import Parse exposing ((|=))");
        let (dir, workspace) = project(&[
            ("Parse.elm", parse),
            ("Number.elm", number),
            ("Text.elm", &importing),
        ]);
        let moved = plan(&dir, &workspace, "Number.elm", "pair", "Text.elm").unwrap();
        let left = number.replace("\nimport Parse exposing (Parser, succeed, (|=))\n", "");
        assert_eq!(home_of(&dir, &moved, "Number.elm"), left);
        assert_eq!(rewritten(&dir, &moved, "Number.elm"), number);
        let listed = |moved: &MovePlan| -> Vec<String> {
            let listed = moved.target_listed.iter();
            listed.map(|it| it.item.clone()).collect()
        };
        assert_eq!(listed(&moved), ["Parser", "succeed"]);
        let plain = text_with("import Parse");
        let files = [
            ("Parse.elm", parse),
            ("Number.elm", number),
            ("Text.elm", &plain),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Number.elm", "pair", "Text.elm").unwrap();
        assert_eq!(listed(&moved), ["(|=)", "Parser", "succeed"]);

        // An operator that stays keeps its import, which has the rest of the function's names no more
        let staying = format!("{number}\n\nboth =\n    f |= a\n").replace("(pair", "(both, pair");
        let (dir, workspace) = project(&[
            ("Parse.elm", parse),
            ("Number.elm", &staying),
            ("Text.elm", &importing),
        ]);
        let moved = plan(&dir, &workspace, "Number.elm", "pair", "Text.elm").unwrap();
        assert!(moved.home_edits.is_empty());
        let items = moved.home_unlisted.iter().map(|it| it.item.as_str());
        assert_eq!(items.collect::<Vec<_>>(), ["Parser", "succeed"]);
    }

    /// A project with packages, each module of these in one of its own
    fn project_with(files: &[(&str, &str)], packages: &[(&str, &str)]) -> (TempDir, Workspace) {
        let (dir, workspace) = project(files);
        let packages = packages.iter().map(|(name, content)| {
            let file = format!("{name}.elm");
            package(&dir, name, &format!("[\"{name}\"]"), &[(&file, content)])
        });
        let index = PackageIndex::read(&workspace.parser, &packages.collect::<Vec<_>>());
        assert!(workspace.packages.set(index).is_ok());
        (dir, workspace)
    }

    #[test]
    fn an_alias_that_is_a_default_qualifier_leaves_the_names_of_the_default_module() {
        let near = "module Near exposing (a, b)\n\nimport ListExtra as List\n\n\na all =\n    List.map negate (List.unique all)\n\n\nb =\n    1\n";
        let packages = [
            ("List", "module List exposing (map)\n\n\nmap =\n    1\n"),
            (
                "ListExtra",
                "module ListExtra exposing (unique)\n\n\nunique =\n    1\n",
            ),
        ];
        let (dir, workspace) = project_with(&[("Near.elm", near), ("Text.elm", TEXT)], &packages);
        let moved = plan(&dir, &workspace, "Near.elm", "a", "Text.elm").unwrap();
        assert_eq!(moved.target_imports, ["ListExtra"]);
        assert_eq!(
            rewritten(&dir, &moved, "Near.elm"),
            near.replace("List.unique", "ListExtra.unique")
        );
        let left = near.replace("\nimport ListExtra as List\n", "");
        assert_eq!(home_of(&dir, &moved, "Near.elm"), left);
    }

    #[test]
    fn a_name_of_basics_and_another_one_part_by_their_modules() {
        // The destination has all that the old module exposes, and has max of Basics too
        let sizes = "module Sizes exposing (a, max)\n\n\nmax =\n    3\n\n\na =\n    max + 1\n";
        let all = TEXT.replace(
            "\n\n\nshout :",
            "\n\nimport Sizes exposing (..)\n\n\nshout :",
        );
        let (dir, workspace) = project(&[("Sizes.elm", sizes), ("Text.elm", &all)]);
        let moved = plan(&dir, &workspace, "Sizes.elm", "a", "Text.elm").unwrap();
        assert_eq!(
            rewritten(&dir, &moved, "Sizes.elm"),
            sizes.replace("max +", "Sizes.max +")
        );

        // Or it declares one, which hides that of Basics
        let near = "module Near exposing (a, b)\n\n\na : Int -> Maybe Int\na n =\n    Just (max 1 n)\n\n\nb =\n    1\n";
        let own = format!("{TEXT}\n\nmax =\n    1\n\n\ntype Answer\n    = Just\n    | None\n\n\ntype alias Int =\n    String\n");
        let (dir, workspace) = project(&[("Near.elm", near), ("Text.elm", &own)]);
        let moved = plan(&dir, &workspace, "Near.elm", "a", "Text.elm").unwrap();
        assert_eq!(
            rewritten(&dir, &moved, "Near.elm"),
            near.replace("Int -> Maybe Int", "Basics.Int -> Maybe Basics.Int")
                .replace("Just (max 1 n)", "Maybe.Just (Basics.max 1 n)")
        );
    }

    #[test]
    fn a_port_keeps_the_type_that_it_uses_in_its_module() {
        let ports = "port module Ports exposing (describe, save)\n\n\ntype alias Payload =\n    { id : Int }\n\n\nport send : Payload -> Cmd msg\n\n\nsave id =\n    send { id = id }\n\n\ndescribe id =\n    shown { id = id }\n\n\nshown : Payload -> String\nshown payload =\n    String.fromInt payload.id\n";
        let (dir, workspace) = project(&[("Ports.elm", ports), ("Text.elm", TEXT)]);
        assert_eq!(
            plan(&dir, &workspace, "Ports.elm", "describe", "Text.elm").unwrap_err(),
            "at src/Ports.elm:19 shown uses Payload, which Ports does not expose, so Text cannot reach it. Expose Payload in Ports, or name Payload in also to move it too"
        );
        let moved = plan(
            &dir,
            &workspace,
            "Ports.elm",
            "describe Payload",
            "Text.elm",
        )
        .unwrap();
        assert_eq!(moved.exposed, ["describe", "Payload"]);
        assert_eq!(moved.home.bare, names(&["Payload"]));
        let open = ports.replace("(describe", "(Payload, describe");
        let (dir, workspace) = project(&[("Ports.elm", &open), ("Text.elm", TEXT)]);
        let moved = plan(&dir, &workspace, "Ports.elm", "describe", "Text.elm").unwrap();
        assert_eq!(moved.moved, ["describe", "shown"]);
        assert_eq!(moved.target_imports, ["Ports exposing (Payload)"]);
    }

    #[test]
    fn an_import_brings_no_name_that_the_new_module_has_another_of() {
        // The type of a variant comes with it
        let source = "module Source exposing (Kind(..), fresh, other)\n\n\ntype Kind\n    = New\n    | Old\n\n\nother =\n    Old\n\n\nfresh =\n    New == other\n";
        let foo = "module Foo exposing (Kind)\n\n\ntype alias Kind =\n    Int\n";
        let text = TEXT.replace(
            "\n\n\nshout :",
            "\n\nimport Foo exposing (Kind)\n\n\none : Kind\none =\n    1\n\n\nshout :",
        );
        let files = [
            ("Source.elm", source),
            ("Foo.elm", foo),
            ("Text.elm", &text),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Source.elm", "fresh", "Text.elm").unwrap();
        assert_eq!(moved.target_imports, ["Source exposing (other)"]);
        assert_eq!(
            rewritten(&dir, &moved, "Source.elm"),
            source.replace("New ==", "Source.New ==")
        );

        // And so does the constructor of a record with its type
        let users = "module Users exposing (User, nameOf)\n\n\ntype alias User =\n    { name : String }\n\n\nnameOf : User -> String\nnameOf user =\n    user.name\n";
        let role = "module Role exposing (Role(..))\n\n\ntype Role\n    = User\n    | Guest\n";
        let text = TEXT.replace(
            "\n\n\nshout :",
            "\n\nimport Role exposing (Role(..))\n\n\nmain =\n    User\n\n\nshout :",
        );
        let files = [
            ("Users.elm", users),
            ("Role.elm", role),
            ("Text.elm", &text),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Users.elm", "nameOf", "Text.elm").unwrap();
        assert_eq!(moved.target_imports, ["Users"]);
        assert_eq!(
            rewritten(&dir, &moved, "Users.elm"),
            users.replace("nameOf : User", "nameOf : Users.User")
        );
    }

    #[test]
    fn modules_can_share_a_qualifier_that_names_different_things() {
        let button =
            "module Button exposing (label, round)\n\n\nlabel =\n    1\n\n\nround =\n    2\n";
        let input = "module Input exposing (field)\n\n\nfield =\n    3\n";
        let page = "module Page exposing (a)\n\nimport Button as Ui\nimport Input as Ui\n\n\na =\n    Ui.label + Ui.field + Ui.round\n";
        let files = [
            ("Button.elm", button),
            ("Input.elm", input),
            ("Page.elm", page),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Button.elm", "label", "Input.elm").unwrap();
        assert_eq!(rewritten(&dir, &moved, "Page.elm"), page);
        assert_eq!(
            user(&dir, &moved, "Page.elm").unwrap(),
            &NewCalls::default()
        );

        // A third one of that qualifier has the name as well
        let other = "module Other exposing (label)\n\n\nlabel =\n    4\n";
        let shared = page
            .replace(
                "import Input as Ui\n",
                "import Input as Ui\nimport Other as Ui\n",
            )
            .replace("Button as Ui", "Button")
            .replace("Ui.round", "Button.round + Button.label");
        let files = [
            ("Button.elm", button),
            ("Input.elm", input),
            ("Other.elm", other),
            ("Page.elm", &shared),
        ];
        let (dir, workspace) = project(&files);
        assert_eq!(
            plan(&dir, &workspace, "Button.elm", "label", "Input.elm").unwrap_err(),
            "at src/Page.elm:9 Page names another label, which its import of Input would give as well"
        );
        plan(&dir, &workspace, "Button.elm", "round", "Input.elm").unwrap();
    }

    #[test]
    fn what_goes_along_unexposed_and_what_nothing_uses_clash_with_nothing() {
        // Only what moves uses step, so the new module keeps it to itself
        let near = "module Near exposing (a, b)\n\n\na =\n    step 1\n\n\nstep n =\n    n\n\n\nb =\n    1\n";
        let other = "module Other exposing (step)\n\n\nstep n =\n    n\n";
        let user = "module User exposing (c)\n\nimport Other exposing (step)\nimport Text exposing (..)\n\n\nc =\n    step 2\n";
        let files = [
            ("Near.elm", near),
            ("Other.elm", other),
            ("Text.elm", TEXT),
            ("User.elm", user),
        ];
        let (dir, workspace) = project(&files);
        let moved = plan(&dir, &workspace, "Near.elm", "a step", "Text.elm").unwrap();
        assert_eq!(moved.exposed, ["a"]);

        // A type hides one that an import gives, which the new module does not use
        let near = "module Near exposing (Attribute(..), b)\n\n\ntype Attribute\n    = Bold\n    | Plain\n\n\nb =\n    1\n";
        let html =
            "module Html exposing (..)\n\n\ntype Attribute\n    = Attribute\n\n\ntext =\n    1\n";
        let page =
            "module Page exposing (view)\n\nimport Html exposing (..)\n\n\nview =\n    text\n";
        let (dir, workspace) =
            project_with(&[("Near.elm", near), ("Page.elm", page)], &[("Html", html)]);
        let moved = plan(&dir, &workspace, "Near.elm", "Attribute", "Page.elm").unwrap();
        assert_eq!(moved.moved, ["Attribute"]);
        let using = page.replace("view =\n    text", "view : Attribute\nview =\n    text");
        let (dir, workspace) = project_with(
            &[("Near.elm", near), ("Page.elm", &using)],
            &[("Html", html)],
        );
        assert_eq!(
            plan(&dir, &workspace, "Near.elm", "Attribute", "Page.elm").unwrap_err(),
            "at src/Page.elm:6 Page names another Attribute, which the moved one would take the place of"
        );
    }

    #[test]
    fn a_move_leaves_a_module_that_the_compiler_takes() {
        // With all of it named, the file itself is what moves
        let source = "module Source exposing (b, text)\n\n\nlabel =\n    1\n\n\nb =\n    label + 1\n\n\ntext =\n    label + b\n";
        let (dir, workspace) = project(&[("Source.elm", source), ("Text.elm", TEXT)]);
        assert_eq!(
            plan(&dir, &workspace, "Source.elm", "text", "New.elm").unwrap_err(),
            "at src/Source.elm:13 text uses label, which Source does not expose, so New cannot reach it. Expose label in Source"
        );
        assert_eq!(
            plan(&dir, &workspace, "Source.elm", "b text", "New.elm").unwrap_err(),
            "Source would have nothing left. Move the file itself there, with move_file"
        );
        plan(&dir, &workspace, "Source.elm", "b text", "Text.elm").unwrap();

        // Something that nothing uses stays, and the list would be empty
        let source = format!("{source}\n\nspare =\n    2\n");
        let (dir, workspace) = project(&[("Source.elm", &source), ("Text.elm", TEXT)]);
        assert_eq!(
            plan(&dir, &workspace, "Source.elm", "b text", "Text.elm").unwrap_err(),
            "Source would expose nothing, so that no module could use what stays. Name spare in also to move it too, or expose spare in Source"
        );
        assert_eq!(
            plan(&dir, &workspace, "Source.elm", "b text", "New.elm").unwrap_err(),
            "Source would expose nothing, so that no module could use what stays. Expose spare in Source"
        );
        plan(&dir, &workspace, "Source.elm", "b text spare", "Text.elm").unwrap();
    }
}
