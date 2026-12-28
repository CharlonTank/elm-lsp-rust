//! Changing what a function or a variant takes: the order of its arguments,
//! their types, new ones and removed ones, in its declaration, in every call
//! and in every pattern.

use lsp_types::{self as lsp, TextEdit, Url};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use tree_sitter::{Node, Point};

use super::brackets::{as_argument, call_of, given_to, in_place_of};
use super::declarations::in_lines;
use super::field_operations::free_names;
use super::replacements::{has_lines, with_margin, NestedEdits, Replacements};
use super::resolve::{ModuleUses, Namespace, Target};
use super::variant_operations::{branch_of, is_comment, Stretch};
use super::Workspace;
use crate::elm_scan::scan_elm_decls;
use crate::parser::{declaration_of, line_start, to_point};

/// An argument of a function or a variant as it takes them after a change
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Argument {
    /// One that it has, by its place from 1 on
    Place(usize),
    /// One that it has, by the name of the parameter
    Named(String),
    Retyped(RetypedArgument),
    New(NewArgument),
}

/// An argument that it has, with another type
#[derive(Debug, Clone, Deserialize)]
pub struct RetypedArgument {
    /// Its place or its name
    pub argument: Box<Argument>,
    #[serde(alias = "type")]
    pub annotation: String,
    /// What takes the place of what calls give and patterns hold for it
    #[serde(default)]
    pub values: Replacements,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewArgument {
    pub name: String,
    /// Its type
    #[serde(alias = "type")]
    pub annotation: String,
    /// The code that each call gives for it, `Debug.todo` where there is none
    pub value: Option<String>,
}

/// What a change of the arguments of a function makes of the project
#[derive(Debug, Default)]
pub struct ArgumentsChange {
    pub changes: HashMap<Url, Vec<TextEdit>>,
    /// How many uses of the function changed
    pub calls: usize,
    /// The uses without all the arguments that a function of their own had to be written for
    pub wrapped: Vec<String>,
    /// The files that it cannot read
    pub unhandled: Vec<String>,
    /// The code that somebody has to look at
    pub places: Vec<ArgumentsPlace>,
}

/// Code with a use of the function or the variant that somebody has to look at
#[derive(Debug, Clone, PartialEq)]
pub struct ArgumentsPlace {
    pub uri: Url,
    pub range: lsp::Range,
    /// Why the change is not in it, or not all of it
    pub why: Option<String>,
    /// Whether it is the branch of a case that passes over a new argument
    pub passes_over: bool,
}

/// An argument after the change: one of before, by its index, or a new one
enum Planned<'a> {
    Kept(usize, Option<&'a RetypedArgument>),
    New(&'a NewArgument),
}

impl Planned<'_> {
    /// Which one of before it is, if it is one
    fn before(&self) -> Option<usize> {
        match self {
            Planned::Kept(index, _) => Some(*index),
            Planned::New(_) => None,
        }
    }

    /// What takes the place of the code that is there for an argument of another type
    fn values(&self) -> Option<&Replacements> {
        match self {
            Planned::Kept(_, retyped) => retyped.map(|retyped| &retyped.values),
            Planned::New(_) => None,
        }
        .filter(|values| !values.is_empty())
    }
}

struct Plan<'a> {
    arguments: Vec<Planned<'a>>,
    /// The names of the parameters before the change
    names: Vec<String>,
}

impl Plan<'_> {
    /// How many of the arguments after the change a call has to be given
    /// where it had the first `given` of before. `None` where what is left to
    /// a later call is not the last ones in the order of before, or not the
    /// code that this one gives.
    fn needed_with(&self, given: usize) -> Option<usize> {
        let is_known = |argument: &&Planned| argument.before().is_none_or(|index| index < given);
        let needed = self.arguments.iter().take_while(is_known).count();
        let left = self.arguments[needed..].iter().map(|argument| {
            let is_the_same = argument.values().is_none();
            argument.before().filter(|_| is_the_same)
        });
        left.eq((given..self.names.len()).map(Some))
            .then_some(needed)
    }

    fn has_a_new_one(&self) -> bool {
        self.arguments.iter().any(|it| it.before().is_none())
    }

    /// Whether the one of before at an index stays
    fn keeps(&self, index: usize) -> bool {
        self.arguments.iter().any(|it| it.before() == Some(index))
    }

    /// Whether one of before takes another place
    fn moves_one(&self) -> bool {
        let mut places = self.arguments.iter().enumerate();
        places.any(|(place, it)| it.before().is_some_and(|before| before != place))
    }

    /// The names of the parameters for a function that goes into the place of a use.
    /// None of them is in the `code` around it, or in the code that the change brings.
    fn free_names(&self, code: &str) -> Vec<String> {
        let brought = self.arguments.iter().flat_map(|argument| {
            let value = match argument {
                Planned::New(new) => new.value.as_deref(),
                Planned::Kept(..) => None,
            };
            let values = argument.values().into_iter();
            value
                .into_iter()
                .chain(values.flat_map(Replacements::new_code))
        });
        let code: Vec<&str> = std::iter::once(code).chain(brought).collect();
        free_names(&self.names, &code.join("\n"))
    }
}

impl Workspace {
    /// Have the function or the variant `name` of a file take these arguments,
    /// in this order. One of before that is not among them goes. An `Err` says
    /// why nothing can be changed.
    pub fn change_arguments(
        &self,
        uri: &Url,
        name: &str,
        arguments: &[Argument],
    ) -> Result<ArgumentsChange, String> {
        let (tree, source) = self
            .parse_uri(uri.as_str())
            .ok_or("The file cannot be read as Elm")?;
        let is_variant = name.starts_with(char::is_uppercase);
        let head = match is_variant {
            true => Head::of_variant(tree.root_node(), &source, name)?,
            false => Head::of_function(tree.root_node(), &source, name)?,
        };
        let names = head.names(&source);
        let plan = Plan {
            arguments: planned(arguments, &names, name)?,
            names,
        };

        let mut changed = ArgumentsChange::default();
        let edits = in_lines(&source, head.edits(&plan, &source).into_edits())?;
        changed.changes.insert(uri.clone(), edits);
        changed
            .places
            .extend(head.asked(&plan, &source).map(|why| ArgumentsPlace {
                uri: uri.clone(),
                range: Stretch(head.declaration, head.declaration).range(),
                why: Some(why),
                passes_over: false,
            }));

        let module = self.get_module_name_from_uri(uri);
        let target = Target {
            module: &module,
            name,
            namespace: match is_variant {
                true => Namespace::Constructor,
                false => Namespace::Value,
            },
        };
        let users = self.uses_of(&target).map_err(|error| error.to_string())?;
        for user in users {
            self.change_uses(user, name, &plan, &mut changed)?;
        }
        changed.changes.retain(|_, edits| !edits.is_empty());
        Ok(changed)
    }

    /// Have the uses in one module give what the function takes after the change
    fn change_uses(
        &self,
        ModuleUses { uri, places }: ModuleUses,
        name: &str,
        plan: &Plan,
        changed: &mut ArgumentsChange,
    ) -> Result<(), String> {
        let Some((tree, source)) = self.parse_uri(uri.as_str()) else {
            changed.unhandled.push(format!("{uri} could not be read"));
            return Ok(());
        };
        let names = places.iter().filter_map(|(range, _)| {
            let start = to_point(range.start);
            tree.root_node().descendant_for_point_range(start, start)
        });
        let rewritten = Calls::of(names, name, &source, plan).rewritten();

        changed.calls += rewritten.calls;
        let wrapped = rewritten.wrapped.iter();
        let wrapped = wrapped.map(|at| self.place_of(&uri, *at, &source));
        changed.wrapped.extend(wrapped);
        let asked = rewritten.asked.into_iter().map(|it| ArgumentsPlace {
            uri: uri.clone(),
            range: it.code.range(),
            why: it.why,
            passes_over: it.passes_over,
        });
        changed.places.extend(asked);
        let edits = in_lines(&source, rewritten.edits.into_edits())?;
        changed.changes.entry(uri).or_default().extend(edits);
        Ok(())
    }
}

