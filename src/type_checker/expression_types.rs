//! The type of an expression, followed across the modules of the project.
//!
//! The inference of one file stops at a type that another module declares,
//! and gives a variable that a pattern binds a type only where a parameter's
//! annotation names it. This follows a variable to the pattern that binds it,
//! a pattern down to its parts, and a record alias or a custom type to the
//! module that declares it: `box.size.width` where `box : Box`,
//! `Square { width }` in a `case` on a `Shape`, `{ width } = size` in a
//! `let`, and `\{ width } -> …` that `List.map` is given with a list of sizes.
//! Where something on the way is not known, it gives nothing rather than a
//! guess.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tree_sitter::Node;

use super::{
    lock, DeclaredAlias, FieldDefinition, IndexedFile, TargetTypeAlias, TypeChecker, TypeKind,
};
use crate::inference::InferenceScope;
use crate::module_header::{self, ExposingInfo};
use crate::pattern_scope::{self, binding_pattern, binds, declared_name, parameters};
use crate::types::{FunctionType, RecordType, TupleType, Type, UnionType};

/// What a pattern is searched for: a variable that it binds, or one of its
/// nodes
#[derive(Clone, Copy)]
enum Wanted<'a> {
    Variable(&'a str),
    Node(usize),
}

impl Wanted<'_> {
    fn is(self, pattern: Node, source: &str) -> bool {
        match self {
            Wanted::Variable(name) => {
                pattern.kind() == "lower_pattern" && &source[pattern.byte_range()] == name
            }
            Wanted::Node(id) => pattern.id() == id,
        }
    }
}

/// A record alias of a record alias is followed this many times at most
const ALIAS_DEPTH: usize = 8;

thread_local! {
    /// Whether the question being answered ran out of steps or met a
    /// question that was still being answered, so that its answer holds
    /// only where it was asked
    static CUT_SHORT: Cell<bool> = const { Cell::new(false) };
    /// The questions being answered, which a question that they ask comes
    /// back to where an expression's type is told by itself
    static ASKING: RefCell<HashSet<(Question, usize)>> = RefCell::new(HashSet::new());
}

/// An answer to a question about an expression, which holds everywhere, or
/// `within` as many steps as it was found in
#[derive(Clone)]
pub(super) struct Answer {
    found: Option<Type>,
    within: Option<usize>,
}

/// The answers about the expressions of a file, by question and expression
pub(super) type Answers = HashMap<(Question, usize), Answer>;

/// The questions about an expression whose answers are kept
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Question {
    /// The type of the expression
    Type,
    /// The type that the place of the expression asks of it
    Asked,
    /// The type that the uses of a function give its parameter of that
    /// index, asked of the function's declaration
    Given(usize),
}

fn cut_short() -> Option<Type> {
    CUT_SHORT.with(|cut| cut.set(true));
    None
}

/// The steps from an expression to the variables, patterns and expressions
/// that tell its type, at most. A file that is being edited may hold
/// `a = b` and `b = a`.
const STEPS: usize = 32;

impl TypeChecker {
    /// The type of `expression`, as the annotations of the file at `uri`, the
    /// patterns that bind its variables and the types that the project
    /// declares tell it
    pub(super) fn type_of_expression(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
    ) -> Option<Type> {
        self.type_of_expression_within(uri, expression, source, STEPS)
    }

    /// The type of `expression`, worked out in `steps` steps at most
    fn type_of_expression_within(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let Some(steps) = steps.checked_sub(1) else {
            return cut_short();
        };
        self.remembered(Question::Type, uri, expression, steps, || {
            self.type_of_expression_once(uri, expression, source, steps)
        })
    }

    /// The answer to `question` about `expression`, as it was found before
    /// or as `answer` finds it in `steps`. An answer that ran out of steps,
    /// or met a question still being answered, holds for a question asked
    /// with as many steps or fewer; another one holds everywhere.
    fn remembered(
        &self,
        question: Question,
        uri: &str,
        expression: Node,
        steps: usize,
        answer: impl FnOnce() -> Option<Type>,
    ) -> Option<Type> {
        let key = (question, expression.id());
        let answers = || lock(&self.answers);
        if let Some(known) = answers().get(uri).and_then(|known| known.get(&key)) {
            match known.within {
                None => return known.found.clone(),
                Some(within) if steps <= within => {
                    CUT_SHORT.with(|cut| cut.set(true));
                    return known.found.clone();
                }
                Some(_) => {}
            }
        }
        if !ASKING.with(|asking| asking.borrow_mut().insert(key)) {
            return cut_short();
        }
        let outer = CUT_SHORT.with(|cut| cut.replace(false));
        let found = answer();
        let cut = CUT_SHORT.with(|cut| cut.replace(outer || cut.get()));
        ASKING.with(|asking| asking.borrow_mut().remove(&key));
        answers().entry(uri.to_string()).or_default().insert(
            key,
            Answer {
                found: found.clone(),
                within: cut.then_some(steps),
            },
        );
        found
    }

    fn type_of_expression_once(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        match expression.kind() {
            "parenthesized_expr" => {
                self.type_of_expression_within(uri, expression.named_child(0)?, source, steps)
            }
            "string_constant_expr" => Some(Type::union("String", "String", Vec::new())),
            "char_constant_expr" => Some(Type::union("Char", "Char", Vec::new())),
            "value_expr" | "record_base_identifier" => {
                let name = &source[expression.byte_range()];
                match name.rsplit_once('.') {
                    // A value of another module, through its qualifier
                    Some((qualifier, value)) if starts_lowercase(value) => {
                        self.type_of_imported(uri, Some(qualifier), value, steps)
                    }
                    None if starts_lowercase(name) => {
                        self.type_of_variable(uri, name, expression, source, steps)
                    }
                    _ => self.type_of_constructor(uri, name),
                }
            }
            // A function given all its arguments gives what it returns, and
            // given fewer, a function of the others, with the type variables
            // that the arguments it is given tell
            "function_call_expr" => {
                let target = expression.child_by_field_name("target")?;
                let function = self.type_of_expression_within(uri, target, source, steps)?;
                let mut cursor = expression.walk();
                let given: Vec<Option<Type>> = expression
                    .children_by_field_name("arg", &mut cursor)
                    .map(|argument| self.type_of_expression_within(uri, argument, source, steps))
                    .collect();
                apply(&function, &given)
            }
            "bin_op_expr" => self
                .type_of_pipeline(uri, expression, source, steps)
                .or_else(|| self.type_of_composition(uri, expression, source, steps))
                .or_else(|| self.type_of_operators(uri, expression, source, steps)),
            "tuple_expr" => {
                let mut cursor = expression.walk();
                let types = expression
                    .children_by_field_name("expr", &mut cursor)
                    .map(|part| {
                        self.type_of_expression_within(uri, part, source, steps)
                            .unwrap_or_else(Type::fresh_var)
                    })
                    .collect();
                Some(Type::Tuple(TupleType { types, alias: None }))
            }
            "list_expr" => {
                let mut cursor = expression.walk();
                let elements: Vec<Node> = expression
                    .children_by_field_name("exprList", &mut cursor)
                    .collect();
                let element = self.first_known(uri, &elements, source, steps);
                Some(Type::list(element.unwrap_or_else(Type::fresh_var)))
            }
            // The branches of a `case` or an `if` give values of one type
            "case_of_expr" => {
                let mut cursor = expression.walk();
                let values: Vec<Node> = expression
                    .children_by_field_name("branch", &mut cursor)
                    .filter_map(|branch| branch.child_by_field_name("expr"))
                    .collect();
                self.first_known(uri, &values, source, steps)
            }
            "if_else_expr" => {
                let mut cursor = expression.walk();
                let parts: Vec<Node> = expression
                    .children_by_field_name("exprList", &mut cursor)
                    .collect();
                // A condition, then its value, and the value of the last `else`
                let values: Vec<Node> = parts
                    .iter()
                    .skip(1)
                    .step_by(2)
                    .chain(parts.last())
                    .copied()
                    .collect();
                self.first_known(uri, &values, source, steps)
            }
            "let_in_expr" => {
                let body = expression.child_by_field_name("body")?;
                self.type_of_expression_within(uri, body, source, steps)
            }
            // An accessor takes the record that its place gives it
            "field_accessor_function_expr" => {
                let asked = self.expected_type_within(uri, expression, source, steps)?;
                let record = unfold(&asked).0.into_iter().next()?;
                let ty = self.field_type(uri, &record, accessed_field(expression, source)?)?;
                Some(Type::function(vec![record], ty))
            }
            // What a lambda gives, whose parameters its place tells
            "anonymous_function_expr" => {
                let body = expression.child_by_field_name("expr")?;
                let ret = self.type_of_expression_within(uri, body, source, steps)?;
                let mut cursor = expression.walk();
                let params = expression
                    .children_by_field_name("param", &mut cursor)
                    .map(|_| Type::fresh_var())
                    .collect();
                Some(Type::function(params, ret))
            }
            // An update has the type of the record it updates, and a record
            // that is written out has the fields it gives
            "record_expr" => match expression.child_by_field_name("baseRecord") {
                Some(base) => self.type_of_expression_within(uri, base, source, steps),
                None => {
                    let mut cursor = expression.walk();
                    let fields = expression
                        .children_by_field_name("field", &mut cursor)
                        .filter_map(|field| {
                            let name = field.child_by_field_name("name")?;
                            let value = field
                                .child_by_field_name("expression")
                                .and_then(|value| {
                                    self.type_of_expression_within(uri, value, source, steps)
                                })
                                .unwrap_or_else(Type::fresh_var);
                            Some((source[name.byte_range()].to_string(), value))
                        })
                        .collect();
                    Some(Type::record(fields))
                }
            },
            "field_access_expr" => {
                let target = expression.child_by_field_name("target")?;
                let record = self.type_of_expression_within(uri, target, source, steps)?;
                let mut cursor = expression.walk();
                let field = expression
                    .children(&mut cursor)
                    .filter(|child| child.kind() == "lower_case_identifier")
                    .last()?;
                self.field_type(uri, &record, &source[field.byte_range()])
            }
            _ => None,
        }
    }

    /// The type of `expressions`, which all have one type: the branches of
    /// a `case`, the elements of a list. The first one that the types of its
    /// parts tell, as `Just size` after `Nothing`, or else what the ones known
    /// tell together.
    fn first_known(
        &self,
        uri: &str,
        expressions: &[Node],
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let mut partly: Option<Type> = None;
        for expression in expressions {
            match self.type_of_expression_within(uri, *expression, source, steps) {
                Some(ty) if !has_variables(&ty) => return Some(ty),
                Some(Type::Var(_)) | None => {}
                // `Nothing` and `Just record` tell together that it is a
                // `Maybe` of that record
                Some(ty) => {
                    partly = match partly {
                        Some(earlier) => unified(&earlier, &ty).or(Some(earlier)),
                        None => Some(ty),
                    }
                }
            }
        }
        partly
    }

    /// The type of a pipeline whose operators are all `|>`, `input |> f |> g`,
    /// or all `<|`, `g <| f <| input`: what the last function gives
    fn type_of_pipeline(
        &self,
        uri: &str,
        pipeline: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let operands = Self::chain(pipeline, source, "|>", "<|")?;
        self.type_of_piped(uri, &operands, source, steps)
    }

    /// The type of operators and their operands, `a ++ b == c`: each
    /// operator applies the function that its `infix` declaration names to
    /// what it binds on either side, the operators of higher precedence
    /// first. An operand that has no known type leaves the function to tell
    /// what it gives, as `==` does.
    fn type_of_operators(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let (operands, operators) = self.operated(uri, expression, source, steps)?;
        self.type_of_operated(uri, &operands, &operators, source, steps)
    }

