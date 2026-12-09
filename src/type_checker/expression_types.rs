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

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

use super::{FieldDefinition, TypeChecker, TypeKind};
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
    /// The parameters of functions without annotations whose calls are
    /// being read, the function's file, where it starts and which parameter
    static READING_CALLS: RefCell<HashSet<(String, usize, usize)>> = RefCell::new(HashSet::new());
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
        let steps = steps.checked_sub(1)?;
        match expression.kind() {
            "parenthesized_expr" => {
                self.type_of_expression_within(uri, expression.named_child(0)?, source, steps)
            }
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
                    _ => None,
                }
            }
            // A function given all its arguments gives what its annotation
            // returns, and given fewer, a function of the others
            "function_call_expr" => {
                let target = expression.child_by_field_name("target")?;
                let Type::Function(function) =
                    self.type_of_expression_within(uri, target, source, steps)?
                else {
                    return None;
                };
                let mut cursor = expression.walk();
                let given = expression
                    .children_by_field_name("arg", &mut cursor)
                    .count();
                match given.cmp(&function.params.len()) {
                    std::cmp::Ordering::Equal => Some(*function.ret),
                    std::cmp::Ordering::Less => Some(Type::function(
                        function.params[given..].to_vec(),
                        *function.ret,
                    )),
                    std::cmp::Ordering::Greater => None,
                }
            }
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
                    Type::Record(record)
                        if record.base_type.is_some() && record.fields.contains_key(field) =>
                    {
                        let fields: Vec<String> = record.fields.keys().cloned().collect();
                        Some(self.field_of_extensible(&fields, field))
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
            match body {
                Type::Record(record) if record.fields.contains_key(field) => {
                    let module =
                        self.module_of_type(uri, &named.module, &named.name, TypeKind::Alias)?;
                    return Some(self.find_field_in_type_alias(&module, &named.name, field));
                }
                Type::Record(record) => return record.base_type.is_none().then_some(None),
                Type::Union(_) => current = body,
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
        if let Some(annotation) = annotation_of(declaration) {
            return self.annotated_type(uri, annotation);
        }
        let left = declaration.child_by_field_name("functionDeclarationLeft")?;
        if !parameters(left).is_empty() {
            return None;
        }
        let body = declaration.child_by_field_name("body")?;
        self.type_of_expression_within(uri, body, source, steps)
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
        let file = self.files.get(uri)?;
        let module = match qualifier {
            Some(qualifier) => file.type_modules()?.module_of(Some(qualifier), ""),
            None => {
                module_header::imports(file.tree()?, &file.source)
                    .into_iter()
                    // An import that exposes everything may or may not hold it
                    .find(|import| {
                        matches!(import.exposing, ExposingInfo::Explicit(_))
                            && import.exposing.exposes_value(name)
                    })?
                    .module_name
            }
        };
        let declaring = self.file_of_module(&module)?;
        let declaring_file = self.files.get(declaring)?;
        let root = declaring_file.tree()?.root_node();
        let declaration = top_level(root, name, &declaring_file.source)?;
        self.type_of_declared_value(declaring, declaration, &declaring_file.source, steps)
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
                match annotation_of(declaration) {
                    Some(annotation) => match self.annotated_type(uri, annotation)? {
                        Type::Function(function) => function.params.get(index).cloned(),
                        _ => None,
                    },
                    None => self.type_from_calls(uri, declaration, index, source, steps),
                }
            }
            "value_declaration" => {
                let body = binder.child_by_field_name("body")?;
                self.type_of_expression_within(uri, body, source, steps)
            }
            _ => None,
        };
        self.type_in_pattern(uri, root, bound, wanted, source)
    }

    /// The type of the parameter `index` of a function without an
    /// annotation, from the calls that give it: where the function is one of
    /// the module's own, which the module does not expose, and is only ever
    /// called, each time with an argument of the same type that the project
    /// declares. Elm gives such a function a type of its own at each call,
    /// so that one call of another type tells nothing about the others.
    fn type_from_calls(
        &self,
        uri: &str,
        declaration: Node,
        index: usize,
        source: &str,
        steps: usize,
    ) -> Option<Type> {
        if declaration.parent()?.kind() != "file" {
            return None;
        }
        // Functions that call each other would be followed round and round
        let parameter = (uri.to_string(), declaration.start_byte(), index);
        if !READING_CALLS.with(|reading| reading.borrow_mut().insert(parameter.clone())) {
            return None;
        }
        let found = self.type_given_by_calls(uri, declaration, index, source, steps);
        READING_CALLS.with(|reading| reading.borrow_mut().remove(&parameter));
        found.map(Type::Union)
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
    ) -> Option<UnionType> {
        let name = declared_name(declaration, source)?;
        let tree = self.files.get(uri)?.tree()?;
        if module_header::exposing(tree, source).exposes_value(name) {
            return None;
        }
        // Within its own body the function has one type, which a call there
        // gives as well as it is given
        let within = declaration.byte_range();
        let mut found: Option<UnionType> = None;
        for function in pattern_scope::variable_uses(tree.root_node(), name, source) {
            if within.contains(&function.start_byte()) {
                continue;
            }
            let call = function
                .parent()
                .filter(|call| call.kind() == "function_call_expr")
                .filter(|call| call.child_by_field_name("target") == Some(function))?;
            let mut cursor = call.walk();
            let argument = call.children_by_field_name("arg", &mut cursor).nth(index)?;
            let Type::Union(given) =
                self.type_of_expression_within(uri, argument, source, steps)?
            else {
                return None;
            };
            let same = |earlier: &UnionType| {
                (&earlier.module, &earlier.name, &earlier.params)
                    == (&given.module, &given.name, &given.params)
            };
            match &found {
                Some(earlier) if !same(earlier) => return None,
                Some(_) => {}
                None => found = Some(given),
            }
        }
        found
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
            // Not known: the one custom type of the project with such a variant
            _ => match self.variant_owners(name).as_slice() {
                [(module, owner)] => UnionType {
                    module: module.clone(),
                    name: owner.clone(),
                    params: Vec::new(),
                    alias: None,
                },
                _ => return None,
            },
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
        let source = &self.files.get(declaring)?.source;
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
        let mut record = record.clone();
        for _ in 0..ALIAS_DEPTH {
            match record {
                Type::Record(fields) => return fields.fields.get(field).cloned(),
                Type::Union(alias) => record = self.alias_body(uri, &alias)?,
                _ => return None,
            }
        }
        None
    }

    /// The type that the alias `alias` stands for, with its arguments in
    /// place of its type variables
    fn alias_body(&self, uri: &str, alias: &UnionType) -> Option<Type> {
        let (declaring, declaration) = self.declaration_of(uri, alias, TypeKind::Alias)?;
        let body = self.parse_type(
            declaring,
            declaration.child_by_field_name("typeExpression")?,
        )?;
        let source = &self.files.get(declaring)?.source;
        let parameters = type_parameters(declaration, "typeVariable", source);
        let values = parameters
            .into_iter()
            .zip(alias.params.iter().cloned())
            .collect();
        Some(substitute(&body, &values))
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
        let file = self.files.get(uri)?;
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
        let mut argument = lambda;
        while argument.parent()?.kind() == "parenthesized_expr" {
            argument = argument.parent()?;
        }
        let call = argument
            .parent()
            .filter(|parent| parent.kind() == "function_call_expr")?;
        let mut cursor = call.walk();
        let arguments: Vec<Node> = call.children_by_field_name("arg", &mut cursor).collect();
        if arguments.first()?.id() != argument.id() {
            return None;
        }
        let function = &source[call.child_by_field_name("target")?.byte_range()];
        let (qualifier, name) = function.rsplit_once('.')?;
        let (arity, first_element) = element_function(name)?;
        let collection = if arguments.len() == arity {
            *arguments.last()?
        } else if arguments.len() + 1 == arity {
            piped_into(call, source)?
        } else {
            return None;
        };
        let Type::Union(collection) =
            self.type_of_expression_within(uri, collection, source, steps)?
        else {
            return None;
        };
        let module = self
            .files
            .get(uri)?
            .type_modules()?
            .module_of(Some(qualifier), "");
        if module != collection.module {
            return None;
        }
        let elements = collection_elements(&collection)?;
        elements.get(index.checked_sub(first_element)?).cloned()
    }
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