/// The arguments after the change, looked up among those of before
fn planned<'a>(
    arguments: &'a [Argument],
    names: &[String],
    function: &str,
) -> Result<Vec<Planned<'a>>, String> {
    let has = || match names {
        [] => format!("{function} names no argument in its declaration"),
        names => format!("{function} takes: {}", names.join(", ")),
    };
    let mut seen = HashSet::new();
    arguments
        .iter()
        .map(|argument| {
            let (argument, retyped) = match argument {
                Argument::Retyped(retyped) => (&*retyped.argument, Some(retyped)),
                argument => (argument, None),
            };
            let (index, written) = match argument {
                Argument::New(new) => return Ok(Planned::New(new)),
                Argument::Place(place) => (
                    place.checked_sub(1).filter(|index| *index < names.len()),
                    place.to_string(),
                ),
                Argument::Named(name) => {
                    (names.iter().position(|one| one == name), name.to_string())
                }
                Argument::Retyped(_) => {
                    return Err("An argument is given by its number or its name".to_string())
                }
            };
            let index =
                index.ok_or_else(|| format!("There is no argument {written}. {}", has()))?;
            if !seen.insert(index) {
                return Err(format!("The argument {written} is there twice"));
            }
            Ok(Planned::Kept(index, retyped))
        })
        .collect()
}

/// A name with the parameters of a function behind it, or the types of a variant
struct Head<'t> {
    /// All of the function, or the variant
    declaration: Node<'t>,
    name: Node<'t>,
    parameters: Vec<Range<usize>>,
    /// The type of a function's annotation
    annotation: Option<Types>,
    is_variant: bool,
}

/// The stretches between the arrows of a type, and the arrows
#[derive(Default)]
struct Types {
    parts: Vec<Range<usize>>,
    arrows: Vec<Range<usize>>,
}

/// What stands behind the name that a node begins with, each part with its brackets
fn behind_the_name(node: Node) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut opened = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor).skip(1) {
        match child.kind() {
            "(" => opened = Some(child.start_byte()),
            ")" => parts.extend(opened.take().map(|start| start..child.end_byte())),
            _ if opened.is_some() || is_comment(child) => {}
            _ => parts.push(child.byte_range()),
        }
    }
    parts
}

/// Parts with the comments behind them, where each is the last on its line. A
/// comment there is about the part in front of it, and goes where that goes.
fn with_comments(source: &str, parts: &[Range<usize>]) -> Vec<Range<usize>> {
    let with_its_comment = |part: &Range<usize>| {
        let rest = source[part.end..].lines().next().unwrap_or("").trim_end();
        let is_last = rest.is_empty() || rest.trim_start().starts_with("--");
        is_last.then_some(part.start..part.end + rest.len())
    };
    let all: Option<Vec<Range<usize>>> = parts.iter().map(with_its_comment).collect();
    all.unwrap_or_else(|| parts.to_vec())
}

/// Have a name take other parts than the ones behind it. Each goes into the
/// place of the one that is there, so that the comments between them stay.
fn put(
    source: &str,
    name: &Range<usize>,
    held: &[Range<usize>],
    parts: &[String],
    edits: &mut NestedEdits,
) {
    for (held, part) in held.iter().zip(parts) {
        if edits.written(source, held) != *part {
            edits.replace(held.clone(), part.clone());
        }
    }
    let mut end = name.end;
    for (index, held) in held.iter().enumerate() {
        if index >= parts.len() {
            // The end of its line stays behind a comment
            let is_beside = source[end..held.start].trim().is_empty();
            let start = if is_beside { end } else { held.start };
            edits.replace(start..held.end, String::new());
        }
        end = held.end;
    }
    let between = in_front_of_each(source, name, held);
    let more = parts.iter().skip(held.len());
    let more: String = more.map(|part| format!("{between}{part}")).collect();
    put_behind(source, end, more, edits);
}

/// Put code behind the code that ends at a byte. A new line goes below the
/// comment that the line of before ends with.
fn put_behind(source: &str, end: usize, code: String, edits: &mut NestedEdits) {
    let rest = source[end..].lines().next().unwrap_or("");
    let at = match code.starts_with('\n') && rest.trim_start().starts_with("--") {
        true => end + rest.len(),
        false => end,
    };
    if !code.is_empty() {
        edits.replace(at..at, code);
    }
}

/// What stands in front of each part behind a name: a line break with a margin
/// where the first has a line of its own, and else a blank
fn in_front_of_each(source: &str, name: &Range<usize>, held: &[Range<usize>]) -> String {
    let first = held.first().map(|first| &source[name.end..first.start]);
    match first.and_then(|blank| blank.rsplit_once('\n')) {
        Some((_, margin)) if margin.trim().is_empty() => format!("\n{margin}"),
        _ => " ".to_string(),
    }
}

impl<'t> Head<'t> {
    fn of_variant(root: Node<'t>, source: &str, name: &str) -> Result<Self, String> {
        let mut cursor = root.walk();
        let types = root
            .children(&mut cursor)
            .filter(|child| child.kind() == "type_declaration");
        let variant = types
            .flat_map(|declaration| {
                let mut cursor = declaration.walk();
                let variants = declaration.children_by_field_name("unionVariant", &mut cursor);
                variants.collect::<Vec<_>>()
            })
            .find(|variant| {
                variant
                    .child(0)
                    .is_some_and(|child| &source[child.byte_range()] == name)
            })
            .ok_or(format!("The file declares no variant {name}"))?;
        Ok(Head {
            declaration: variant,
            name: variant.child(0).unwrap_or(variant),
            parameters: behind_the_name(variant),
            annotation: None,
            is_variant: true,
        })
    }

    fn of_function(root: Node<'t>, source: &str, name: &str) -> Result<Self, String> {
        let is_named = |node: &Node| &source[node.byte_range()] == name;
        let mut cursor = root.walk();
        let left = root
            .children(&mut cursor)
            .filter(|child| child.kind() == "value_declaration")
            .filter_map(|declaration| declaration.child_by_field_name("functionDeclarationLeft"))
            .find(|left| left.child(0).as_ref().is_some_and(is_named))
            .ok_or(format!(
                "The file declares no function {name} at its top level"
            ))?;
        let mut cursor = root.walk();
        let annotation = root
            .children(&mut cursor)
            .filter(|child| child.kind() == "type_annotation")
            .find(|child| {
                child
                    .child_by_field_name("name")
                    .as_ref()
                    .is_some_and(is_named)
            })
            .and_then(|annotation| annotation.child_by_field_name("typeExpression"))
            .map(types_of);

        let head = Head {
            declaration: left.parent().unwrap_or(left),
            name: left.child(0).unwrap_or(left),
            parameters: behind_the_name(left),
            annotation,
            is_variant: false,
        };
        let types = head.annotation.as_ref().map(|types| types.parts.len());
        if types.is_some_and(|types| types <= head.parameters.len()) {
            return Err(format!(
                "The type of {name} does not say what it takes one by one, so change it by its new source"
            ));
        }
        Ok(head)
    }

    /// What the parameters are called, a pattern or the type of a variant by its place
    fn names(&self, source: &str) -> Vec<String> {
        let is_name = |text: &str| {
            text.starts_with(|c: char| c.is_lowercase())
                && text.chars().all(|c| c.is_alphanumeric() || c == '_')
        };
        let texts = self
            .parameters
            .iter()
            .map(|parameter| &source[parameter.clone()]);
        texts
            .enumerate()
            .map(|(index, text)| match is_name(text) {
                true if !self.is_variant => text.to_string(),
                _ => format!("argument{}", index + 1),
            })
            .collect()
    }

    /// Why somebody has to look at the function: a parameter has a value of
    /// another type now, and nothing can take that of before out of it
    fn asked(&self, plan: &Plan, source: &str) -> Option<String> {
        if self.is_variant {
            return None;
        }
        plan.arguments.iter().find_map(|argument| {
            let parameter = &source[self.parameters[argument.before()?].clone()];
            let new = argument.values()?.of_parameter(parameter).err()?;
            let name = &source[self.name.byte_range()];
            Some(no_pattern(name, parameter, &new))
        })
    }