    /// The operands of the operators of `expression`, and the operators,
    /// one fewer
    fn operated<'t>(
        &self,
        uri: &str,
        expression: Node<'t>,
        source: &str,
        steps: usize,
    ) -> Option<(Vec<Node<'t>>, Vec<Infix>)> {
        let mut cursor = expression.walk();
        let parts: Vec<Node> = expression
            .children_by_field_name("part", &mut cursor)
            .collect();
        let operands = parts.iter().step_by(2).copied().collect();
        let operators = parts
            .iter()
            .skip(1)
            .step_by(2)
            .map(|operator| self.infix(uri, &source[operator.byte_range()], steps))
            .collect::<Option<Vec<Infix>>>()?;
        Some((operands, operators))
    }

    /// Where the operator applied last is among `operators`: of the lowest
    /// precedence, the last one of those that group to the left, the first
    /// one of the others
    fn applied_last(operators: &[Infix]) -> Option<usize> {
        let lowest = operators.iter().map(|infix| infix.precedence).min()?;
        let mut at_lowest = (0..operators.len()).filter(|&at| operators[at].precedence == lowest);
        if operators
            .iter()
            .any(|infix| infix.precedence == lowest && infix.left)
        {
            at_lowest.next_back()
        } else {
            at_lowest.next()
        }
    }

    /// The type that the operand `place` of the operators of `expression` is
    /// asked for: what the operator that takes it takes on its side, as
    /// what the other side is tells, or else what the operator is asked to
    /// give. `entry :: entries` asks for an entry of the type of the list.
    fn expected_operand(
        &self,
        uri: &str,
        expression: Node,
        place: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let (operands, operators) = self.operated(uri, expression, source, steps)?;
        let mut index = operands.iter().position(|operand| *operand == place)?;
        let (mut operands, mut operators) = (operands.as_slice(), operators.as_slice());
        // What the operands that are left are asked to give, together:
        // first what the place of the expression asks, read only where the
        // other side of the operator leaves the type open, then what the
        // operator takes on their side
        let mut asked: Option<Option<Type>> = None;
        while !operators.is_empty() {
            let at = Self::applied_last(operators)?;
            let (params, given) = unfold(&instantiated(&operators[at].function));
            let [left, right] = params.as_slice() else {
                return None;
            };
            let mut values = HashMap::new();
            let on_left = index <= at;
            let (side, other) = if on_left {
                let other = self.type_of_operated(
                    uri,
                    &operands[at + 1..],
                    &operators[at + 1..],
                    source,
                    steps,
                );
                operands = &operands[..=at];
                operators = &operators[..at];
                (left, other.map(|other| (right, other)))
            } else {
                let other =
                    self.type_of_operated(uri, &operands[..=at], &operators[..at], source, steps);
                operands = &operands[at + 1..];
                operators = &operators[at + 1..];
                index -= at + 1;
                (right, other.map(|other| (left, other)))
            };
            if let Some((param, other)) = other {
                bind(param, &other, &mut values);
            }
            if has_variables(&resolved(side, &values)) {
                let whole = asked.get_or_insert_with(|| {
                    self.expected_type_within(uri, expression, source, steps)
                });
                if let Some(whole) = whole {
                    bind(&given, whole, &mut values);
                }
            }
            asked = Some(Some(resolved(side, &values)));
        }
        asked.flatten()
    }

    /// The type of `operands` joined by `operators`, one fewer
    fn type_of_operated(
        &self,
        uri: &str,
        operands: &[Node],
        operators: &[Infix],
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        if operators.is_empty() {
            return self.type_of_expression_within(uri, *operands.first()?, source, steps);
        }
        let at = Self::applied_last(operators)?;
        // The operands only where what the operator gives hangs on them: `==`
        // gives a `Bool`, and `"a" ++ b` a `String`
        let function = &operators[at].function;
        let (_, given) = unfold(function);
        if !has_variables(&given) {
            return Some(given);
        }
        let left = self.type_of_operated(uri, &operands[..=at], &operators[..at], source, steps);
        if let Some(given) = apply(function, &[left.clone(), None]) {
            if !has_variables(&given) {
                return Some(given);
            }
        }
        let right = self.type_of_operated(
            uri,
            &operands[at + 1..],
            &operators[at + 1..],
            source,
            steps,
        );
        apply(function, &[left, right])
    }

    /// How the operator `operator` binds in the file at `uri`, from the
    /// `infix` declaration of the module that gives it: one that an import
    /// exposes it from, by name or with everything, or else Basics or List,
    /// whose operators every module imports
    fn infix(&self, uri: &str, operator: &str, steps: usize) -> Option<Infix> {
        let modules = self.file(uri)?.type_modules()?;
        let named = format!("({operator})");
        let by_name = modules.imports().iter().filter(|import| {
            matches!(&import.exposing, ExposingInfo::Explicit(names) if names.contains(&named))
        });
        let with_everything = modules
            .imports()
            .iter()
            .filter(|import| matches!(import.exposing, ExposingInfo::All));
        by_name
            .chain(with_everything)
            .map(|import| import.module_name.as_str())
            .chain(["Basics", "List"])
            .find_map(|module| {
                let declaring = self.file_of_module(module)?;
                let file = self.file(declaring)?;
                let declared = file
                    .infixes
                    .get_or_init(|| declared_infixes(file))
                    .get(operator)?;
                let root = file.tree()?.root_node();
                let function = top_level(root, &declared.function, &file.source)?;
                Some(Infix {
                    precedence: declared.precedence,
                    left: declared.left,
                    function: self.type_of_declared_value(
                        declaring,
                        function,
                        &file.source,
                        steps,
                    )?,
                })
            })
    }

    /// The type of a composition whose operators are all `>>`, `f >> g`, or
    /// all `<<`, `g << f`: a function of what the first function takes, that
    /// gives what the last one gives
    fn type_of_composition(
        &self,
        uri: &str,
        composition: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let functions = Self::chain(composition, source, ">>", "<<")?;
        let (first, others) = functions.split_first()?;
        let (params, ret) = unfold(&self.type_of_expression_within(uri, *first, source, steps)?);
        let (input, rest) = params.split_first()?;
        let output = others
            .iter()
            .try_fold(folded(rest, &ret), |value, function| {
                self.applied(uri, *function, value, source, steps)
            })?;
        Some(Type::function(vec![input.clone()], output))
    }

    /// The type of the value that `operands` give, the first one to the
    /// function that follows, and so on
    fn type_of_piped(
        &self,
        uri: &str,
        operands: &[Node],
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let (input, functions) = operands.split_first()?;
        let input = self.type_of_expression_within(uri, *input, source, steps)?;
        functions.iter().try_fold(input, |value, function| {
            self.applied(uri, *function, value, source, steps)
        })
    }

    /// The type of what `function` gives a value of type `value`: the field's
    /// type for an accessor, `.width`, which takes any record with the field
    fn applied(
        &self,
        uri: &str,
        function: Node,
        value: Type,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let function = unparenthesized(function);
        if function.kind() == "field_accessor_function_expr" {
            return self.field_type(uri, &value, accessed_field(function, source)?);
        }
        let function = self.type_of_expression_within(uri, function, source, steps)?;
        apply(&function, &[Some(value)])
    }

    /// The operands of the chain of `bin_op_expr` in the order in which they
    /// are applied, where all its operators are `forward` or all `backward`:
    /// `a |> f |> g` or `g <| f <| a`, `f >> g` or `g << f`
    fn chain<'a>(
        chain: Node<'a>,
        source: &str,
        forward: &str,
        backward: &str,
    ) -> Option<Vec<Node<'a>>> {
        let mut cursor = chain.walk();
        let parts: Vec<Node> = chain.children_by_field_name("part", &mut cursor).collect();
        let mut operands: Vec<Node> = parts.iter().step_by(2).copied().collect();
        let operators: Vec<&str> = parts
            .iter()
            .skip(1)
            .step_by(2)
            .map(|operator| &source[operator.byte_range()])
            .collect();
        if operators.is_empty() {
            return None;
        }
        if operators.iter().all(|operator| *operator == backward) {
            operands.reverse();
        } else if !operators.iter().all(|operator| *operator == forward) {
            return None;
        }
        Some(operands)
    }

    /// The type that the place of `expression` asks of it, where its context
    /// tells: as an argument of a function whose type is known, with the type
    /// variables that the other arguments and what is asked of the call give;
    /// as a function that a pipeline gives a value; as a function of a
    /// composition that is asked for a function of a known type
    pub(super) fn expected_type(&self, uri: &str, expression: Node, source: &str) -> Option<Type> {
        self.expected_type_within(uri, expression, source, STEPS)
    }

    fn expected_type_within(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let Some(steps) = steps.checked_sub(1) else {
            return cut_short();
        };
        self.remembered(Question::Asked, uri, expression, steps, || {
            self.expected_type_once(uri, expression, source, steps)
        })
    }

    fn expected_type_once(
        &self,
        uri: &str,
        expression: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let mut place = expression;
        while place.parent()?.kind() == "parenthesized_expr" {
            place = place.parent()?;
        }
        let context = place.parent()?;
        match context.kind() {
            "function_call_expr" => {
                let mut cursor = context.walk();
                let arguments: Vec<Node> =
                    context.children_by_field_name("arg", &mut cursor).collect();
                let position = arguments.iter().position(|argument| *argument == place)?;
                let target = context.child_by_field_name("target")?;
                let (params, ret) =
                    unfold(&self.type_of_expression_within(uri, target, source, steps)?);
                let mut values = HashMap::new();
                for (param, argument) in params.iter().zip(&arguments) {
                    if *argument != place {
                        if let Some(given) =
                            self.type_of_expression_within(uri, *argument, source, steps)
                        {
                            bind(param, &given, &mut values);
                        }
                    }
                }
                // A pipeline gives the call one more argument
                let mut taken = arguments.len();
                if let Some(input) = self.piped_value(uri, context, source, steps) {
                    if let Some(param) = params.get(taken) {
                        bind(param, &input, &mut values);
                    }
                    taken += 1;
                }
                // What the call is asked to give, only where the arguments
                // leave the parameter open, as it asks the place of the call
                let param = params.get(position)?;
                if taken <= params.len() && has_variables(&resolved(param, &values)) {
                    if let Some(asked) = self.expected_type_within(uri, context, source, steps) {
                        bind(&folded(&params[taken..], &ret), &asked, &mut values);
                    }
                }
                Some(resolved(param, &values))
            }
            "bin_op_expr" => {
                // A function of a pipeline takes what comes before it
                if let Some(input) = self.piped_value(uri, place, source, steps) {
                    return Some(Type::function(vec![input], Type::fresh_var()));
                }
                // A function of a composition takes what the one before it
                // gives, and the first one what the composition is asked to take
                if let Some(functions) = Self::chain(context, source, ">>", "<<") {
                    let position = functions.iter().position(|function| *function == place)?;
                    let asked = self.expected_type_within(uri, context, source, steps)?;
                    let (asked_params, _) = unfold(&asked);
                    let input = functions[..position]
                        .iter()
                        .try_fold(asked_params.first()?.clone(), |value, function| {
                            self.applied(uri, *function, value, source, steps)
                        })?;
                    return Some(Type::function(vec![input], Type::fresh_var()));
                }
                self.expected_operand(uri, context, place, source, steps)
            }
            // The value of a field: that field of the record asked for, or
            // of the record that an update updates
            "field" if context.child_by_field_name("expression") == Some(place) => {
                let name = context.child_by_field_name("name")?;
                let record_expr = context.parent()?;
                if let Some(base) = record_expr.child_by_field_name("baseRecord") {
                    let record = self.type_of_expression_within(uri, base, source, steps)?;
                    return self.field_type(uri, &record, &source[name.byte_range()]);
                }
                let asked = self.expected_type_within(uri, record_expr, source, steps)?;
                let Type::Record(asked) = &*self.record_of(uri, &asked)? else {
                    return None;
                };
                let wanted = asked.fields.get(&source[name.byte_range()])?;
                if !has_variables(wanted) {
                    return Some(wanted.clone());
                }
                // The other fields tell the type variables that this one shares
                let mut values = HashMap::new();
                let mut cursor = record_expr.walk();
                for other in record_expr.children_by_field_name("field", &mut cursor) {
                    let Some(field) = other
                        .child_by_field_name("name")
                        .and_then(|other_name| asked.fields.get(&source[other_name.byte_range()]))
                        .filter(|field| other != context && has_variables(field))
                    else {
                        continue;
                    };
                    if let Some(given) = other
                        .child_by_field_name("expression")
                        .and_then(|value| self.type_of_expression_within(uri, value, source, steps))
                    {
                        bind(field, &given, &mut values);
                    }
                }
                Some(resolved(wanted, &values))
            }
            "list_expr" => match self.expected_type_within(uri, context, source, steps)? {
                Type::Union(list) if list.name == "List" && list.params.len() == 1 => {
                    list.params.into_iter().next()
                }
                _ => None,
            },
            "tuple_expr" => {
                let mut cursor = context.walk();
                let position = context
                    .children_by_field_name("expr", &mut cursor)
                    .position(|part| part == place)?;
                match self.expected_type_within(uri, context, source, steps)? {
                    Type::Tuple(tuple) => tuple.types.into_iter().nth(position),
                    _ => None,
                }
            }
            // What a `let`, a branch or an `if` gives is what it is asked
            "let_in_expr" if context.child_by_field_name("body") == Some(place) => {
                self.expected_type_within(uri, context, source, steps)
            }
            "case_of_branch" if context.child_by_field_name("expr") == Some(place) => {
                self.expected_type_within(uri, context.parent()?, source, steps)
            }
            "if_else_expr" => {
                let mut cursor = context.walk();
                let parts: Vec<Node> = context
                    .children_by_field_name("exprList", &mut cursor)
                    .collect();
                let position = parts.iter().position(|part| *part == place)?;
                // A condition, then its value, and the value of the last `else`
                if position % 2 == 0 && position + 1 < parts.len() {
                    return None;
                }
                self.expected_type_within(uri, context, source, steps)
            }
            // The body of a lambda or of a function gives what is left of
            // its type after its parameters
            "anonymous_function_expr" if context.child_by_field_name("expr") == Some(place) => {
                let mut cursor = context.walk();
                let taken = context.children_by_field_name("param", &mut cursor).count();
                let asked = self.expected_type_within(uri, context, source, steps)?;
                let (params, ret) = unfold(&asked);
                Some(folded(params.get(taken..)?, &ret))
            }
            "value_declaration" if context.child_by_field_name("body") == Some(place) => {
                let taken = context
                    .child_by_field_name("functionDeclarationLeft")
                    .map_or(0, |left| parameters(left).len());
                let Some(annotation) = annotation_of(context) else {
                    return self.result_asked_by_uses(uri, context, taken, source, steps);
                };
                let (params, ret) = unfold(&self.annotated_type(uri, annotation)?);
                Some(folded(params.get(taken..)?, &ret))
            }
            _ => None,
        }
    }

    /// The type of the value that a pipeline gives `operand`, the function
    /// after `|>` or before `<|`
    fn piped_value(&self, uri: &str, operand: Node, source: &str, steps: usize) -> Option<Type> {
        let mut place = operand;
        while place.parent()?.kind() == "parenthesized_expr" {
            place = place.parent()?;
        }
        let operands = Self::chain(place.parent()?, source, "|>", "<|")?;
        let position = operands.iter().position(|part| *part == place)?;
        if position == 0 {
            return None;
        }
        self.type_of_piped(uri, &operands[..position], source, steps)
    }

    /// The definition of the field `field` of a record of type `ty`, where
    /// `ty` is a type that the project declares: Some(None) where that type
    /// has no such field. None where `ty` does not tell, as a record that is
    /// no alias's, or an alias of a record that takes more fields than its
    /// own.
    pub(super) fn field_of_type(
        &self,
        uri: &str,
        ty: &Type,
        field: &str,
    ) -> Option<Option<FieldDefinition>> {
        let mut current = ty.clone();
        for _ in 0..ALIAS_DEPTH {
            let Type::Union(named) = &current else {
                return match &current {
                    Type::Record(record) if record.fields.contains_key(field) => {
                        let fields: Vec<String> = record.fields.keys().cloned().collect();
                        Some(match record.base_type {
                            Some(_) => self.field_of_extensible(&fields, field),
                            // A record that a type writes out is an alias's
                            // record only where it has the alias's fields
                            None => self.find_type_alias_by_fields(&fields, field, true),
                        })
                    }
                    _ => None,
                };
            };
            let Some(body) = self.alias_body(uri, named) else {
                // A custom type has no field, and a type of a package is not known
                return self
                    .declaration_of(uri, named, TypeKind::Custom)
                    .map(|_| None);
            };
            match &*body {
                Type::Record(record) if record.fields.contains_key(field) => {
                    let module =
                        self.module_of_type(uri, &named.module, &named.name, TypeKind::Alias)?;
                    return Some(self.find_field_in_type_alias(&module, &named.name, field));
                }
                Type::Record(record) => return record.base_type.is_none().then_some(None),
                Type::Union(_) => current = (*body).clone(),
                _ => return Some(None),
            }
        }
        None
    }

    /// The field `field` of an extensible record, `{ a | … }`, that has the
    /// fields `fields`: the field of the one alias that has them all, as a
    /// record that the project declares fits there only where it has them.
    /// None where none does or several do.
    pub(super) fn field_of_extensible(
        &self,
        fields: &[String],
        field: &str,
    ) -> Option<FieldDefinition> {
        self.find_type_alias_by_fields(fields, field, false)
    }

    /// The type of the record pattern, or of another part of a pattern, that
    /// a function, a lambda, a `case` branch or a `let` binds
    pub(super) fn type_of_pattern(&self, uri: &str, pattern: Node, source: &str) -> Option<Type> {
        let (root, _) = binding_pattern(pattern)?;
        self.type_in_binding(uri, root, Wanted::Node(pattern.id()), source, STEPS)
    }

    /// The type of the variable `name` used at `at`, from the nearest scope
    /// that binds it. Elm lets no binding hide another, so that one is the
    /// variable's.
    fn type_of_variable(
        &self,
        uri: &str,
        name: &str,
        at: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let mut child = at;
        while let Some(scope) = child.parent() {
            let roots: Vec<Node> = match scope.kind() {
                "case_of_branch" => scope.child_by_field_name("pattern").into_iter().collect(),
                "anonymous_function_expr" => {
                    let mut cursor = scope.walk();
                    let params = scope.children_by_field_name("param", &mut cursor);
                    params.collect()
                }
                "value_declaration" => scope
                    .child_by_field_name("functionDeclarationLeft")
                    .map(parameters)
                    .unwrap_or_default(),
                "let_in_expr" => {
                    let mut cursor = scope.walk();
                    let declarations: Vec<Node> = scope
                        .children_by_field_name("valueDeclaration", &mut cursor)
                        .collect();
                    for declaration in &declarations {
                        if declared_name(*declaration, source) == Some(name) {
                            return self.type_of_declared_value(uri, *declaration, source, steps);
                        }
                    }
                    declarations
                        .iter()
                        .filter_map(|declaration| declaration.child_by_field_name("pattern"))
                        .collect()
                }
                // Bound nowhere in the module's declarations: a declaration of
                // the module, or else a value that an import exposes by name
                "file" => {
                    return match top_level(scope, name, source) {
                        Some(declaration) => {
                            self.type_of_declared_value(uri, declaration, source, steps)
                        }
                        None => self.type_of_imported(uri, None, name, steps),
                    };
                }
                _ => Vec::new(),
            };
            if let Some(root) = roots.into_iter().find(|root| binds(*root, name, source)) {
                return self.type_in_binding(uri, root, Wanted::Variable(name), source, steps);
            }
            child = scope;
        }
        None
    }

    /// The type of what a declaration declares: its annotation, or else,
    /// for a value without parameters, the type of its body
    fn type_of_declared_value(
        &self,
        uri: &str,
        declaration: Node,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        // Each use of the value has type variables of its own, which do not
        // stand for those of another value's type that have the same names
        if let Some(annotation) = annotation_of(declaration) {
            return Some(instantiated(&self.annotated_type(uri, annotation)?));
        }
        let left = declaration.child_by_field_name("functionDeclarationLeft")?;
        let body = declaration.child_by_field_name("body")?;
        let ret = self.type_of_expression_within(uri, body, source, steps)?;
        // A function without an annotation gives what its body gives, from
        // parameters whose types its body tells where its uses do
        let taken = parameters(left).len();
        Some(instantiated(&folded(
            &(0..taken).map(|_| Type::fresh_var()).collect::<Vec<_>>(),
            &ret,
        )))
    }

    /// The type of the value `name` of another module, which the file at
    /// `uri` reaches through `qualifier`, or else through an import that
    /// exposes it by name
    fn type_of_imported(
        &self,
        uri: &str,
        qualifier: Option<&str>,
        name: &str,
        steps: usize,
    ) -> Option<Type> {
        let file = self.file(uri)?;
        let modules: Vec<String> = match qualifier {
            Some(qualifier) => file
                .type_modules()?
                .modules_named(qualifier)
                .into_iter()
                .map(str::to_string)
                .collect(),
            // An import that exposes everything may or may not hold it, but
            // Basics, which every module imports so, declares what it does
            None => vec![file
                .type_modules()?
                .imports()
                .iter()
                .find(|import| {
                    matches!(import.exposing, ExposingInfo::Explicit(_))
                        && import.exposing.exposes_value(name)
                })
                .map_or_else(|| "Basics".to_string(), |import| import.module_name.clone())],
        };
        // The one of those modules that declares it
        let (declaring, declaration) = modules.iter().find_map(|module| {
            let declaring = self.file_of_module(module)?;
            let declaring_file = self.file(declaring)?;
            let root = declaring_file.tree()?.root_node();
            Some((declaring, top_level(root, name, &declaring_file.source)?))
        })?;
        let source = &self.file(declaring)?.source;
        self.type_of_declared_value(declaring, declaration, source, steps)
    }

    /// The type of the `wanted` part of the pattern `root`, which a `case`
    /// branch, a lambda, a function or a `let` binds
    fn type_in_binding(
        &self,
        uri: &str,
        root: Node,
        wanted: Wanted,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let binder = root.parent()?;
        let bound = match binder.kind() {
            "case_of_branch" => {
                let subject = binder.parent()?.child_by_field_name("expr")?;
                self.type_of_expression_within(uri, subject, source, steps)
            }
            "anonymous_function_expr" => {
                let mut cursor = binder.walk();
                let index = binder
                    .children_by_field_name("param", &mut cursor)
                    .position(|param| param.id() == root.id())?;
                self.type_of_lambda_parameter(uri, binder, index, source, steps)
            }
            "function_declaration_left" => {
                let index = parameters(binder)
                    .iter()
                    .position(|param| param.id() == root.id())?;
                let declaration = binder.parent()?;
                self.parameter_type(uri, declaration, index, source, steps)
            }
            "value_declaration" => {
                let body = binder.child_by_field_name("body")?;
                self.type_of_expression_within(uri, body, source, steps)
            }
            _ => None,
        };
        self.type_in_pattern(uri, root, bound, wanted, source)
    }

    /// The type of the parameter `index` of the function that `declaration`
    /// declares: what its annotation writes, or else what its uses give. An
    /// extensible record, `{ a | … }`, that the fields of several aliases
    /// fit, as the parameter or within its type, `List { a | … }`, is the
    /// alias that the uses give in its place, where they all give one.
    pub(super) fn parameter_type(
        &self,
        uri: &str,
        declaration: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let Some(annotation) = annotation_of(declaration) else {
            return self.type_from_calls(uri, declaration, index, source, steps);
        };
        let Type::Function(function) = self.annotated_type(uri, annotation)? else {
            return None;
        };
        let annotated = function.params.get(index)?;
        if !self.has_unsettled_record(annotated) {
            return Some(annotated.clone());
        }
        Some(
            match self.type_from_calls(uri, declaration, index, source, steps) {
                Some(given) => self.refined(uri, annotated, &given),
                None => annotated.clone(),
            },
        )
    }

    /// The one alias that has all the fields of the extensible record
    /// `record`, where one alone has them
    fn alias_fitting(&self, record: &RecordType) -> Option<FieldDefinition> {
        record.base_type.as_ref()?;
        let fields: Vec<String> = record.fields.keys().cloned().collect();
        self.field_of_extensible(&fields, fields.first()?)
    }

    /// Whether `ty` has an extensible record that the fields of no alias or
    /// of several fit
    fn has_unsettled_record(&self, ty: &Type) -> bool {
        let mut found = false;
        rewrite(ty, &mut |part| {
            if let Type::Record(record) = part {
                found |= record.base_type.is_some() && self.alias_fitting(record).is_none();
            }
            None
        });
        found
    }

    /// `ty`, with each extensible record in it that the fields of one alias
    /// alone fit, that alias
    fn with_records_settled(&self, ty: &Type) -> Type {
        rewrite(ty, &mut |part| {
            let Type::Record(record) = part else {
                return None;
            };
            let alias = self.alias_fitting(record)?;
            Some(Type::union(
                alias.module_name,
                alias.type_alias_name?,
                Vec::new(),
            ))
        })
    }

    /// `annotated`, with each extensible record in it that `given` has an
    /// alias in place of, an alias that has all the record's fields, that
    /// alias
    fn refined(&self, uri: &str, annotated: &Type, given: &Type) -> Type {
        let all = |annotated: &[Type], given: &[Type]| -> Vec<Type> {
            annotated
                .iter()
                .zip(given)
                .map(|(annotated, given)| self.refined(uri, annotated, given))
                .collect()
        };
        match (annotated, given) {
            (Type::Record(record), Type::Union(_))
                if record.base_type.is_some()
                    && record
                        .fields
                        .keys()
                        .all(|field| self.field_type(uri, given, field).is_some()) =>
            {
                given.clone()
            }
            (Type::Record(record), Type::Record(other)) => Type::Record(RecordType {
                fields: record
                    .fields
                    .iter()
                    .map(|(name, ty)| {
                        let refined = match other.fields.get(name) {
                            Some(other) => self.refined(uri, ty, other),
                            None => ty.clone(),
                        };
                        (name.clone(), refined)
                    })
                    .collect(),
                ..record.clone()
            }),
            (Type::Union(union), Type::Union(other))
                if union.name == other.name && union.params.len() == other.params.len() =>
            {
                Type::Union(UnionType {
                    params: all(&union.params, &other.params),
                    ..union.clone()
                })
            }
            (Type::Tuple(tuple), Type::Tuple(other)) if tuple.types.len() == other.types.len() => {
                Type::Tuple(TupleType {
                    types: all(&tuple.types, &other.types),
                    ..tuple.clone()
                })
            }
            (Type::Function(function), Type::Function(other))
                if function.params.len() == other.params.len() =>
            {
                Type::Function(FunctionType {
                    params: all(&function.params, &other.params),
                    ret: Box::new(self.refined(uri, &function.ret, &other.ret)),
                    ..function.clone()
                })
            }
            _ => annotated.clone(),
        }
    }

    /// The alias that `refined` puts in place of the extensible record of
    /// `annotated` that has the fields `fields`
    fn settled<'t>(annotated: &Type, refined: &'t Type, fields: &[&str]) -> Option<&'t Type> {
        let first = |pairs: Vec<(&Type, &'t Type)>| {
            pairs
                .into_iter()
                .find_map(|(annotated, refined)| Self::settled(annotated, refined, fields))
        };
        match (annotated, refined) {
            (Type::Record(record), Type::Union(_))
                if record.base_type.is_some()
                    && record.fields.len() == fields.len()
                    && fields
                        .iter()
                        .all(|field| record.fields.contains_key(*field)) =>
            {
                Some(refined)
            }
            (Type::Record(record), Type::Record(other)) => first(
                record
                    .fields
                    .iter()
                    .filter_map(|(name, ty)| Some((ty, other.fields.get(name)?)))
                    .collect(),
            ),
            (Type::Union(union), Type::Union(other)) => {
                first(union.params.iter().zip(&other.params).collect())
            }
            (Type::Tuple(tuple), Type::Tuple(other)) => {
                first(tuple.types.iter().zip(&other.types).collect())
            }
            (Type::Function(function), Type::Function(other)) => first(
                function
                    .params
                    .iter()
                    .zip(&other.params)
                    .chain([(&*function.ret, &*other.ret)])
                    .collect(),
            ),
            _ => None,
        }
    }

    /// The alias that the record type `record` of an annotation stands for,
    /// where it is in a parameter of the annotated function, as
    /// `parameter_type` takes it
    pub(super) fn type_of_annotated_parameter(
        &self,
        uri: &str,
        record: Node,
        source: &str,
    ) -> Option<Type> {
        let held = self.parameter_holding(uri, record, source)?;
        let refined = self.parameter_type(uri, held.declaration, held.index, source, STEPS)?;
        Self::settled(&held.annotated, &refined, &held.fields).cloned()
    }

    /// Whether a use of the function whose annotation writes the record type
    /// `record` in a parameter gives a record of the alias `target` there
    pub fn record_given_alias(
        &self,
        uri: &str,
        record: Node,
        source: &str,
        target: &TargetTypeAlias,
    ) -> bool {
        let Some(held) = self.parameter_holding(uri, record, source) else {
            return false;
        };
        let uses = self.uses_of_function(uri, held.declaration, source);
        uses.into_iter().flatten().any(|(at, function)| {
            let given = self.file(at).and_then(|file| {
                self.parameter_given(at, function, held.index, &file.source, STEPS)
            });
            given.is_some_and(|given| {
                let given = self.with_records_settled(&given);
                matches!(
                    Self::settled(&held.annotated, &given, &held.fields),
                    Some(Type::Union(alias))
                        if alias.name == target.name && alias.module == target.module
                )
            })
        })
    }

    /// The parameter of the annotated function whose type holds the record
    /// type `record`, between the arrows of the annotation, of which only
    /// the first one is called a part. None for what the function gives.
    fn parameter_holding<'t>(
        &self,
        uri: &str,
        record: Node<'t>,
        source: &'t str,
    ) -> Option<HeldRecord<'t>> {
        let mut part = record;
        let arrows = loop {
            let parent = part.parent()?;
            if parent.kind() == "type_expression"
                && parent
                    .parent()
                    .is_some_and(|annotation| annotation.kind() == "type_annotation")
            {
                break parent;
            }
            part = parent;
        };
        let annotation = arrows.parent()?;
        let mut cursor = arrows.walk();
        let parts: Vec<Node> = arrows
            .children(&mut cursor)
            .filter(|part| part.kind().contains("type"))
            .collect();
        let index = parts.iter().position(|each| each.id() == part.id())?;
        // The last one is what the function gives
        if index + 1 == parts.len() {
            return None;
        }
        let declaration = annotation.next_named_sibling().filter(|declaration| {
            annotation_of(*declaration).map(|written| written.id()) == Some(annotation.id())
        })?;
        let Type::Function(function) = self.annotated_type(uri, annotation)? else {
            return None;
        };
        let mut cursor = record.walk();
        let fields = record
            .children_by_field_name("fieldType", &mut cursor)
            .filter_map(|field| field.child_by_field_name("name"))
            .map(|name| &source[name.byte_range()])
            .collect();
        Some(HeldRecord {
            declaration,
            index,
            annotated: function.params.get(index)?.clone(),
            fields,
        })
    }

    /// The type of the parameter `index` of a function, from the uses that
    /// give it: those of its `let`, or of its module, and of the modules that
    /// import it where its module exposes it. The uses must give arguments
    /// of one type. Elm gives a function without
    /// an annotation a type of its own at each call, so that one call of
    /// another type tells nothing about the others.
    fn type_from_calls(
        &self,
        uri: &str,
        declaration: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        // Kept, as each use of the parameter asks for it. Functions that call
        // each other, which would be followed round and round, meet the
        // question while it is being answered.
        self.remembered(Question::Given(index), uri, declaration, steps, || {
            self.type_given_by_calls(uri, declaration, index, source, steps)
        })
    }

    /// The uses of `name`, a value that the module at `uri` declares and
    /// exposes, in the other modules of the project: after a qualifier that an
    /// import of the module gives, or alone where the import exposes it
    fn uses_elsewhere(&self, uri: &str, name: &str) -> Vec<(&str, Node<'_>)> {
        let Some(module) = self.file(uri).and_then(|file| file.type_modules()) else {
            return Vec::new();
        };
        let module = module.own_module();
        let mut uses = Vec::new();
        for (other, file) in &self.files {
            if other == uri || !file.source.contains(name) || !file.source.contains(module) {
                continue;
            }
            let (Some(tree), Some(modules)) = (file.tree(), file.type_modules()) else {
                continue;
            };
            for import in modules.imports() {
                if import.module_name != module {
                    continue;
                }
                let qualifier = import.alias.as_deref().unwrap_or(&import.module_name);
                let mut written = vec![format!("{qualifier}.{name}")];
                if import.exposing.exposes_value(name) {
                    written.push(name.to_string());
                }
                for written in written {
                    let found =
                        pattern_scope::variable_uses(tree.root_node(), &written, &file.source);
                    uses.extend(found.into_iter().map(|node| (other.as_str(), node)));
                }
            }
        }
        uses
    }

    /// The one type that the calls of `declaration`'s function give as its
    /// parameter `index`, as `type_from_calls` takes it
    fn type_given_by_calls(
        &self,
        uri: &str,
        declaration: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let mut found: Option<Type> = None;
        for (at, function) in self.uses_of_function(uri, declaration, source)? {
            let at_source = &self.file(at)?.source;
            let given = self.parameter_given(at, function, index, at_source, steps)?;
            if matches!(given, Type::Var(_)) {
                return None;
            }
            // A record that the annotation of another function writes, of
            // fields that one alias alone has, is that alias, which another
            // use may give by name
            let given = self.with_records_settled(&given);
            // Two uses tell one type where their type variables make them the
            // same: `Nothing` and `Just contact`, or two records written out
            // with the same fields
            found = Some(match found {
                None => given,
                Some(earlier) => unified(&earlier, &given)?,
            });
        }
        found
    }

    /// The uses of the function that `declaration` declares, each as its file
    /// and its name there: in its `let`, or in its module and in the modules
    /// that import it where its module exposes it. Not those in its own
    /// body, where the function has the one type that it is given.
    fn uses_of_function<'s>(
        &'s self,
        uri: &'s str,
        declaration: Node<'s>,
        source: &'s str,
    ) -> Option<Vec<(&'s str, Node<'s>)>> {
        let name = declared_name(declaration, source)?;
        let scope = declaration.parent()?;
        let elsewhere = match scope.kind() {
            "let_in_expr" => Vec::new(),
            "file" => {
                let tree = self.file(uri)?.tree()?;
                if module_header::exposing(tree, source).exposes_value(name) {
                    self.uses_elsewhere(uri, name)
                } else {
                    Vec::new()
                }
            }
            _ => return None,
        };
        let within = declaration.byte_range();
        let here = pattern_scope::variable_uses(scope, name, source)
            .into_iter()
            .filter(|function| !within.contains(&function.start_byte()))
            .map(|function| (uri, function));
        Some(here.chain(elsewhere).collect())
    }

    /// What the uses of the function that `declaration` declares, without an
    /// annotation, ask of what it gives once it has its `taken` parameters,
    /// where they all ask one type
    fn result_asked_by_uses(
        &self,
        uri: &str,
        declaration: Node,
        taken: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let mut found: Option<Type> = None;
        for (at, function) in self.uses_of_function(uri, declaration, source)? {
            let at_source = &self.file(at)?.source;
            let call = function.parent().filter(|call| {
                call.kind() == "function_call_expr"
                    && call.child_by_field_name("target") == Some(function)
            });
            let (place, given) = match call {
                Some(call) => {
                    let mut cursor = call.walk();
                    (
                        call,
                        call.children_by_field_name("arg", &mut cursor).count(),
                    )
                }
                None => (function, 0),
            };
            let asked = self.expected_type_within(at, place, at_source, steps)?;
            let (params, ret) = unfold(&asked);
            let asked = folded(params.get(taken.checked_sub(given)?..)?, &ret);
            if matches!(asked, Type::Var(_)) {
                return None;
            }
            found = Some(match found {
                None => asked,
                Some(earlier) => unified(&earlier, &asked)?,
            });
        }
        found
    }

    /// The type that a use of a function gives its parameter `index`: the
    /// argument of a call, or else what the place of the function, or of the
    /// call that gives it fewer arguments, asks of it
    fn parameter_given(
        &self,
        uri: &str,
        function: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let call = function.parent().filter(|call| {
            call.kind() == "function_call_expr"
                && call.child_by_field_name("target") == Some(function)
        });
        let (place, taken) = match call {
            Some(call) => {
                let mut cursor = call.walk();
                let arguments: Vec<Node> =
                    call.children_by_field_name("arg", &mut cursor).collect();
                if let Some(argument) = arguments.get(index) {
                    return self.type_of_expression_within(uri, *argument, source, steps);
                }
                (call, arguments.len())
            }
            None => (function, 0),
        };
        let asked = self.expected_type_within(uri, place, source, steps)?;
        unfold(&asked).0.into_iter().nth(index - taken)
    }

    /// The type of the `wanted` part of `pattern`, a pattern of type `ty`
    /// where that is known
    fn type_in_pattern(
        &self,
        uri: &str,
        pattern: Node,
        ty: Option<Type>,
        wanted: Wanted,
        source: &str,
    ) -> Option<Type> {
        if wanted.is(pattern, source) {
            return ty;
        }
        let mut cursor = pattern.walk();
        let parts: Vec<Node> = pattern.named_children(&mut cursor).collect();
        match pattern.kind() {
            // `child as name`, where the name stands for the whole
            "pattern" => parts
                .into_iter()
                .find_map(|part| self.type_in_pattern(uri, part, ty.clone(), wanted, source)),
            "record_pattern" => {
                let field = parts.into_iter().find(|part| wanted.is(*part, source))?;
                self.field_type(uri, &ty?, &source[field.byte_range()])
            }
            "union_pattern" => {
                let constructor = pattern.child_by_field_name("constructor")?;
                let arguments =
                    self.constructor_arguments(uri, ty.as_ref(), &source[constructor.byte_range()]);
                let mut cursor = pattern.walk();
                let patterns = pattern.children_by_field_name("argPattern", &mut cursor);
                let found = patterns
                    .filter(|part| part.is_named())
                    .enumerate()
                    .find_map(|(index, part)| {
                        let argument = arguments.as_ref().and_then(|types| types.get(index));
                        self.type_in_pattern(uri, part, argument.cloned(), wanted, source)
                    });
                found
            }
            "tuple_pattern" => parts.into_iter().enumerate().find_map(|(index, part)| {
                let element = match &ty {
                    Some(Type::Tuple(tuple)) => tuple.types.get(index).cloned(),
                    _ => None,
                };
                self.type_in_pattern(uri, part, element, wanted, source)
            }),
            // `head :: tail`, where the last part is the rest of the list
            "cons_pattern" => {
                let last = parts.len().checked_sub(1)?;
                parts.into_iter().enumerate().find_map(|(index, part)| {
                    let part_type = if index == last {
                        ty.clone()
                    } else {
                        ty.as_ref().and_then(list_element)
                    };
                    self.type_in_pattern(uri, part, part_type, wanted, source)
                })
            }
            "list_pattern" => parts.into_iter().find_map(|part| {
                self.type_in_pattern(
                    uri,
                    part,
                    ty.as_ref().and_then(list_element),
                    wanted,
                    source,
                )
            }),
            _ => None,
        }
    }

    /// The types of the arguments of `constructor`, a variant of the custom
    /// type `ty`. Where `ty` is not known, of the one custom type of the
    /// project that has such a variant.
    fn constructor_arguments(
        &self,
        uri: &str,
        ty: Option<&Type>,
        constructor: &str,
    ) -> Option<Vec<Type>> {
        let name = constructor.rsplit('.').next()?;
        let union = match ty {
            Some(Type::Union(union)) => union.clone(),
            // Not known: the custom type that has such a variant
            _ => {
                let qualifier = constructor.rsplit_once('.').map(|(qualifier, _)| qualifier);
                self.owner_of_variant(uri, qualifier, name)?
            }
        };
        // The core's, which no module of the project declares. Result is
        // known without an import that says its module.
        let builtin = match (union.module.as_str(), union.name.as_str(), name) {
            ("Maybe", "Maybe", "Just") => Some(0),
            ("Result" | "", "Result", "Err") => Some(0),
            ("Result" | "", "Result", "Ok") => Some(1),
            _ => None,
        };
        if let Some(index) = builtin {
            return Some(vec![union.params.get(index)?.clone()]);
        }
        let (declaring, declaration) = self.declaration_of(uri, &union, TypeKind::Custom)?;
        let source = &self.file(declaring)?.source;
        let variant = variant_named(declaration, name, source)?;
        let parameters = type_parameters(declaration, "typeName", source);
        let values = parameters
            .into_iter()
            .zip(union.params.iter().cloned())
            .collect();
        let arguments = self.variant_arguments(declaring, variant)?;
        Some(
            arguments
                .iter()
                .map(|argument| substitute(argument, &values))
                .collect(),
        )
    }

    /// The types of the arguments of a variant, as its module writes them
    /// The type of the variant `constructor` as a value: the function of its
    /// arguments that gives its custom type, or that type itself where it
    /// takes none
    fn type_of_constructor(&self, uri: &str, constructor: &str) -> Option<Type> {
        let (qualifier, name) = match constructor.rsplit_once('.') {
            Some((qualifier, name)) => (Some(qualifier), name),
            None => (None, constructor),
        };
        let union = Type::Union(self.owner_of_variant(uri, qualifier, name)?);
        let arguments = self.constructor_arguments(uri, Some(&union), name)?;
        // Variables of its own, which those of another `Nothing` are not
        Some(instantiated(&folded(&arguments, &union)))
    }

    /// The custom type that has the variant `name`, written after
    /// `qualifier` where there is one, with a type variable for each of its
    /// parameters. Unqualified: one of the module's own, or one that an
    /// import exposes with its variants.
    fn owner_of_variant(
        &self,
        uri: &str,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<UnionType> {
        let modules = self.file(uri)?.type_modules()?;
        if let Some(qualifier) = qualifier {
            return modules
                .modules_named(qualifier)
                .into_iter()
                .find_map(|module| self.variant_type_in(module, name));
        }
        if let Some(union) = self.variant_type_in(modules.own_module(), name) {
            return Some(union);
        }
        let imported = modules.imports().iter().find_map(|import| {
            let union = self.variant_type_in(&import.module_name, name)?;
            let exposed = match &import.exposing {
                ExposingInfo::All => true,
                ExposingInfo::Explicit(names) => names.contains(&format!("{}(..)", union.name)),
            };
            exposed.then_some(union)
        });
        imported
            // Maybe's and Result's, which every module imports with their
            // variants
            .or_else(|| {
                ["Maybe", "Result"].into_iter().find_map(|module| {
                    self.variant_type_in(module, name)
                        .filter(|union| union.name == module)
                })
            })
            // The core's, where the sources of the packages are not there
            .or_else(|| match name {
                "Just" | "Nothing" => Some(core_union("Maybe", "Maybe", &["a"])),
                "Ok" | "Err" => Some(core_union("Result", "Result", &["error", "value"])),
                "True" | "False" => Some(core_union("Basics", "Bool", &[])),
                _ => None,
            })
    }

    /// The custom type that the module `module` declares with the variant
    /// `variant`
    fn variant_type_in(&self, module: &str, variant: &str) -> Option<UnionType> {
        let file = self.file(self.file_of_module(module)?)?;
        if !file.may_declare_variant(variant) {
            return None;
        }
        let variants = file
            .variants
            .get_or_init(|| declared_variants(module, file));
        variants.get(variant).cloned()
    }

    fn variant_arguments(&self, uri: &str, variant: Node) -> Option<Vec<Type>> {
        let mut cursor = variant.walk();
        let parts: Vec<Node> = variant
            .children_by_field_name("part", &mut cursor)
            .collect();
        parts
            .into_iter()
            .map(|part| self.parse_type(uri, part))
            .collect()
    }

    /// The type of `field` in a record of type `record`, through the record
    /// aliases that it names
    fn field_type(&self, uri: &str, record: &Type, field: &str) -> Option<Type> {
        match &*self.record_of(uri, record)? {
            Type::Record(record) => record.fields.get(field).cloned(),
            _ => None,
        }
    }

    /// The record that the type `ty` is, through the aliases that name it
    fn record_of(&self, uri: &str, ty: &Type) -> Option<Arc<Type>> {
        let mut ty = Arc::new(ty.clone());
        for _ in 0..ALIAS_DEPTH {
            match &*ty {
                Type::Record(_) => return Some(ty),
                Type::Union(alias) => ty = self.alias_body(uri, alias)?,
                _ => return None,
            }
        }
        None
    }

    /// The type that the alias `alias` stands for, with its arguments in
    /// place of its type variables. The body that its declaration writes is
    /// read once: an alias of translations can have thousands of fields,
    /// and each of their uses asks for it.
    fn alias_body(&self, uri: &str, alias: &UnionType) -> Option<Arc<Type>> {
        let (declaring, declaration) = self.declaration_of(uri, alias, TypeKind::Alias)?;
        let known = lock(&self.aliases)
            .get(declaring)
            .and_then(|declared| declared.get(&declaration.id()))
            .cloned();
        let declared = match known {
            Some(declared) => declared,
            None => {
                let body = self.parse_type(
                    declaring,
                    declaration.child_by_field_name("typeExpression")?,
                )?;
                let source = &self.file(declaring)?.source;
                let declared = Arc::new(DeclaredAlias {
                    body: Arc::new(body),
                    parameters: type_parameters(declaration, "typeVariable", source),
                });
                lock(&self.aliases)
                    .entry(declaring.to_string())
                    .or_default()
                    .insert(declaration.id(), declared.clone());
                declared
            }
        };
        if declared.parameters.is_empty() {
            return Some(declared.body.clone());
        }
        let values = declared
            .parameters
            .iter()
            .cloned()
            .zip(alias.params.iter().cloned())
            .collect();
        Some(Arc::new(substitute(&declared.body, &values)))
    }

    /// The file and the declaration of the type that `ty` names
    fn declaration_of(
        &self,
        uri: &str,
        ty: &UnionType,
        kind: TypeKind,
    ) -> Option<(&str, Node<'_>)> {
        let module = self.module_of_type(uri, &ty.module, &ty.name, kind)?;
        self.declared_in(&module, &ty.name, kind)
    }

    /// The type that the annotation `annotation` gives
    fn annotated_type(&self, uri: &str, annotation: Node) -> Option<Type> {
        self.parse_type(uri, annotation.child_by_field_name("typeExpression")?)
    }

    /// The type that `node` writes in the file at `uri`, with the module of
    /// each type it names where the project tells it
    fn parse_type(&self, uri: &str, node: Node) -> Option<Type> {
        let file = self.file(uri)?;
        let scope = InferenceScope::new(
            &file.source,
            uri.to_string(),
            file.symbol_links()?,
            file.type_modules()?,
        );
        let ty = scope.parse_type_node(node);
        Some(rewrite(&ty, &mut |ty| match ty {
            Type::Union(union) if union.module.is_empty() => {
                let module = [TypeKind::Alias, TypeKind::Custom]
                    .into_iter()
                    .find_map(|kind| self.module_of_type(uri, "", &union.name, kind))?;
                Some(Type::Union(UnionType {
                    module,
                    ..union.clone()
                }))
            }
            _ => None,
        }))
    }

    /// The type of the parameter `index` of a lambda, where the lambda,
    /// first, is given to a function of the core that calls it with the
    /// elements of the collection given last: `List.map (\size -> …) sizes`,
    /// or `sizes |> List.map (\size -> …)`
    fn type_of_lambda_parameter(
        &self,
        uri: &str,
        lambda: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        let asked = self.expected_type_within(uri, lambda, source, steps);
        match asked.map(|asked| unfold(&asked).0) {
            Some(params) if params.len() > index && !matches!(params[index], Type::Var(_)) => {
                params.into_iter().nth(index)
            }
            _ => None,
        }
    }
}