/// A function of the core that takes a function first and a collection last,
/// with the number of arguments it takes and the parameter of that function
/// that gets the first element: `indexedMap` gives the index first
fn element_function(name: &str) -> Option<(usize, usize)> {
    match name {
        "map" | "filter" | "filterMap" | "concatMap" | "any" | "all" | "partition" | "sortBy"
        | "andThen" => Some((2, 0)),
        "indexedMap" => Some((2, 1)),
        "foldl" | "foldr" => Some((3, 0)),
        _ => None,
    }
}

/// What a collection of the core gives the function that goes through it:
/// an element, or a key and a value
fn collection_elements(collection: &UnionType) -> Option<&[Type]> {
    let count = match (collection.module.as_str(), collection.name.as_str()) {
        ("List", "List") | ("Array", "Array") | ("Set", "Set") | ("Maybe", "Maybe") => 1,
        ("Dict", "Dict") | ("SeqDict", "SeqDict") => 2,
        _ => return None,
    };
    collection.params.get(..count)
}

/// The expression that a pipeline gives to `call`: `input |> call`, at the
/// head of the pipeline, or `call <| input`
fn piped_into<'a>(call: Node<'a>, source: &str) -> Option<Node<'a>> {
    let pipeline = call
        .parent()
        .filter(|parent| parent.kind() == "bin_op_expr")?;
    let mut cursor = pipeline.walk();
    let parts: Vec<Node> = pipeline
        .children_by_field_name("part", &mut cursor)
        .collect();
    let operator = |part: &Node| &source[part.byte_range()];
    match parts.as_slice() {
        [input, pipe, piped, ..] if piped.id() == call.id() && operator(pipe) == "|>" => {
            Some(*input)
        }
        [piped, pipe, input] if piped.id() == call.id() && operator(pipe) == "<|" => Some(*input),
        _ => None,
    }
}

/// `ty` with its type variables given the values that `values` names
fn substitute(ty: &Type, values: &HashMap<String, Type>) -> Type {
    rewrite(ty, &mut |ty| match ty {
        Type::Var(variable) => values.get(&variable.name).cloned(),
        _ => None,
    })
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
}