    /// The edits of the parameters and of the type
    fn edits(&self, plan: &Plan, source: &str) -> NestedEdits {
        let name = self.name.byte_range();
        // Behind a comment on the line of the name another one would be a part of it
        let has_more = plan.arguments.len() > self.parameters.len();
        let whole = match in_front_of_each(source, &name, &self.parameters).as_str() {
            " " if has_more => self.parameters.clone(),
            _ => with_comments(source, &self.parameters),
        };
        let parameters = plan.arguments.iter().map(|argument| {
            let code = match self.is_variant {
                true => self.type_after(argument, source),
                false => self.parameter_after(argument, source),
            };
            let comment = argument.before().map_or("", |index| {
                &source[self.parameters[index].end..whole[index].end]
            });
            format!("{code}{comment}")
        });
        let parameters: Vec<String> = parameters.collect();
        let mut edits = NestedEdits::default();
        put(source, &name, &whole, &parameters, &mut edits);

        if let Some(types) = &self.annotation {
            let whole = with_comments(source, &types.parts[..self.parameters.len()]);
            let taken = plan.arguments.iter().map(|argument| match argument {
                Planned::New(new) => type_of_argument(&new.annotation),
                Planned::Kept(index, None) => source[whole[*index].clone()].to_string(),
                Planned::Kept(index, Some(retyped)) => {
                    let comment = &source[types.parts[*index].end..whole[*index].end];
                    format!("{}{comment}", type_of_argument(&retyped.annotation))
                }
            });
            let taken: Vec<String> = taken.collect();
            types.put(source, &whole, &taken, &mut edits);
        }
        edits
    }

    /// The type of an argument of a variant
    fn type_after(&self, argument: &Planned, source: &str) -> String {
        match argument {
            Planned::New(new) => type_of_part(&new.annotation),
            Planned::Kept(_, Some(retyped)) => type_of_part(&retyped.annotation),
            Planned::Kept(index, None) => source[self.parameters[*index].clone()].to_string(),
        }
    }

    /// The parameter of a function
    fn parameter_after(&self, argument: &Planned, source: &str) -> String {
        let index = match argument {
            Planned::New(new) => return new.name.clone(),
            Planned::Kept(index, _) => *index,
        };
        let parameter = &source[self.parameters[index].clone()];
        let new = argument
            .values()
            .map(|values| values.of_parameter(parameter));
        let new = new.and_then(|new| new.ok().flatten());
        new.map_or(parameter.to_string(), |new| as_argument(&new))
    }
}

impl Types {
    /// Have a function take arguments of other types than those that are `held` here
    fn put(&self, source: &str, held: &[Range<usize>], taken: &[String], edits: &mut NestedEdits) {
        for (part, taken) in held.iter().zip(taken) {
            edits.replace(part.clone(), taken.clone());
        }
        // One that goes takes the arrow behind it along
        for (index, gone) in held.iter().enumerate().skip(taken.len()) {
            let next = self.parts[index + 1].start;
            if source[gone.end..next].trim() == "->" {
                edits.replace(gone.start..next, String::new());
            } else {
                edits.replace(gone.clone(), String::new());
                edits.replace(self.arrows[index].clone(), String::new());
            }
        }
        // Between the types stands what is between the first ones, without a comment
        let first = self.arrows.first();
        let first = first.map(|arrow| &source[self.parts[0].end..arrow.end]);
        let arrow = match first.and_then(|first| first.rsplit_once('\n')) {
            Some((_, last_line)) if last_line.trim() == "->" => format!("\n{last_line} "),
            _ => " -> ".to_string(),
        };
        let more = taken.iter().skip(held.len());
        match held.last() {
            Some(last) => {
                let more = more.map(|taken| format!("{arrow}{taken}")).collect();
                put_behind(source, last.end, more, edits);
            }
            None => {
                let more: String = more.map(|taken| format!("{taken}{arrow}")).collect();
                edits.replace(self.parts[0].start..self.parts[0].start, more);
            }
        }
    }
}

fn types_of(written: Node) -> Types {
    let mut types = Types::default();
    let mut is_open = false;
    let mut cursor = written.walk();
    for part in written.children(&mut cursor) {
        if part.kind() == "arrow" {
            types.arrows.push(part.byte_range());
            is_open = false;
        } else if is_comment(part) {
            // It stays where it is
        } else if is_open {
            types.parts.last_mut().expect("a stretch is open").end = part.end_byte();
        } else {
            types.parts.push(part.byte_range());
            is_open = true;
        }
    }
    types
}

/// The type of an argument, in brackets where it is a function
fn type_of_argument(written: &str) -> String {
    bracketed_where(written, |before, letter| before == '-' && letter == '>')
}

/// The type behind the name of a variant, in brackets where it has several parts
fn type_of_part(written: &str) -> String {
    bracketed_where(written, |_, letter| letter.is_whitespace())
}

/// A type, in brackets where two letters outside of all brackets in it ask for that
fn bracketed_where(written: &str, asks: impl Fn(char, char) -> bool) -> String {
    let written = written.trim();
    let mut depth = 0;
    let mut before = ' ';
    for letter in written.chars() {
        match letter {
            '(' | '{' => depth += 1,
            ')' | '}' => depth -= 1,
            _ if depth == 0 && asks(before, letter) => return format!("({written})"),
            _ => {}
        }
        before = letter;
    }
    written.to_string()
}

/// A use of the function or the variant, in an expression or in a pattern
struct Use<'t> {
    function: Node<'t>,
    given: Vec<Range<usize>>,
    is_pattern: bool,
    /// The argument that comes by `|>` or `<|`, where it has to go behind the name
    piped: Option<Node<'t>>,
    /// The code that it is, with what is piped into it
    stretch: Stretch<'t>,
}

impl<'t> Use<'t> {
    /// The use that has its name at a node. `None` in an annotation, a declaration and a list of names.
    fn of(name: Node<'t>, plan: &Plan) -> Option<Self> {
        let holds_a_use = |node: &Node| {
            matches!(
                node.kind(),
                "value_expr"
                    | "record_base_identifier"
                    | "union_pattern"
                    | "nullary_constructor_argument_pattern"
            )
        };
        let function = std::iter::successors(Some(name), |node| node.parent())
            .take_while(|node| node.kind() != "file")
            .find(holds_a_use)?;
        match function.kind().ends_with("pattern") {
            true => Self::in_pattern(function, plan),
            false => Some(Self::in_expression(function, plan)),
        }
    }

    fn in_pattern(pattern: Node<'t>, plan: &Plan) -> Option<Self> {
        let name = pattern.child(0)?;
        let (given, last) = match plan.names.is_empty() {
            // The parser has a parameter without brackets take the ones behind it
            true => (Vec::new(), name),
            false => (behind_the_name(pattern), pattern),
        };
        Some(Use {
            function: name,
            given,
            is_pattern: true,
            piped: None,
            stretch: Stretch(name, last),
        })
    }

    fn in_expression(function: Node<'t>, plan: &Plan) -> Self {
        let given = given_to(function);
        let whole = call_of(function).unwrap_or(function);
        let is_given_the_rest = given.len() + 1 == plan.names.len();
        let piped = piped_into(whole)
            .filter(|_| is_given_the_rest && plan.needed_with(given.len()).is_none())
            .filter(|piped| {
                piped.start_position().row == whole.end_position().row
                    && whole.start_position().row == piped.end_position().row
            });
        let last = *given.last().unwrap_or(&function);
        let stretch = match piped {
            Some(piped) if piped.start_byte() < function.start_byte() => Stretch(piped, last),
            Some(piped) => Stretch(function, piped),
            None => Stretch(function, last),
        };
        Use {
            function,
            given: given.iter().map(|given| given.byte_range()).collect(),
            is_pattern: false,
            piped,
            stretch,
        }
    }

    /// What stands in front of each argument
    fn between(&self, source: &str) -> String {
        in_front_of_each(source, &self.function.byte_range(), &self.given)
    }

    /// Whether a comment stands between the name and what it is given
    fn has_a_comment(&self, source: &str) -> bool {
        let piped = self.piped.map(|piped| piped.byte_range());
        let mut parts: Vec<Range<usize>> = self.given.iter().cloned().chain(piped).collect();
        parts.push(self.function.byte_range());
        parts.sort_by_key(|part| part.start);
        parts.windows(2).any(|parts| {
            let between = &source[parts[0].end..parts[1].start];
            between.contains("--") || between.contains("{-")
        })
    }