/// The type of `function` given arguments of the types `given`, None for
/// one whose type is not known: what it returns, or a function of the
/// arguments it still takes, with the type variables that the arguments give
fn apply(function: &Type, given: &[Option<Type>]) -> Option<Type> {
    let (params, ret) = unfold(function);
    if given.len() > params.len() {
        return None;
    }
    let mut values = HashMap::new();
    for (param, argument) in params.iter().zip(given) {
        if let Some(argument) = argument {
            bind(param, argument, &mut values);
        }
    }
    Some(resolved(&folded(&params[given.len()..], &ret), &values))
}

/// The parameters of a function, its curried results' included, and what it
/// returns in the end: none and the type itself for another type
fn unfold(ty: &Type) -> (Vec<Type>, Type) {
    let mut params = Vec::new();
    let mut ret = ty;
    while let Type::Function(function) = ret {
        params.extend(function.params.iter().cloned());
        ret = &function.ret;
    }
    (params, ret.clone())
}

/// The function of `params` that returns `ret`, or `ret` itself without any
fn folded(params: &[Type], ret: &Type) -> Type {
    if params.is_empty() {
        ret.clone()
    } else {
        Type::function(params.to_vec(), ret.clone())
    }
}

/// The types that the type variables of `pattern` and `given` take where
/// one stands for the other, added to `values`. A variable that has a type
/// already has it meet the other side.
fn bind(pattern: &Type, given: &Type, values: &mut HashMap<String, Type>) {
    // A variable of either side takes the type of the other, or the type
    // that it already has meets it: `[]` and a list of sizes tell together
    // that a variable of `withDefault` is a list of sizes
    let pattern = &bound(pattern, values);
    let given = &bound(given, values);
    match (pattern, given) {
        (Type::Var(pattern), Type::Var(given)) if pattern.name == given.name => {}
        (Type::Var(variable), other) | (other, Type::Var(variable)) => {
            if !occurs(&variable.name, other, values) {
                values.insert(variable.name.clone(), other.clone());
            }
        }
        (Type::Union(pattern), Type::Union(given))
            if pattern.name == given.name
                && (pattern.module == given.module
                    || pattern.module.is_empty()
                    || given.module.is_empty())
                && pattern.params.len() == given.params.len() =>
        {
            for (pattern, given) in pattern.params.iter().zip(&given.params) {
                bind(pattern, given, values);
            }
        }
        (Type::Tuple(pattern), Type::Tuple(given)) if pattern.types.len() == given.types.len() => {
            for (pattern, given) in pattern.types.iter().zip(&given.types) {
                bind(pattern, given, values);
            }
        }
        (Type::Record(pattern), Type::Record(given)) => {
            for (name, pattern) in &pattern.fields {
                if let Some(given) = given.fields.get(name) {
                    bind(pattern, given, values);
                }
            }
        }
        (Type::Function(_), Type::Function(_)) => {
            let (pattern_params, pattern_ret) = unfold(pattern);
            let (given_params, given_ret) = unfold(given);
            let shared = pattern_params.len().min(given_params.len());
            for (pattern, given) in pattern_params.iter().zip(&given_params) {
                bind(pattern, given, values);
            }
            bind(
                &folded(&pattern_params[shared..], &pattern_ret),
                &folded(&given_params[shared..], &given_ret),
                values,
            );
        }
        _ => {}
    }
}

/// The field that the accessor `.field` reads
fn accessed_field<'s>(accessor: Node, source: &'s str) -> Option<&'s str> {
    let mut cursor = accessor.walk();
    let field = accessor
        .children(&mut cursor)
        .find(|child| child.kind() == "lower_case_identifier")?;
    Some(&source[field.byte_range()])
}

/// What parentheses around `expression` hold, or `expression` itself
fn unparenthesized(expression: Node) -> Node {
    let mut inner = expression;
    while inner.kind() == "parenthesized_expr" {
        match inner.named_child(0) {
            Some(held) => inner = held,
            None => break,
        }
    }
    inner
}

/// Whether a name is one of a value, rather than of a type or a module
fn starts_lowercase(name: &str) -> bool {
    name.starts_with(|c: char| c.is_lowercase())
}

/// The declaration of `name` at the top of the module whose tree is `root`
fn top_level<'a>(root: Node<'a>, name: &str, source: &str) -> Option<Node<'a>> {
    let mut cursor = root.walk();
    let declaration = root.children(&mut cursor).find(|declaration| {
        declaration.kind() == "value_declaration"
            && declared_name(*declaration, source) == Some(name)
    });
    declaration
}

/// The annotation right above a declaration
fn annotation_of(declaration: Node) -> Option<Node> {
    declaration
        .prev_named_sibling()
        .filter(|sibling| sibling.kind() == "type_annotation")
}