    /// The code that somebody has to look at where the use cannot change along:
    /// all that a pattern is for, and all of a record that is made of another
    fn asked_about(&self) -> Stretch<'t> {
        let around = |kinds: &[&str]| {
            let mut around = std::iter::successors(self.function.parent(), Node::parent);
            around.find(|node| kinds.contains(&node.kind()))
        };
        let holder = match self.function.kind() {
            _ if self.is_pattern => branch_of(self.function)
                .or_else(|| around(&["anonymous_function_expr", "value_declaration"])),
            "record_base_identifier" => around(&["record_expr"]),
            _ => None,
        };
        holder.map_or(self.stretch, |holder| Stretch(holder, holder))
    }

    /// Whether a pattern of a name alone gets brackets where it takes something
    fn stands_without_brackets(&self) -> bool {
        let kind = |node: Option<Node<'t>>| node.map_or("", |node| node.kind());
        let pattern = self.function.parent();
        let around = pattern.and_then(|pattern| pattern.parent());
        kind(pattern) == "nullary_constructor_argument_pattern"
            || kind(around) == "pattern"
                && matches!(
                    kind(around.and_then(|around| around.parent())),
                    "anonymous_function_expr" | "value_declaration"
                )
    }
}

/// The one operand that `|>` or `<|` gives an expression as its last argument
fn piped_into(expression: Node) -> Option<Node> {
    let holder = expression
        .parent()
        .filter(|it| it.kind() == "bin_op_expr")?;
    let mut cursor = holder.walk();
    let parts: Vec<Node> = holder.children(&mut cursor).collect();
    let is_pipe = |part: &Node, pipe: &str| {
        let mut leaf = *part;
        while let Some(inner) = leaf.child(0) {
            leaf = inner;
        }
        leaf.kind() == pipe
    };
    // Another operator on the other side of the expression takes a part of what it is given
    match parts.as_slice() {
        [first, operator, second, rest @ ..]
            if *second == expression
                && is_pipe(operator, "|>")
                && rest.first().is_none_or(|next| is_pipe(next, "|>")) =>
        {
            Some(*first)
        }
        [rest @ .., first, operator, second]
            if *first == expression
                && is_pipe(operator, "<|")
                && rest.last().is_none_or(|before| is_pipe(before, "<|")) =>
        {
            Some(*second)
        }
        _ => None,
    }
}

/// The uses of the function or the variant in one module
struct Calls<'a, 't> {
    name: &'a str,
    source: &'a str,
    /// What lies in another use comes before that one, which takes it along
    uses: Vec<Use<'t>>,
    plan: &'a Plan<'a>,
    /// The names that the module declares, or all of its text where that does not read
    /// as Elm. A function of its own can have none of them as a parameter.
    declared: String,
}

/// What becomes of the uses in one module
#[derive(Default)]
struct Rewritten<'t> {
    edits: NestedEdits,
    /// How many of the uses changed
    calls: usize,
    /// Where those are that became a function of their own
    wrapped: Vec<Point>,
    asked: Vec<Asked<'t>>,
}

/// Code that somebody has to look at
struct Asked<'t> {
    code: Stretch<'t>,
    bytes: Range<usize>,
    /// Whether it is about a call in it, and not about a pattern
    is_call: bool,
    why: Option<String>,
    passes_over: bool,
}

impl<'t> Rewritten<'t> {
    /// Whether somebody has to look at code in a stretch. Nothing else can take its place then.
    fn asks_about(&self, stretch: &Range<usize>) -> bool {
        let is_inside = |it: &Asked| stretch.start <= it.bytes.start && it.bytes.end <= stretch.end;
        self.asked.iter().any(is_inside)
    }

    /// Ask about what a pattern is for, once for all the patterns of it
    fn ask_about_pattern(&mut self, code: Stretch<'t>, why: Option<String>, passes_over: bool) {
        let bytes = code.bytes();
        let same = |asked: &&mut Asked| !asked.is_call && asked.bytes == bytes;
        if let Some(asked) = self.asked.iter_mut().find(same) {
            asked.passes_over |= passes_over;
            asked.why = asked.why.take().or(why);
        } else if why.is_some() || passes_over {
            self.asked.push(Asked {
                code,
                bytes,
                is_call: false,
                why,
                passes_over,
            });
        }
    }

    /// Ask about a call, with the calls in it
    fn ask_about_call(&mut self, code: Stretch<'t>, why: String) {
        let bytes = code.bytes();
        self.asked
            .retain(|it| !it.is_call || !bytes.contains(&it.bytes.start));
        self.asked.push(Asked {
            code,
            bytes,
            is_call: true,
            why: Some(why),
            passes_over: false,
        });
    }
}

/// What a call gives once the function takes other arguments
struct Given {
    arguments: Vec<String>,
    /// The names of the parameters for a function of its own, where it becomes one
    names: Vec<String>,
    /// How many of the arguments of before it has
    count: usize,
    /// Whether a later call can give the rest as it did before
    stays_a_call: bool,
}

/// Two reasons for a call to stay as it is
const HAS_A_COMMENT: &str = "has a comment between its arguments";
const HOLDS_A_QUESTION: &str = "holds a use of it that cannot be changed along";

/// Why the code that a pattern is for has to be looked at
fn no_pattern(name: &str, pattern: &str, new: &str) -> String {
    format!("{name} takes another type for `{pattern}` now, and `{new}` is no pattern for it")
}

impl<'a, 't> Calls<'a, 't> {
    fn of(
        names: impl Iterator<Item = Node<'t>>,
        name: &'a str,
        source: &'a str,
        plan: &'a Plan,
    ) -> Self {
        let mut uses: Vec<Use> = names.filter_map(|name| Use::of(name, plan)).collect();
        uses.sort_by_key(|one| one.stretch.bytes().len());
        let declared = scan_elm_decls(source).map(|scanned| {
            let names = scanned.entries.iter().map(|entry| entry.name.as_str());
            names.collect::<Vec<_>>().join("\n")
        });
        Calls {
            name,
            source,
            uses,
            plan,
            declared: declared.unwrap_or_else(|| source.to_string()),
        }
    }

    /// The names of the parameters for a function in the place of a use, which has what
    /// is `given` in it. None of them hides a name that the code there can mean.
    fn names_at(&self, one: &Use, given: &[String]) -> Vec<String> {
        let around = &self.source[declaration_of(one.function).byte_range()];
        let code = [around, &self.declared, &given.join("\n")];
        self.plan.free_names(&code.join("\n"))
    }

    /// What the change makes of the uses
    fn rewritten(&self) -> Rewritten<'t> {
        let mut all = Rewritten::default();
        for one in &self.uses {
            if one.is_pattern {
                let why = self.rewrite_pattern(one, &mut all.edits);
                let passes_over = self.plan.has_a_new_one() && branch_of(one.function).is_some();
                all.ask_about_pattern(one.asked_about(), why, passes_over);
                all.calls += 1;
                continue;
            }
            match self.rewrite_call(one, &mut all) {
                Ok(is_wrapped) => {
                    all.calls += 1;
                    all.wrapped
                        .extend(is_wrapped.then(|| one.function.start_position()));
                }
                Err(why) => {
                    let why = format!("{} takes other arguments now, and this {why}", self.name);
                    all.ask_about_call(one.asked_about(), why);
                }
            }
        }
        all.wrapped.sort();
        all.asked.sort_by_key(|asked| asked.bytes.start);
        all
    }

    /// Have a pattern of the variant hold what it takes after the change. It
    /// passes over a new argument. What comes back is why it still is not right.
    fn rewrite_pattern(&self, one: &Use, edits: &mut NestedEdits) -> Option<String> {
        let mut why = None;
        let arguments = self.plan.arguments.iter().map(|argument| {
            let given = argument.before().and_then(|index| one.given.get(index));
            let Some(given) = given else {
                return "_".to_string();
            };
            let code = &self.source[given.clone()];
            let written = edits.written(self.source, given);
            let values = argument.values();
            match values.map_or(Ok(None), |values| values.of_pattern(code, &written)) {
                Ok(new) => new.map_or(written, |new| as_argument(&new)),
                Err(new) => {
                    why = Some(no_pattern(self.name, code, &new));
                    written
                }
            }
        });
        let arguments: Vec<String> = arguments.collect();
        if one.given.is_empty() && !arguments.is_empty() && one.stands_without_brackets() {
            let name = &self.source[one.function.byte_range()];
            edits.replace(
                one.stretch.bytes(),
                format!("({name} {})", arguments.join(" ")),
            );
        } else {
            self.put(one, &arguments, edits);
        }
        why
    }

    /// Have a call give what the function takes after the change, and say
    /// whether it became a function of its own. An `Err` is why it stays as it is.
    fn rewrite_call(&self, one: &Use<'t>, all: &mut Rewritten<'t>) -> Result<bool, &'static str> {
        let given = self.given_after(one, &all.edits)?;
        if given.stays_a_call && one.piped.is_none() && !one.given.is_empty() {
            self.rewrite_in_place(one, &given.arguments, all)?;
            return Ok(false);
        }
        let bytes = one.stretch.bytes();
        if one.has_a_comment(self.source) {
            return Err(HAS_A_COMMENT);
        }
        if all.asks_about(&bytes) {
            return Err(HOLDS_A_QUESTION);
        }
        let code = match given.stays_a_call {
            true if given.arguments.is_empty() && one.piped.is_none() => return Ok(false),
            true => self.call_with(one, &given.arguments)?,
            false => self.function_with(one, &given)?,
        };
        all.edits.replace(bytes, code);
        Ok(!given.stays_a_call)
    }

    /// What a call gives after the change
    fn given_after(&self, one: &Use, edits: &NestedEdits) -> Result<Given, &'static str> {
        let piped = one.piped.map(|piped| piped.byte_range());
        let places: Vec<Range<usize>> = one.given.iter().cloned().chain(piped).collect();
        let written = places.iter().map(|place| edits.written(self.source, place));
        let mut written: Vec<String> = written.collect();
        if let Some(piped) = written.last_mut().filter(|_| one.piped.is_some()) {
            *piped = as_argument(piped);
        }
        let count = written.len().min(self.plan.names.len());
        let needed = self.plan.needed_with(count);
        // A use in an argument can have become a function, and none may hide the names of another
        let names = match needed {
            Some(_) => Vec::new(),
            None => self.names_at(one, &written),
        };
        // What is given to the function that this one returns
        let behind = written.split_off(count);

        let taken = &self.plan.arguments[..needed.unwrap_or(self.plan.arguments.len())];
        let arguments = taken.iter().map(|argument| match argument {
            Planned::New(new) => Some(self.new_argument(new, one)),
            Planned::Kept(index, _) => match (written.get(*index), argument.values()) {
                (Some(written), None) => Some(written.clone()),
                (Some(written), Some(values)) => {
                    let place = places[*index].clone();
                    let column = place.start - line_start(self.source, place.start);
                    let new = values.of(&self.source[place], written, column);
                    Some(new.map_or(written.clone(), |new| as_argument(&new)))
                }
                // A later call gives it, here by the name of the parameter
                (None, None) => Some(names[*index].clone()),
                (None, Some(values)) => {
                    let new = values.of_any(&names[*index]);
                    new.map(|new| as_argument(&new))
                }
            },
        });
        let arguments: Option<Vec<String>> = arguments.collect();
        let mut arguments = arguments.ok_or(
            "leaves an argument of another type to a later call, for which values has no \"_\"",
        )?;
        arguments.extend(behind);
        Ok(Given {
            arguments,
            names,
            count: written.len(),
            stays_a_call: needed.is_some(),
        })
    }

    /// The code that a call gives for a new argument
    fn new_argument(&self, new: &NewArgument, one: &Use) -> String {
        let value = match &new.value {
            Some(value) => as_argument(value),
            None => format!("(Debug.todo \"{}\")", new.name),
        };
        if let Some(margin) = one.between(self.source).strip_prefix('\n') {
            return with_margin(&value, margin.len());
        }
        let blank = if has_lines(&value) { "\n" } else { "" };
        let column = one.function.start_position().column + 4;
        with_margin(&format!("{blank}{value}"), column)
    }

    /// Put each argument of a call into the place of the one that is there
    fn rewrite_in_place(
        &self,
        one: &Use<'t>,
        arguments: &[String],
        all: &mut Rewritten<'t>,
    ) -> Result<(), &'static str> {
        // The question about code in an argument would be lost with it
        let mut slots = one.given.iter().zip(arguments);
        let moves_a_question = slots.any(|(given, argument)| {
            all.asks_about(given) && all.edits.written(self.source, given) != *argument
        });
        if moves_a_question {
            return Err(HOLDS_A_QUESTION);
        }
        // It can say something about the one beside it
        if self.plan.moves_one() && one.has_a_comment(self.source) {
            return Err(HAS_A_COMMENT);
        }
        self.put(one, arguments, &mut all.edits);
        Ok(())
    }

    /// The code of a call as a whole, for a name that was given nothing or got
    /// an argument by a pipe
    fn call_with(&self, one: &Use, arguments: &[String]) -> Result<String, &'static str> {
        if one.function.kind() == "record_base_identifier" {
            return Err("record is made of it, which can only be of a name alone");
        }
        let between = one.between(self.source);
        let arguments = arguments.iter().map(|it| format!("{between}{it}"));
        let name = &self.source[one.function.byte_range()];
        let call = format!("{name}{}", arguments.collect::<String>());
        // A name alone goes behind another function as it is, and a call does not
        Ok(match one.piped {
            Some(_) => call,
            None => in_place_of(one.function, self.source, &call),
        })
    }

    /// The code of a function of its own, which takes what a call leaves out
    fn function_with(&self, one: &Use, given: &Given) -> Result<String, &'static str> {
        let has_a_line = |code: &String| code.contains('\n');
        if has_a_line(&one.between(self.source)) || given.arguments.iter().any(has_a_line) {
            return Err("has several lines, and would have to be a function of its own");
        }
        let parameters: Vec<&str> = (given.count..given.names.len())
            .map(|index| match self.plan.keeps(index) {
                true => given.names[index].as_str(),
                false => "_",
            })
            .collect();
        let function = format!(
            "\\{} -> {} {}",
            parameters.join(" "),
            &self.source[one.function.byte_range()],
            given.arguments.join(" ")
        );
        let function = function.trim_end();
        let bytes = one.stretch.bytes();
        let is_in_brackets =
            self.source[..bytes.start].ends_with('(') && self.source[bytes.end..].starts_with(')');
        Ok(match is_in_brackets {
            true => function.to_string(),
            false => format!("({function})"),
        })
    }

    /// Write the arguments of a use
    fn put(&self, one: &Use, arguments: &[String], edits: &mut NestedEdits) {
        let name = one.function.byte_range();
        put(self.source, &name, &one.given, arguments, edits);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{edited, project, uri_of};
    use super::{Argument, ArgumentsChange, NewArgument, RetypedArgument};
    use lsp_types as lsp;

    const SHARE: &str = "module Share exposing (..)


give : Int -> String -> Bool
give amount name =
    amount > String.length name


again =
    give 1 \"a\"
";

    /// The body of a module that uses `Share.give`, once its arguments are these
    fn after(arguments: &[Argument], body: &str) -> (String, ArgumentsChange) {
        let main = format!("module Main exposing (..)\n\nimport Share\n\n\nmain =\n    {body}\n");
        let (dir, workspace) = project(&[("Share.elm", SHARE), ("Main.elm", &main)]);
        let changed = workspace
            .change_arguments(&uri_of(&dir, "Share.elm"), "give", arguments)
            .unwrap();
        let text = edited(&dir, &changed.changes, "Main.elm");
        let body = text.split_once("main =\n    ").unwrap().1;
        (body.trim_end().to_string(), changed)
    }

    fn reason(value: Option<&str>) -> Argument {
        Argument::New(NewArgument {
            name: "reason".to_string(),
            annotation: "Maybe String".to_string(),
            value: value.map(str::to_string),
        })
    }

    fn swapped() -> [Argument; 2] {
        [Argument::Place(2), Argument::Named("amount".to_string())]
    }

    #[test]
    fn the_declaration_takes_the_arguments_in_the_new_order() {
        let (dir, workspace) = project(&[("Share.elm", SHARE)]);
        let uri = uri_of(&dir, "Share.elm");
        let changed = workspace
            .change_arguments(&uri, "give", &swapped())
            .unwrap();
        let expected = SHARE
            .replace("Int -> String -> Bool", "String -> Int -> Bool")
            .replace("give amount name =", "give name amount =")
            .replace("give 1 \"a\"", "give \"a\" 1");
        assert_eq!(edited(&dir, &changed.changes, "Share.elm"), expected);
        assert_eq!(changed.calls, 1);
    }

    #[test]
    fn a_new_argument_goes_into_the_declaration_and_every_call() {
        let share = "module Share exposing (..)


give :
    { a : Int }
    -> ( Int, Int )
    -> Bool
give { a } ( x, y ) =
    a > x + y


all =
    [ give { a = 1 } ( give { a = 2 } ( 3, 4 ), 5 )
    , give
        { a = 6 }
        ( 7, 8 )
    ]
";
        let (dir, workspace) = project(&[("Share.elm", share)]);
        let uri = uri_of(&dir, "Share.elm");
        let arguments = [
            Argument::Place(1),
            reason(Some("Just \"b\"")),
            Argument::Place(2),
        ];
        let changed = workspace
            .change_arguments(&uri, "give", &arguments)
            .unwrap();
        assert_eq!(
            edited(&dir, &changed.changes, "Share.elm"),
            "module Share exposing (..)


give :
    { a : Int }
    -> Maybe String
    -> ( Int, Int )
    -> Bool
give { a } reason ( x, y ) =
    a > x + y


all =
    [ give { a = 1 } (Just \"b\") ( give { a = 2 } (Just \"b\") ( 3, 4 ), 5 )
    , give
        { a = 6 }
        (Just \"b\")
        ( 7, 8 )
    ]
"
        );
    }

    #[test]
    fn a_call_that_leaves_the_last_arguments_to_another_stays_one() {
        let in_front = [
            reason(Some("Nothing")),
            Argument::Place(1),
            Argument::Place(2),
        ];
        for (before, expected) in [
            (
                "List.map (Share.give 1) names",
                "List.map (Share.give Nothing 1) names",
            ),
            ("name |> Share.give 1", "name |> Share.give Nothing 1"),
            (
                "List.map2 Share.give ones names",
                "List.map2 (Share.give Nothing) ones names",
            ),
        ] {
            let (body, changed) = after(&in_front, before);
            assert_eq!(body, expected);
            assert!(changed.wrapped.is_empty());
        }
    }

    #[test]
    fn a_use_without_all_the_arguments_becomes_a_function() {
        for (before, expected) in [
            (
                "List.map (Share.give 1) names",
                "List.map (\\name -> Share.give name 1) names",
            ),
            (
                "List.map2 Share.give ones two",
                "List.map2 (\\amount name -> Share.give name amount) ones two",
            ),
            (
                "a |> f |> Share.give 1",
                "a |> f |> (\\name -> Share.give name 1)",
            ),
        ] {
            let (body, changed) = after(&swapped(), before);
            assert_eq!(body, expected);
            assert_eq!(changed.wrapped.len(), 1);
        }
        let (body, _) = after(&[Argument::Place(1)], "List.map (Share.give 1) names");
        assert_eq!(body, "List.map (\\_ -> Share.give 1) names");
    }

    #[test]
    fn a_function_has_the_names_of_the_parameters_but_for_those_that_mean_something_there() {
        let after = |uses: &str| {
            let share = format!("{SHARE}\n\n{uses}\n");
            let (dir, workspace) = project(&[("Share.elm", &share)]);
            let uri = uri_of(&dir, "Share.elm");
            let changed = workspace.change_arguments(&uri, "give", &swapped());
            let text = edited(&dir, &changed.unwrap().changes, "Share.elm");
            let (_, uses) = text.split_once("give \"a\" 1\n\n\n").unwrap();
            uses.trim_end().to_string()
        };
        assert_eq!(
            after("of names =\n    List.map (give 1) names"),
            "of names =\n    List.map (\\name -> give name 1) names"
        );
        // A parameter, and another declaration of the module
        for uses in [
            "of name =\n    List.map (give 1) [ name ]",
            "of names =\n    List.map (give 1) names\n\n\nname =\n    1",
        ] {
            let expected = uses.replace("(give 1)", "(\\name2 -> give name2 1)");
            assert_eq!(after(uses), expected);
        }
    }

    #[test]
    fn a_function_in_another_one_has_names_of_its_own() {
        let (body, changed) = after(
            &swapped(),
            "List.map (Share.give (count (Share.give (count (Share.give 1) names)) names)) names",
        );
        assert_eq!(
            body,
            "List.map (\\name3 -> Share.give name3 (count (\\name2 -> Share.give name2 (count (\\name -> Share.give name 1) names)) names)) names"
        );
        assert_eq!(changed.wrapped.len(), 3);
    }

    #[test]
    fn what_a_pipe_gives_goes_behind_the_name() {
        for (before, expected) in [
            ("\"a\" |> Share.give 1 |> not", "Share.give \"a\" 1 |> not"),
            (
                "not <| Share.give 1 <| f name",
                "not <| Share.give (f name) 1",
            ),
        ] {
            let (body, changed) = after(&swapped(), before);
            assert_eq!(body, expected);
            assert!(changed.wrapped.is_empty());
        }
    }

    #[test]
    fn an_argument_that_is_not_there_is_refused() {
        let (dir, workspace) = project(&[("Share.elm", SHARE)]);
        let uri = uri_of(&dir, "Share.elm");
        let refusal = |name: &str, arguments: &[Argument]| {
            workspace
                .change_arguments(&uri, name, arguments)
                .unwrap_err()
        };
        assert_eq!(
            refusal("give", &[Argument::Place(3)]),
            "There is no argument 3. give takes: amount, name"
        );
        assert_eq!(
            refusal(
                "give",
                &[Argument::Place(1), Argument::Named("amount".to_string())]
            ),
            "The argument amount is there twice"
        );
        assert_eq!(
            refusal("take", &[]),
            "The file declares no function take at its top level"
        );
    }

    const ACTION: &str = "module Action exposing (..)


type Action
    = SetState Int (List Int) Bool
    | Stop


undo : Action -> Action
undo action =
    case action of
        SetState id ((_ :: _) as all) True ->
            SetState id all False

        SetState id _ _ ->
            again id [ SetState id [] (id > 1), Stop ]

        Stop ->
            action


again id actions =
    case ( id, actions ) of
        ( 1, Just Stop :: _ ) ->
            Maybe.withDefault Stop

        _ ->
            identity
";

    /// The module Action, once a variant of it takes these, and the lines of the branches that could use a new one
    fn action_with(variant: &str, arguments: &[Argument]) -> (String, Vec<u32>) {
        let (dir, workspace) = project(&[("Action.elm", ACTION)]);
        let uri = uri_of(&dir, "Action.elm");
        let changed = workspace
            .change_arguments(&uri, variant, arguments)
            .unwrap();
        assert!(changed
            .places
            .iter()
            .all(|it| it.why.is_none() && it.passes_over));
        let lines = changed.places.iter().map(|at| at.range.start.line);
        let lines = lines.collect();
        (edited(&dir, &changed.changes, "Action.elm"), lines)
    }

    #[test]
    fn a_variant_takes_its_arguments_with_other_types_in_another_order() {
        let state = RetypedArgument {
            argument: Box::new(Argument::Place(3)),
            annotation: "State Int".to_string(),
            values: [("True", "Done"), ("False", "Later 1")].into(),
        };
        let arguments = [Argument::Retyped(state), Argument::Place(1), reason(None)];
        let (text, branches) = action_with("SetState", &arguments);
        let expected = ACTION
            .replace("Int (List Int) Bool", "(State Int) Int (Maybe String)")
            .replace("SetState id ((_ :: _) as all) True", "SetState Done id _")
            .replace("SetState id _ _", "SetState _ id _")
            .replace(
                "SetState id all False",
                "SetState (Later 1) id (Debug.todo \"reason\")",
            )
            .replace(
                "SetState id [] (id > 1)",
                "SetState (id > 1) id (Debug.todo \"reason\")",
            );
        assert_eq!(text, expected);
        assert_eq!(branches, [11, 14]);
    }

    #[test]
    fn a_variant_that_took_nothing_gets_brackets_where_it_is_an_argument() {
        let (text, branches) = action_with("Stop", &[reason(Some("Nothing"))]);
        let expected = ACTION
            .replace("| Stop", "| Stop (Maybe String)")
            .replace("(id > 1), Stop ]", "(id > 1), Stop Nothing ]")
            .replace("        Stop ->", "        Stop _ ->")
            .replace("Just Stop ::", "Just (Stop _) ::")
            .replace("withDefault Stop", "withDefault (Stop Nothing)");
        assert_eq!(text, expected);
        assert_eq!(branches, [17, 23]);
    }

    #[test]
    fn an_argument_of_a_function_takes_another_type() {
        let amount = RetypedArgument {
            argument: Box::new(Argument::Named("amount".to_string())),
            annotation: "Int -> Int".to_string(),
            values: [("1", "always 1")].into(),
        };
        let arguments = [Argument::Retyped(amount), Argument::Place(2)];
        let (body, _) = after(&arguments, "Share.give 1 \"a\" || Share.give 2 \"b\"");
        assert_eq!(body, "Share.give (always 1) \"a\" || Share.give 2 \"b\"");

        let (dir, workspace) = project(&[("Share.elm", SHARE)]);
        let uri = uri_of(&dir, "Share.elm");
        let changed = workspace.change_arguments(&uri, "give", &arguments);
        let text = edited(&dir, &changed.unwrap().changes, "Share.elm");
        assert!(text.contains("give : (Int -> Int) -> String -> Bool\ngive amount name ="));
    }

    #[test]
    fn a_template_goes_around_what_calls_give_and_around_the_parameter() {
        let amount = RetypedArgument {
            argument: Box::new(Argument::Place(1)),
            annotation: "Amount".to_string(),
            values: [("1", "Amount.one"), ("_", "Amount _")].into(),
        };
        let arguments = [Argument::Retyped(amount), Argument::Place(2)];
        let calls = "Share.give 1 \"a\" || Share.give (Share.most + 1) \"b\"";
        let (body, _) = after(&arguments, calls);
        let expected = calls.replace("give 1", "give Amount.one");
        let expected = expected.replace("(Share.most + 1)", "(Amount (Share.most + 1))");
        assert_eq!(body, expected);

        let (dir, workspace) = project(&[("Share.elm", SHARE)]);
        let uri = uri_of(&dir, "Share.elm");
        let changed = workspace.change_arguments(&uri, "give", &arguments);
        let text = edited(&dir, &changed.unwrap().changes, "Share.elm");
        assert!(text.contains("give : Amount -> String -> Bool\ngive (Amount amount) name ="));

        // What a pattern holds is taken out of the new type, and what it passes over is not
        let id = RetypedArgument {
            argument: Box::new(Argument::Place(1)),
            annotation: "Id".to_string(),
            values: [("_", "Id _")].into(),
        };
        let arguments = [
            Argument::Retyped(id),
            Argument::Place(2),
            Argument::Place(3),
        ];
        let (text, _) = action_with("SetState", &arguments);
        let expected = ACTION
            .replace("SetState Int", "SetState Id")
            .replace("SetState id", "SetState (Id id)");
        assert_eq!(text, expected);
    }

    /// An argument of before with another type, and what takes the place of the code for it
    fn retyped<const COUNT: usize>(place: usize, values: [(&str, &str); COUNT]) -> Argument {
        Argument::Retyped(RetypedArgument {
            argument: Box::new(Argument::Place(place)),
            annotation: "New".to_string(),
            values: values.into(),
        })
    }

    /// The code that is asked about, as it stands in the text of before
    fn asked<'a>(changed: &ArgumentsChange, text: &'a str) -> Vec<&'a str> {
        let byte = |at: lsp::Position| {
            let lines = text.split_inclusive('\n').take(at.line as usize);
            lines.map(str::len).sum::<usize>() + at.character as usize
        };
        let places = changed.places.iter().filter(|it| it.why.is_some());
        places
            .map(|it| &text[byte(it.range.start)..byte(it.range.end)])
            .collect()
    }

    /// A module Main with this body, once the arguments of `Share.give` are these, and what is asked about in it
    fn asked_after<'a>(arguments: &[Argument], body: &'a str) -> (String, Vec<&'a str>) {
        let (text, changed) = after(arguments, body);
        let before = "module Main exposing (..)\n\nimport Share\n\n\nmain =\n    ";
        let whole = format!("{before}{body}\n");
        let asked = asked(&changed, &whole).into_iter();
        let asked = asked.map(|code| &body[body.find(code).unwrap()..][..code.len()]);
        (text, asked.collect())
    }

    #[test]
    fn a_pattern_that_nothing_can_be_made_of_is_asked_about() {
        let pick = "module Pick exposing (..)


type Pick
    = Select Int
    | Other


name : Pick -> String
name pick =
    case pick of
        Select 0 ->
            \"none\"

        Select id ->
            String.fromInt id

        Other ->
            \"\"


isNone (Select 0) =
    [ Select 0, Select 1 ]
";
        let (dir, workspace) = project(&[("Pick.elm", pick)]);
        let uri = uri_of(&dir, "Pick.elm");
        // As a pattern, `noId` would be a new variable, and match every value
        let arguments = [retyped(1, [("0", "noId"), ("_", "Id _")])];
        let changed = workspace.change_arguments(&uri, "Select", &arguments);
        let changed = changed.unwrap();
        let expected = pick
            .replace("Select Int", "Select New")
            .replace("Select id", "Select (Id id)")
            .replace("[ Select 0, Select 1 ]", "[ Select noId, Select (Id 1) ]");
        assert_eq!(edited(&dir, &changed.changes, "Pick.elm"), expected);
        let asked = asked(&changed, pick);
        assert_eq!(asked[0], "Select 0 ->\n            \"none\"");
        assert!(asked[1].starts_with("isNone (Select 0) ="));
        assert_eq!(asked.len(), 2);
        assert_eq!(
            changed.places[0].why.as_deref(),
            Some("Select takes another type for `0` now, and `noId` is no pattern for it")
        );
    }

    #[test]
    fn what_a_later_call_gives_gets_its_new_type_too() {
        let name = [Argument::Place(1), retyped(2, [("_", "Name _")])];
        let amount = [
            retyped(1, [("1", "one"), ("_", "Amount _")]),
            Argument::Place(2),
        ];
        for (arguments, before, expected) in [
            (
                &name,
                "List.map (Share.give 1) names",
                "List.map (\\name -> Share.give 1 (Name name)) names",
            ),
            (&name, "\"a\" |> Share.give 1", "Share.give 1 (Name \"a\")"),
            (
                &amount,
                "List.map2 Share.give ones two",
                "List.map2 (\\amount name -> Share.give (Amount amount) name) ones two",
            ),
            // The first is given here, so nothing is left to change
            (
                &amount,
                "List.map (Share.give 1) names",
                "List.map (Share.give one) names",
            ),
        ] {
            let (body, asked) = asked_after(arguments, before);
            assert_eq!((body.as_str(), asked.len()), (expected, 0));
        }

        // The values that are given for some code say nothing about any other
        let only_one = [retyped(1, [("1", "one")]), Argument::Place(2)];
        let before = "List.map2 Share.give ones two";
        let (body, asked) = asked_after(&only_one, before);
        assert_eq!((body.as_str(), asked), (before, vec!["Share.give"]));
    }

    #[test]
    fn a_function_of_its_own_hides_no_name_that_the_change_brings() {
        let arguments = [
            reason(Some("amount")),
            Argument::Place(1),
            retyped(2, [("_", "Name name _")]),
        ];
        let (body, _) = after(&arguments, "List.map2 Share.give ones two");
        assert_eq!(
            body,
            "List.map2 (\\amount2 name2 -> Share.give amount amount2 (Name name name2)) ones two"
        );
    }

    #[test]
    fn a_use_that_cannot_change_along_is_asked_about() {
        // A comment can be about the argument beside it, and stays where that does
        let call = "Share.give 1 {- to -} \"a\" -- end";
        let (body, asked) = asked_after(&swapped(), call);
        assert_eq!(
            (body.as_str(), asked),
            (call, vec!["Share.give 1 {- to -} \"a\""])
        );
        let with_reason = [
            Argument::Place(1),
            Argument::Place(2),
            reason(Some("Nothing")),
        ];
        let (body, asked) = asked_after(&with_reason, call);
        assert_eq!((body, asked.len()), (call.replace(" --", " Nothing --"), 0));

        let before = "List.map (Share.give {- all -} 1) names";
        let (body, asked) = asked_after(&swapped(), before);
        assert_eq!(
            (body.as_str(), asked),
            (before, vec!["Share.give {- all -} 1"])
        );

        // One that is an argument of another is asked about with that where it would go elsewhere
        let nested = "Share.give (count (Share.give {- all -} 1)) (f (Share.give 2 \"b\"))";
        let (body, asked) = asked_after(&swapped(), nested);
        let expected = nested.replace("2 \"b\"", "\"b\" 2");
        assert_eq!((body, asked), (expected, vec![nested]));
        let (body, asked) = asked_after(&with_reason, nested);
        let expected = nested.replace("2 \"b\"", "2 \"b\" Nothing") + " Nothing";
        assert_eq!((body, asked), (expected, vec!["Share.give {- all -} 1"]));
    }

    #[test]
    fn a_pipe_that_gives_its_value_to_more_than_the_call_stays() {
        for (before, expected) in [
            (
                "\"a\" |> Share.give 1 >> not",
                "\"a\" |> (\\name -> Share.give name 1) >> not",
            ),
            (
                "not << Share.give 1 <| \"a\"",
                "not << (\\name -> Share.give name 1) <| \"a\"",
            ),
        ] {
            assert_eq!(after(&swapped(), before).0, expected);
        }
    }

    #[test]
    fn a_value_that_becomes_a_function_is_called_where_it_is_read() {
        let config = "module Config exposing (..)


defaults : { title : String, size : Int }
defaults =
    { title = \"\", size = 0 }


title =
    defaults.title


wide =
    { defaults | size = String.length defaults.title }
";
        let (dir, workspace) = project(&[("Config.elm", config)]);
        let uri = uri_of(&dir, "Config.elm");
        let arguments = [reason(Some("Nothing"))];
        let changed = workspace.change_arguments(&uri, "defaults", &arguments);
        let changed = changed.unwrap();
        let expected = config
            .replace("defaults : {", "defaults : Maybe String -> {")
            .replace("defaults =\n", "defaults reason =\n")
            .replace("defaults.title", "(defaults Nothing).title");
        assert_eq!(edited(&dir, &changed.changes, "Config.elm"), expected);
        // Only a name can stand in front of the bar
        assert_eq!(
            asked(&changed, config),
            ["{ defaults | size = String.length defaults.title }"]
        );
    }

    #[test]
    fn a_variant_that_took_nothing_gets_brackets_as_a_parameter() {
        let mark = "module Mark exposing (..)


type Mark
    = Mark


one Mark =
    let
        Mark =
            three
    in
    List.map (\\Mark -> 1) [ Mark ]


two Mark ( mark, _ ) Mark =
    mark
";
        let (dir, workspace) = project(&[("Mark.elm", mark)]);
        let uri = uri_of(&dir, "Mark.elm");
        let changed = workspace.change_arguments(&uri, "Mark", &[reason(Some("Nothing"))]);
        let expected = mark
            .replace("= Mark", "= Mark (Maybe String)")
            .replace("one Mark", "one (Mark _)")
            .replace(
                "two Mark ( mark, _ ) Mark",
                "two (Mark _) ( mark, _ ) (Mark _)",
            )
            .replace("        Mark =", "        (Mark _) =")
            .replace("\\Mark ->", "\\(Mark _) ->")
            .replace("[ Mark ]", "[ Mark Nothing ]");
        assert_eq!(
            edited(&dir, &changed.unwrap().changes, "Mark.elm"),
            expected
        );
    }

    #[test]
    fn the_comments_of_a_declaration_stay() {
        let share = "module Share exposing (..)


type Action
    = Take
        Int -- how many
        Bool -- whether it is done
    | Wait Int -- in seconds
    | Stop -- at once



-- GIVING


give :
    Int -- how many
    -> String -- the name
    -> Bool
give {- how many -} amount name {- of whom -} =
    amount > String.length name
";
        let (dir, workspace) = project(&[("Share.elm", share)]);
        let uri = uri_of(&dir, "Share.elm");
        let with = |name: &str, arguments: &[Argument]| {
            let changed = workspace.change_arguments(&uri, name, arguments);
            edited(&dir, &changed.unwrap().changes, "Share.elm")
        };
        let more = [Argument::Place(1), retyped(2, []), reason(None)];
        assert_eq!(
            with("Take", &more),
            share.replace(
                "Bool -- whether it is done",
                "New -- whether it is done\n        (Maybe String)"
            )
        );
        assert_eq!(
            with("Stop", &[reason(None)]),
            share.replace("| Stop", "| Stop (Maybe String)")
        );
        assert_eq!(
            with("Wait", &[Argument::Place(1), reason(None)]),
            share.replace("Wait Int", "Wait Int (Maybe String)")
        );
        // A comment goes along with what is in front of it on its line
        assert_eq!(
            with("Take", &[Argument::Place(2)]),
            share.replace("Int -- how many\n        Bool", "Bool")
        );
        let swapped = "Bool -- whether it is done\n        Int -- how many";
        assert_eq!(
            with("Take", &[Argument::Place(2), Argument::Place(1)]),
            share.replace(
                "Int -- how many\n        Bool -- whether it is done",
                swapped
            )
        );
        assert_eq!(
            with("give", &more),
            share
                .replace(
                    "-> String -- the name",
                    "-> New -- the name\n    -> Maybe String"
                )
                .replace("amount name {- of", "amount name reason {- of")
        );
        assert_eq!(
            with("give", &[Argument::Place(2)]),
            share
                .replace("    Int -- how many\n    -> String", "    String")
                .replace("amount name {- of", "name {- of")
        );
        assert_eq!(
            with("give", &[Argument::Place(1), Argument::Place(2)]),
            share
        );
    }

    #[test]
    fn a_function_that_gets_other_values_is_asked_about() {
        let (dir, workspace) = project(&[("Share.elm", SHARE)]);
        let uri = uri_of(&dir, "Share.elm");
        let with = |values| {
            let arguments = [retyped(1, values), Argument::Place(2)];
            let changed = workspace.change_arguments(&uri, "give", &arguments);
            let changed = changed.unwrap();
            let text = edited(&dir, &changed.changes, "Share.elm");
            let asked: Vec<&str> = asked(&changed, SHARE);
            (
                text,
                asked.into_iter().map(str::to_string).collect::<Vec<_>>(),
            )
        };
        // Its body still reads the amount of before
        let (text, asked) = with([("_", "_ * 100")]);
        let expected = SHARE.replace("give : Int", "give : New");
        assert_eq!(text, expected.replace("give 1", "give (1 * 100)"));
        assert_eq!(
            asked,
            ["give amount name =\n    amount > String.length name"]
        );
        assert!(with([("_", "Amount _")]).1.is_empty());
    }

    #[test]
    fn a_pipe_goes_with_the_argument_that_it_gives() {
        let (body, _) = after(&[Argument::Place(1)], "\"a\" |> Share.give 1");
        assert_eq!(body, "Share.give 1");
        let (body, _) = after(&[], "\"a\" |> Share.give 1");
        assert_eq!(body, "Share.give");
    }

    #[test]
    fn the_lines_of_a_new_value_stand_behind_the_call() {
        let value = reason(Some("if ok then\n    \"\"\"a\nb\"\"\"\n\nelse\n    name"));
        let arguments = [Argument::Place(1), Argument::Place(2), value];
        let (body, _) = after(&arguments, "Share.give 1 \"a\"");
        let margin = " ".repeat(8);
        assert_eq!(
            body,
            format!("Share.give 1 \"a\" \n{margin}(if ok then\n{margin}    \"\"\"a\nb\"\"\"\n{margin}\n{margin}else\n{margin}    name)")
        );
    }

    #[test]
    fn a_new_argument_goes_below_the_comment_of_the_last_one() {
        let call = "Share.give\n        1\n        -- to whom\n        \"a\" -- the name";
        let with_reason = [
            Argument::Place(1),
            Argument::Place(2),
            reason(Some("Nothing")),
        ];
        let (body, asked) = asked_after(&with_reason, call);
        assert_eq!((body, asked.len()), (format!("{call}\n        Nothing"), 0));
        let (body, _) = asked_after(&[Argument::Place(1)], call);
        assert_eq!(body, call.replace("\"a\"", ""));
    }
}