/// How an operator binds, and the type of the function it applies
struct Infix {
    precedence: u8,
    /// Whether `a op b op c` is `(a op b) op c`
    left: bool,
    function: Type,
}

/// The parameter of an annotated function whose type holds a record type
/// that the annotation writes
struct HeldRecord<'t> {
    /// The declaration of the function
    declaration: Node<'t>,
    index: usize,
    /// The parameter's type, as the annotation writes it
    annotated: Type,
    /// The fields of the record
    fields: Vec<&'t str>,
}

/// What the `infix` declaration of an operator says: how it binds, and the
/// name of the function it applies
pub(super) struct InfixDeclaration {
    precedence: u8,
    left: bool,
    function: String,
}

/// The operators that `file` declares with `infix`. Only a few modules of
/// packages do, and a file whose text has no such word is not parsed.
fn declared_infixes(file: &IndexedFile) -> HashMap<String, InfixDeclaration> {
    if !file.source.contains("infix ") {
        return HashMap::new();
    }
    let Some(tree) = file.tree() else {
        return HashMap::new();
    };
    let source = &file.source;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let declarations = root
        .children(&mut cursor)
        .filter(|declaration| declaration.kind() == "infix_declaration")
        .filter_map(|declaration| {
            let text = |field: &str| {
                declaration
                    .child_by_field_name(field)
                    .map(|node| &source[node.byte_range()])
            };
            let mut cursor = declaration.walk();
            let function = declaration
                .named_children(&mut cursor)
                .filter(|child| child.kind() == "value_expr")
                .last()?;
            let declared = InfixDeclaration {
                precedence: text("precedence")?.parse().ok()?,
                left: text("associativity")? == "left",
                function: source[function.byte_range()].to_string(),
            };
            Some((text("operator")?.to_string(), declared))
        })
        .collect();
    declarations
}

/// The custom type of each variant that `file`, the module `module`,
/// declares, with a type variable for each of its parameters
fn declared_variants(module: &str, file: &IndexedFile) -> HashMap<String, UnionType> {
    let mut variants = HashMap::new();
    let Some(tree) = file.tree() else {
        return variants;
    };
    let source = &file.source;
    let root = tree.root_node();
    let mut cursor = root.walk();
    for declaration in root
        .children(&mut cursor)
        .filter(|child| child.kind() == "type_declaration")
    {
        let Some(owner) = declaration.child_by_field_name("name") else {
            continue;
        };
        let union = UnionType {
            module: module.to_string(),
            name: source[owner.byte_range()].to_string(),
            params: type_parameters(declaration, "typeName", source)
                .into_iter()
                .map(Type::var)
                .collect(),
            alias: None,
        };
        let mut cursor = declaration.walk();
        for variant in declaration.children_by_field_name("unionVariant", &mut cursor) {
            if let Some(name) = variant.child_by_field_name("name") {
                variants.insert(source[name.byte_range()].to_string(), union.clone());
            }
        }
    }
    variants
}

/// The custom type `name` of the core's module `module`, which every module
/// imports
fn core_union(module: &str, name: &str, parameters: &[&str]) -> UnionType {
    UnionType {
        module: module.to_string(),
        name: name.to_string(),
        params: parameters
            .iter()
            .map(|parameter| Type::var(*parameter))
            .collect(),
        alias: None,
    }
}

/// The variant called `name` of a custom type's declaration
fn variant_named<'a>(declaration: Node<'a>, name: &str, source: &str) -> Option<Node<'a>> {
    let mut cursor = declaration.walk();
    let variant = declaration
        .children_by_field_name("unionVariant", &mut cursor)
        .find(|variant| {
            variant
                .child_by_field_name("name")
                .is_some_and(|variant_name| &source[variant_name.byte_range()] == name)
        });
    variant
}

/// The type variables that a declaration of a type takes
fn type_parameters(declaration: Node, field: &str, source: &str) -> Vec<String> {
    let mut cursor = declaration.walk();
    let parameters = declaration
        .children_by_field_name(field, &mut cursor)
        .map(|parameter| source[parameter.byte_range()].to_string())
        .collect();
    parameters
}

/// The element type of a list
fn list_element(ty: &Type) -> Option<Type> {
    match ty {
        Type::Union(list) if list.module == "List" && list.name == "List" => {
            list.params.first().cloned()
        }
        _ => None,
    }
}

/// `ty` with type variables of its own in place of each of its variables
fn instantiated(ty: &Type) -> Type {
    let mut fresh: HashMap<String, Type> = HashMap::new();
    rewrite(ty, &mut |ty| match ty {
        Type::Var(variable) => Some(
            fresh
                .entry(variable.name.clone())
                .or_insert_with(Type::fresh_var)
                .clone(),
        ),
        _ => None,
    })
}

/// Whether `ty` has a type variable, which a use may tell
fn has_variables(ty: &Type) -> bool {
    let mut found = false;
    rewrite(ty, &mut |ty| {
        found |= matches!(ty, Type::Var(_));
        None
    });
    found
}

/// `ty` with its type variables given the values that `values` names
fn substitute(ty: &Type, values: &HashMap<String, Type>) -> Type {
    rewrite(ty, &mut |ty| match ty {
        Type::Var(variable) => values.get(&variable.name).cloned(),
        _ => None,
    })
}

/// `ty` with its type variables given the types that `bind` found for them,
/// and those types theirs, which `bind` keeps from holding themselves
fn resolved(ty: &Type, values: &HashMap<String, Type>) -> Type {
    rewrite(ty, &mut |ty| match ty {
        Type::Var(variable) => values
            .get(&variable.name)
            .map(|value| resolved(value, values)),
        _ => None,
    })
}

/// The one type that `left` and `right` both are, once their type variables
/// take the types that make them the same
fn unified(left: &Type, right: &Type) -> Option<Type> {
    let mut values = HashMap::new();
    bind(left, right, &mut values);
    let left = resolved(left, &values);
    (left == resolved(right, &values)).then_some(left)
}

/// `ty`, or the type that the variable `ty` has in `values`
fn bound(ty: &Type, values: &HashMap<String, Type>) -> Type {
    let mut ty = ty.clone();
    while let Type::Var(variable) = &ty {
        match values.get(&variable.name) {
            Some(value) => ty = value.clone(),
            None => break,
        }
    }
    ty
}

/// Whether the variable `name` is in `ty`, with the types that `values`
/// gives its variables, which a variable may not take
fn occurs(name: &str, ty: &Type, values: &HashMap<String, Type>) -> bool {
    let mut found = false;
    rewrite(&resolved(ty, values), &mut |ty| {
        found |= matches!(ty, Type::Var(variable) if variable.name == name);
        None
    });
    found
}

/// `ty` with each of its parts, then itself, replaced where `replace` gives
/// a replacement
fn rewrite(ty: &Type, replace: &mut dyn FnMut(&Type) -> Option<Type>) -> Type {
    let rebuilt = match ty {
        Type::Union(union) => Type::Union(UnionType {
            params: rewrite_all(&union.params, replace),
            ..union.clone()
        }),
        Type::Function(function) => Type::Function(FunctionType {
            params: rewrite_all(&function.params, replace),
            ret: Box::new(rewrite(&function.ret, replace)),
            alias: function.alias.clone(),
        }),
        Type::Tuple(tuple) => Type::Tuple(TupleType {
            types: rewrite_all(&tuple.types, replace),
            alias: tuple.alias.clone(),
        }),
        Type::Record(record) => Type::Record(RecordType {
            fields: record
                .fields
                .iter()
                .map(|(name, ty)| (name.clone(), rewrite(ty, replace)))
                .collect(),
            ..record.clone()
        }),
        other => other.clone(),
    };
    replace(&rebuilt).unwrap_or(rebuilt)
}

fn rewrite_all(types: &[Type], replace: &mut dyn FnMut(&Type) -> Option<Type>) -> Vec<Type> {
    types.iter().map(|ty| rewrite(ty, replace)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPES: &str = "module Shapes exposing (..)\n\n\ntype alias Size =\n    { width : Float\n    , height : Float\n    }\n\n\ntype alias Box =\n    { size : Size\n    , width : Int\n    }\n";

    const USES: &str = r#"module Uses exposing (firsts, given)

import Shapes exposing (..)


type alias Pair a =
    { first : a
    , second : a
    }


type Wrapped a
    = Wrapped a
    | Empty


firsts : Pair Size -> Float
firsts pair =
    pair.first.width


wrapped : Wrapped Size -> Float
wrapped value =
    case value of
        Wrapped { height } ->
            height

        Empty ->
            0


heads : List Size -> Float
heads sizes =
    case sizes of
        { width } :: _ ->
            width

        [] ->
            0


pairs : ( Size, Box ) -> Int
pairs ( size, box ) =
    round size.height + box.width


unknown record =
    record.width


widest : { a | width : Float, height : Float } -> Float
widest record =
    record.width


wide : { a | width : Float } -> Float
wide record =
    record.width


boxed : Box -> Float
boxed box =
    (sizeOf box).height


sizeOf : Box -> Size
sizeOf box =
    box.size


measured size =
    size.width


loose record =
    record.width


given : Size -> Box -> Float
given value box =
    measured value + measured value + loose value + loose box + countdown 3 value + ping value


countdown n record =
    if n == 0 then
        record.height

    else
        countdown (n - 1) record + countdown (n - 2) record


ping record =
    record.width + pong record


pong record =
    record.height + ping record
"#;

    fn checker() -> TypeChecker {
        let mut checker = TypeChecker::new();
        checker.index_file("file:///Shapes.elm", SHAPES);
        checker.index_file("file:///Uses.elm", USES);
        checker
    }

    /// The alias of the field written at the end of `written` in Uses
    fn alias_of(checker: &TypeChecker, written: &str) -> Option<(String, String)> {
        let uri = "file:///Uses.elm";
        let at = USES.find(written).unwrap() + written.len() - 1;
        let tree = checker.get_tree(uri).unwrap();
        let name = tree.root_node().descendant_for_byte_range(at, at).unwrap();
        // A record pattern's field is its lower pattern, as references give it
        let node = name
            .parent()
            .filter(|parent| parent.kind() == "lower_pattern")
            .unwrap_or(name);
        let definition = checker.find_field_definition(uri, node, USES)?;
        Some((definition.module_name, definition.type_alias_name?))
    }

    fn size(alias: &str) -> Option<(String, String)> {
        Some(("Shapes".to_string(), alias.to_string()))
    }

    #[test]
    fn test_a_field_is_told_through_type_variables_and_patterns() {
        let checker = checker();
        let cases = [
            ("pair.first.width", size("Size"), "an alias's type variable"),
            (
                "Wrapped { height",
                size("Size"),
                "a variant's type variable",
            ),
            ("{ width", size("Size"), "the head of a list"),
            ("size.height", size("Size"), "a part of a tuple"),
            ("box.width", size("Box"), "the other alias with that field"),
            (
                "unknown record =\n    record.width",
                None,
                "a record that nothing types",
            ),
            (
                "{ a | width",
                size("Size"),
                "the one alias with all the fields",
            ),
            (
                "widest record =\n    record.width",
                size("Size"),
                "a use of that record",
            ),
            (
                "wide record =\n    record.width",
                None,
                "both aliases have the field",
            ),
            (
                "(sizeOf box).height",
                size("Size"),
                "what a function returns",
            ),
            (
                "measured size =\n    size.width",
                size("Size"),
                "what each call gives",
            ),
            (
                "loose record =\n    record.width",
                None,
                "calls that give two types",
            ),
            (
                "        record.height",
                size("Size"),
                "a function that calls itself",
            ),
            (
                "ping record =\n    record.width",
                None,
                "functions that call each other",
            ),
            (
                "pong record =\n    record.height",
                None,
                "functions that call each other",
            ),
        ];
        for (written, alias, what) in cases {
            assert_eq!(alias_of(&checker, written), alias, "{what}");
        }
    }

    /// Modules of packages, as their sources declare them
    const PACKAGES: [(&str, &str); 5] = [
        (
            "Basics",
            "module Basics exposing ((++), (==), (|>), apR, append, eq)\n\n\ninfix left  0 (|>) = apR\ninfix non   4 (==) = eq\ninfix right 5 (++) = append\n\n\napR : a -> (a -> b) -> b\napR x f =\n    f x\n\n\neq : a -> a -> Bool\neq a b =\n    True\n\n\nappend : appendable -> appendable -> appendable\nappend a b =\n    a\n",
        ),
        (
            "Maybe",
            "module Maybe exposing (Maybe(..), andThen, map, map2, withDefault)\n\n\ntype Maybe a\n    = Just a\n    | Nothing\n\n\nmap : (a -> b) -> Maybe a -> Maybe b\nmap f maybe =\n    Nothing\n\n\nmap2 : (a -> b -> value) -> Maybe a -> Maybe b -> Maybe value\nmap2 f a b =\n    Nothing\n\n\nandThen : (a -> Maybe b) -> Maybe a -> Maybe b\nandThen f maybe =\n    Nothing\n\n\nwithDefault : a -> Maybe a -> a\nwithDefault default maybe =\n    default\n",
        ),
        (
            "Shelf",
            "module Shelf exposing (Shelf, Slot(..), empty, first, map, nth)\n\n\ntype Shelf a\n    = Shelf (List a)\n\n\ntype Slot a\n    = Filled a\n    | Free\n\n\nempty : Shelf a\nempty =\n    Shelf []\n\n\nfirst : Shelf a -> Maybe a\nfirst shelf =\n    Nothing\n\n\nnth : Int -> Shelf a -> Maybe a\nnth index shelf =\n    Nothing\n\n\nmap : (a -> b) -> Shelf a -> Shelf b\nmap f shelf =\n    shelf\n",
        ),
        (
            "Tuple",
            "module Tuple exposing (pair)\n\n\npair : a -> b -> ( a, b )\npair a b =\n    ( a, b )\n",
        ),
        (
            "List",
            "module List exposing ((::), cons)\n\n\ninfix right 5 (::) = cons\n\n\ncons : a -> List a -> List a\ncons x xs =\n    xs\n",
        ),
    ];

    /// The fake packages, written to a directory of the test `test`, which
    /// the test removes
    fn packages(test: &str) -> (std::path::PathBuf, HashMap<String, std::path::PathBuf>) {
        let directory = std::env::temp_dir().join(format!("elm-lsp-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let modules = PACKAGES
            .iter()
            .map(|(module, source)| {
                let path = directory.join(format!("{module}.elm"));
                std::fs::write(&path, source).unwrap();
                (module.to_string(), path)
            })
            .collect();
        (directory, modules)
    }

    const PIPES: &str = r#"module Pipes exposing (..)

import Shapes exposing (..)
import Shelf exposing (Shelf, Slot(..))


heights : Shelf Size -> Maybe Float
heights sizes =
    sizes |> Shelf.first |> Maybe.map .height


wider : Shelf Size -> Maybe Size
wider sizes =
    Shelf.nth 0 sizes |> Maybe.andThen (\s -> if s.width > 1 then Just s else Nothing)


fallback : Size -> Shelf Size -> Float
fallback default sizes =
    (Shelf.first sizes |> Maybe.withDefault default).width


emptied : Maybe (Shelf Size) -> Maybe Float
emptied shelf =
    Maybe.withDefault Shelf.empty shelf |> Shelf.first |> Maybe.map (\first -> first.height)


inner : Shelf Box -> Shelf Float
inner boxes =
    boxes |> Shelf.map (.size >> .width)


boxed : Box -> Int
boxed box =
    box |> (\b -> b.width)


widths : Shelf Box -> Maybe Float
widths boxes =
    Shelf.map .size boxes |> Shelf.first |> Maybe.map (\s -> s.height)


noted : Shelf Size -> Shelf Float
noted sizes =
    let
        rows =
            Shelf.map (\one -> { measured = one, index = 0 }) sizes

        note row =
            row.measured.width
    in
    Shelf.map note rows


built : Shelf Float -> Shelf Float
built widths =
    let
        make width =
            { width = width, height = 1 }

        doubled made =
            made.height * 2
    in
    Shelf.map make widths |> Shelf.map doubled


type alias Labelled =
    { label : String
    , width : Float
    }


type alias Tag =
    { label : String
    , width : Float
    }


placed : Shelf Labelled -> Shelf Labelled
placed shelf =
    Shelf.map (\_ -> { label = "", width = 1 }) shelf


slotted : Size -> Float
slotted size =
    case Shelf.Filled size of
        Shelf.Filled filled ->
            filled.height

        Shelf.Free ->
            0


grown : Size -> Size
grown size =
    { size | height = size.height + 1 }


firstOf : Maybe (Shelf Size) -> Float
firstOf shelves =
    let
        lookUp =
            Shelf.map grown >> Shelf.first
    in
    case shelves |> Maybe.andThen lookUp of
        Just looked ->
            looked.height

        Nothing ->
            0


paired2 : Maybe Size -> Maybe Box -> Float
paired2 maybeSize maybeBox =
    case Maybe.map2 Tuple.pair maybeSize maybeBox of
        Just ( sized, _ ) ->
            sized.width

        Nothing ->
            0


optional : Size -> Bool -> Float
optional size wanted =
    let
        measure maybeSize =
            case maybeSize of
                Just measured2 ->
                    measured2.width

                Nothing ->
                    0
    in
    if wanted then
        measure (Just size)

    else
        measure Nothing


kept2 : Shelf Size -> Float
kept2 shelf =
    let
        wrapped size =
            if size.width > 0 then
                Nothing

            else
                Just { size = size, extra = [] }
    in
    case Shelf.first shelf |> Maybe.andThen wrapped of
        Just entry ->
            entry.size.height

        Nothing ->
            0


appended : Shelf Size -> Float
appended shelf =
    case (unknownShelf ++ shelf) |> Shelf.first of
        Just joinedSize ->
            joinedSize.width

        Nothing ->
            0


fromNowhere : Float
fromNowhere =
    case unknownShelf |> Shelf.map grown |> Shelf.first of
        Just grownSize ->
            grownSize.height

        Nothing ->
            0


type alias Shelves =
    { upper : Maybe { size : Size, label : String }
    , lower : Maybe { size : Size, label : String }
    }


shelved : Shelves -> Maybe Float
shelved shelves =
    let
        heightOf row =
            row.size.height
    in
    case Maybe.map heightOf shelves.upper of
        Just _ ->
            Maybe.map heightOf shelves.lower

        Nothing ->
            Nothing


held : Size -> Float
held size =
    case Filled size of
        Filled kept ->
            kept.width

        Free ->
            0


type alias Table a =
    { columns : List (Column a)
    , rows : List a
    }


table : Table a -> Float
table given =
    0


tabled : List Box -> Float
tabled boxes =
    table { columns = [ { header = "Inner", view = \framed -> framed.size.width } ], rows = boxes }


type alias Column a =
    { header : String
    , view : a -> Float
    }


columns : List (Column Size)
columns =
    [ { header = "Width", view = \measured -> measured.width } ]


marked : Size -> Float
marked size =
    let
        wide =
            { size | height = 2 }
    in
    wide.width


taller : Shelf Size -> Maybe Float
taller sizes =
    let
        lifted record =
            record.height + 1
    in
    Shelf.first sizes |> Maybe.map lifted


paired : Size -> Box -> Float
paired size box =
    case ( Just size, box ) of
        ( Just found, other ) ->
            found.height + toFloat other.width

        _ ->
            0


chosen : Bool -> Size -> Size -> Float
chosen wide narrow broad =
    (if wide then
        broad

     else
        narrow
    ).height


picked : Size -> Box -> Float
picked size box =
    let
        ( first, _ ) =
            case box.width of
                0 ->
                    ( size, box )

                _ ->
                    ( size, box )
    in
    first.width
"#;

    /// A module that names two modules with one qualifier, as Elm lets it
    const ALIASED: &str = r#"module Aliased exposing (..)

import Shapes exposing (Size)
import Shelf as Maybe


tallest : Maybe.Shelf Size -> Size -> Float
tallest sizes default =
    (Maybe.first sizes |> Maybe.withDefault default).height
"#;

    #[test]
    fn test_the_variants_of_the_core_have_their_types_without_its_sources() {
        let source = "module Flags exposing (..)\n\n\nflags =\n    [ False, True ]\n";
        let mut checker = TypeChecker::new();
        checker.index_file("file:///Flags.elm", source);
        let owner = |variant: &str| {
            checker
                .owner_of_variant("file:///Flags.elm", None, variant)
                .map(|union| format!("{}.{} {}", union.module, union.name, union.params.len()))
        };
        assert_eq!(owner("False"), Some("Basics.Bool 0".to_string()));
        assert_eq!(owner("True"), Some("Basics.Bool 0".to_string()));
        assert_eq!(owner("Nothing"), Some("Maybe.Maybe 1".to_string()));
        assert_eq!(owner("Err"), Some("Result.Result 2".to_string()));
    }

    #[test]
    fn test_a_record_within_what_a_function_gives_is_of_the_type_its_place_asks() {
        const LOG: &str = r#"module Log exposing (..)


type alias Entry =
    { kind : String
    , at : Int
    }


type alias Note =
    { kind : String
    , at : Int
    }


type alias Journal =
    { kind : Int
    , entries : List Entry
    }


logged : String -> Journal -> Journal
logged kind journal =
    { journal | entries = { kind = kind, at = 0 } :: journal.entries }


started : String -> Journal
started kind =
    if String.isEmpty kind then
        ({ kind = 0, entries = [] })

    else
        { kind = 1, entries = [ { kind = kind, at = 1 } ] }


appended : String -> Journal -> List Entry
appended kind journal =
    journal.entries ++ [ { kind = kind, at = 2 } ]


noted : String -> List Entry
noted kind =
    let
        make at =
            { kind = kind, at = at }
    in
    [ make 3 ]
"#;
        let (directory, modules) = packages("results");
        let mut checker = TypeChecker::new();
        checker.index_file("file:///Log.elm", LOG);
        checker.know_packages(&modules);
        let alias_of = |written: &str| {
            let at = LOG.find(written).unwrap() + 2;
            let tree = checker.get_tree("file:///Log.elm").unwrap();
            let name = tree.root_node().descendant_for_byte_range(at, at).unwrap();
            checker
                .find_field_definition("file:///Log.elm", name, LOG)
                .and_then(|definition| definition.type_alias_name)
        };
        let journal = Some("Journal".to_string());
        assert_eq!(alias_of("{ kind = 0"), journal, "what a branch gives");
        assert_eq!(
            alias_of("{ kind = 1"),
            journal,
            "what the last branch gives"
        );
        let entry = Some("Entry".to_string());
        assert_eq!(
            alias_of("{ kind = kind, at = 0"),
            entry,
            "a record within an update that the function gives, that `::` puts before entries"
        );
        assert_ne!(
            alias_of("{ kind = kind, at = 1"),
            journal,
            "a record within a record that the function gives"
        );
        assert_eq!(
            alias_of("{ kind = kind, at = 2"),
            entry,
            "a record in a list that `++` puts after entries"
        );
        assert_eq!(
            alias_of("{ kind = kind, at = at"),
            entry,
            "a record that a function without an annotation gives where its uses ask for an entry"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn test_an_extensible_record_is_the_alias_that_the_uses_of_its_function_give() {
        const PEOPLE: &str = "module People exposing (..)\n\n\ntype alias Person =\n    { name : String\n    , role : Int\n    , age : Int\n    }\n\n\ntype alias Guest =\n    { name : String\n    , role : Int\n    }\n";
        const ROLES: &str = r#"module Roles exposing (describe, isAdmin, isElder, isOwner, roleOf)

import People exposing (Person)


isAdmin : { a | name : String, role : Int } -> Maybe Int
isAdmin someone =
    if someone.role == 1 then
        Just 1

    else
        Nothing


isOwner : { a | name : String, role : Int } -> Bool
isOwner anyone =
    anyone.role == 2


describe someone =
    someone.name


isSenior : { a | name : String, role : Int } -> Bool
isSenior senior =
    senior.role > 3


isElder : { a | name : String, role : Int, age : Int } -> Bool
isElder elder =
    elder.age > 70 && isSenior elder


isSeniorPerson : Person -> Bool
isSeniorPerson person =
    isSenior person


roleOf : Maybe { a | name : String, role : Int } -> Int
roleOf maybeSomeone =
    case maybeSomeone of
        Just found ->
            found.role

        Nothing ->
            0
"#;
        const ADMIN: &str = r#"module Admin exposing (..)

import People exposing (Guest, Person)
import Roles as R exposing (isOwner)


checked : Person -> Bool
checked person =
    R.isAdmin person


owned : Person -> Guest -> Bool
owned person guest =
    isOwner person && isOwner guest


described : Person -> String
described person =
    R.describe person


roled : Person -> Int
roled person =
    R.roleOf (Just person)


elder : Person -> Bool
elder person =
    R.isElder person
"#;
        let mut checker = TypeChecker::new();
        let files = [
            ("file:///People.elm", PEOPLE),
            ("file:///Roles.elm", ROLES),
            ("file:///Admin.elm", ADMIN),
        ];
        for (uri, source) in files {
            checker.index_file(uri, source);
        }
        let alias_of = |written: &str| {
            let at = ROLES.find(written).unwrap() + written.len() - 1;
            let tree = checker.get_tree("file:///Roles.elm").unwrap();
            let name = tree.root_node().descendant_for_byte_range(at, at).unwrap();
            let definition = checker.find_field_definition("file:///Roles.elm", name, ROLES)?;
            definition.type_alias_name
        };
        let person = Some("Person".to_string());
        assert_eq!(
            alias_of("a | name : String, role"),
            person,
            "in the annotation"
        );
        assert_eq!(alias_of("someone.role"), person, "in the body");
        assert_eq!(
            alias_of("anyone.role"),
            None,
            "a function that uses give records of two aliases"
        );
        assert_eq!(
            alias_of("someone.name"),
            person,
            "a function without an annotation that another module calls"
        );
        assert_eq!(
            alias_of("Maybe { a | name : String, role"),
            person,
            "a record within the type of a parameter, in the annotation"
        );
        assert_eq!(alias_of("found.role"), person, "and in the body");
        assert_eq!(
            alias_of("senior.role"),
            person,
            "a record that only one alias fits, given by a use, is that alias"
        );
    }

    #[test]
    fn test_a_field_is_told_through_the_annotations_of_packages_and_pipelines() {
        let (directory, modules) = packages("packages");
        let mut checker = TypeChecker::new();
        checker.index_file("file:///Shapes.elm", SHAPES);
        let files = [
            ("file:///Pipes.elm", PIPES),
            ("file:///Aliased.elm", ALIASED),
        ];
        for (uri, source) in files {
            checker.index_file(uri, source);
        }
        checker.know_packages(&modules);
        let alias_of = |written: &str| {
            let (uri, source) = files
                .into_iter()
                .find(|(_, source)| source.contains(written))
                .unwrap();
            let at = source.find(written).unwrap() + written.len() - 1;
            let tree = checker.get_tree(uri).unwrap();
            let name = tree.root_node().descendant_for_byte_range(at, at).unwrap();
            let definition = checker.find_field_definition(uri, name, source)?;
            Some((definition.module_name, definition.type_alias_name?))
        };
        let cases = [
            (
                "Maybe.map .height",
                size("Size"),
                "an accessor that a pipeline gives a value",
            ),
            (
                "(\\s -> if s.width",
                size("Size"),
                "a lambda that a package's function is given",
            ),
            (
                "withDefault default).width",
                size("Size"),
                "what a package's function gives",
            ),
            ("(.size", size("Box"), "the first function of a composition"),
            (
                ".size >> .width",
                size("Size"),
                "a later function of a composition",
            ),
            (
                "(\\b -> b.width",
                size("Box"),
                "a lambda that a pipeline gives a value",
            ),
            ("wide.width", size("Size"), "an update of a record"),
            (
                "record.height",
                size("Size"),
                "a function of a let that a package's function is given",
            ),
            (
                "found.height",
                size("Size"),
                "a part of a tuple that a case takes apart",
            ),
            ("other.width", size("Box"), "another part of that tuple"),
            ("    ).height", size("Size"), "what an if gives"),
            (
                "first.width",
                size("Size"),
                "a part of a tuple that the branches of a case give",
            ),
            (
                "-> s.height",
                size("Size"),
                "what an accessor that a call is given reads",
            ),
            (
                "row.measured.width",
                size("Size"),
                "a record written out that a function of a let is given",
            ),
            (
                "default).height",
                size("Size"),
                "a module that a qualifier names among two",
            ),
            (
                "{ label = \"\", width",
                Some(("Pipes".to_string(), "Labelled".to_string())),
                "a record written out, of the alias that its place asks among two of its fields",
            ),
            (
                "framed.size",
                size("Box"),
                "a lambda of a record whose other fields tell its type",
            ),
            (
                "-> first.height",
                size("Size"),
                "a value of a package's type that a value without one gives way to",
            ),
            (
                "filled.height",
                size("Size"),
                "a variant of a package's type that a value is given",
            ),
            (
                "kept.width",
                size("Size"),
                "a variant that an import exposes, that a value is given",
            ),
            (
                "looked.height",
                size("Size"),
                "what a composition that a let holds gives",
            ),
            (
                "sized.width",
                size("Size"),
                "the type variables of a function given to another",
            ),
            (
                "measured2.width",
                size("Size"),
                "a parameter that `Nothing` and `Just` give",
            ),
            (
                "entry.size.height",
                size("Size"),
                "a branch `Nothing` before one that gives a record",
            ),
            (
                "joinedSize.width",
                size("Size"),
                "an operator that a known operand gives its type",
            ),
            (
                "grownSize.height",
                size("Size"),
                "a pipeline whose first value is not known",
            ),
            (
                "row.size.height",
                size("Size"),
                "a function of a let that two records written out are given",
            ),
            (
                "made.height",
                size("Size"),
                "the record that a function of a let without annotation gives",
            ),
            (
                "-> measured.width",
                size("Size"),
                "a lambda of a record that an annotation tells",
            ),
        ];
        let found: Vec<_> = cases
            .iter()
            .map(|(written, _, _)| alias_of(written))
            .collect();
        std::fs::remove_dir_all(&directory).unwrap();
        for ((_, alias, what), found) in cases.iter().zip(found) {
            assert_eq!(&found, alias, "{what}");
        }
    }
}
