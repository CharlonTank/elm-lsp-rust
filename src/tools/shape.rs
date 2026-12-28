//! What a tool takes: the names of its arguments and what each can be. The
//! values that a caller gives are checked against that before the tool runs, and
//! the command line describes them by it.

use serde_json::{Map, Value};

/// The arguments of a call by their names
pub(crate) type Arguments = Map<String, Value>;

#[derive(Debug, Clone)]
pub(crate) enum Shape {
    Text,
    /// This text and no other
    Word(&'static str),
    /// A whole number from 0 on: a line, a column or a count
    Count,
    Integer,
    Flag,
    List(Box<Shape>),
    /// An object with any names in it
    ByName(Box<Shape>),
    /// An object with these fields and no others
    Record(Vec<Field>),
    OneOf(Vec<Shape>),
    /// A list or an object that a harness may send as the text of its JSON.
    /// Another text is what it says: "7" names a line, and "[]" is code where no list fits.
    OrItsJson(Box<Shape>),
}

#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub name: &'static str,
    pub about: String,
    pub is_required: bool,
    pub shape: Shape,
}

/// What is wrong with a value, by the names and numbers that lead to it
pub(crate) type Problem = (Vec<String>, String);

impl Shape {
    pub(crate) fn list(of: Shape) -> Self {
        Shape::List(Box::new(of))
    }

    pub(crate) fn by_name(of: Shape) -> Self {
        Shape::ByName(Box::new(of))
    }

    pub(crate) fn or_its_json(self) -> Self {
        Shape::OrItsJson(Box::new(self))
    }

    /// How a command line gives such a value: as "string", "number", "json" or "string or json"
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Shape::Text | Shape::Word(_) => "string",
            Shape::Count | Shape::Integer => "number",
            _ if self.is_of("string") => "string or json",
            _ => "json",
        }
    }

    fn is_of(&self, kind: &str) -> bool {
        self.json_kinds().iter().any(|own| own == kind)
    }

    /// What such a value is in JSON
    fn json_kinds(&self) -> Vec<String> {
        let one = |kind: &str| vec![kind.to_string()];
        match self {
            Shape::Text => one("string"),
            Shape::Word(word) => vec![format!("{word:?}")],
            Shape::Count | Shape::Integer => one("number"),
            Shape::Flag => one("boolean"),
            Shape::List(_) => one("array"),
            Shape::ByName(_) | Shape::Record(_) => one("object"),
            Shape::OneOf(shapes) => shapes.iter().flat_map(Shape::json_kinds).collect(),
            Shape::OrItsJson(shape) => shape.json_kinds(),
        }
    }

    /// Check a value, and put what the text of a JSON says in the place of the text
    fn check(&self, value: &mut Value, at: &[String], problems: &mut Vec<Problem>) {
        let below = |name: String| [at, &[name]].concat();
        let mut wrong = |what: String| problems.push((at.to_vec(), what));
        match (self, &mut *value) {
            (Shape::OrItsJson(shape), value) => {
                let text = value.as_str().unwrap_or_default();
                match serde_json::from_str(text) {
                    Ok(read @ Value::Array(_)) if shape.is_of("array") => *value = read,
                    Ok(read @ Value::Object(_)) if shape.is_of("object") => *value = read,
                    _ => {}
                }
                shape.check(value, at, problems);
            }
            (Shape::OneOf(shapes), value) => {
                let mut nearest: Option<Vec<Problem>> = None;
                for shape in shapes {
                    let (mut read, mut found) = (value.clone(), Vec::new());
                    shape.check(&mut read, at, &mut found);
                    if found.is_empty() {
                        *value = read;
                        return;
                    }
                    // One of another kind says nothing about what the caller meant
                    let is_near = found.iter().all(|(place, _)| place.len() > at.len());
                    let is_nearer = |known: &Vec<Problem>| found.len() < known.len();
                    if is_near && nearest.as_ref().is_none_or(is_nearer) {
                        nearest = Some(found);
                    }
                }
                match nearest {
                    Some(found) => problems.extend(found),
                    None => wrong(expected(&self.json_kinds().join(" or "), Some(value))),
                }
            }
            (Shape::Text, Value::String(_)) | (Shape::Flag, Value::Bool(_)) => {}
            (Shape::Word(word), Value::String(text)) if text == word => {}
            (Shape::Count | Shape::Integer, Value::Number(number)) => {
                // 2.0 is the whole number 2 in JSON, which has no other numbers than these
                let whole = number
                    .as_f64()
                    .filter(|it| it.fract() == 0.0)
                    .map(|it| it as i64);
                match number.as_i64().or(whole) {
                    None => wrong("Invalid input: expected int, received number".to_string()),
                    Some(below) if below < 0 && matches!(self, Shape::Count) => {
                        wrong("Too small: expected number to be >=0".to_string());
                    }
                    Some(whole) => *value = whole.into(),
                }
            }
            (Shape::List(of), Value::Array(items)) => {
                for (index, item) in items.iter_mut().enumerate() {
                    of.check(item, &below(index.to_string()), problems);
                }
            }
            (Shape::ByName(of), Value::Object(fields)) => {
                for (name, field) in fields.iter_mut() {
                    of.check(field, &below(name.clone()), problems);
                }
            }
            (Shape::Record(known), Value::Object(fields)) => {
                check_fields(known, fields, at, problems);
                let is_known = |name: &str| known.iter().any(|field| field.name == name);
                problems.extend(unknown_in(fields, is_known).map(|what| (at.to_vec(), what)));
            }
            (_, value) => wrong(expected(&self.json_kinds().join(" or "), Some(value))),
        }
    }
}

impl Field {
    pub(crate) fn new(name: &'static str, shape: Shape, about: impl Into<String>) -> Self {
        Self {
            name,
            about: about.into(),
            is_required: true,
            shape,
        }
    }

    pub(crate) fn optional(self) -> Self {
        Self {
            is_required: false,
            ..self
        }
    }
}

fn expected(what: &str, given: Option<&Value>) -> String {
    let given = match given {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    format!("Invalid input: expected {what}, received {given}")
}

fn check_fields(
    known: &[Field],
    given: &mut Arguments,
    at: &[String],
    problems: &mut Vec<Problem>,
) {
    for Field {
        name,
        is_required,
        shape,
        ..
    } in known
    {
        let below = [at, &[name.to_string()]].concat();
        match given.get_mut(*name) {
            Some(value) => shape.check(value, &below, problems),
            None if *is_required => {
                let what = expected(&shape.json_kinds().join(" or "), None);
                problems.push((below, what));
            }
            None => {}
        }
    }
}

/// What is wrong with the names that nobody knows, if there are any
fn unknown_in(given: &Arguments, is_known: impl Fn(&str) -> bool) -> Option<String> {
    let unknown: Vec<String> = given
        .keys()
        .filter(|name| !is_known(name))
        .map(|name| format!("{name:?}"))
        .collect();
    let keys = match unknown.len() {
        0 => return None,
        1 => "key",
        _ => "keys",
    };
    Some(format!("Unrecognized {keys}: {}", unknown.join(", ")))
}

/// Check the arguments of a call. What the text of a JSON says takes the place
/// of the text.
pub(crate) fn problems_in(input: &[Field], given: &mut Arguments) -> Vec<Problem> {
    let mut problems = Vec::new();
    check_fields(input, given, &[], &mut problems);
    problems
}

/// What is wrong with arguments that a tool does not take
pub(crate) fn unknown_arguments(input: &[Field], given: &Arguments) -> Option<String> {
    unknown_in(given, |name| input.iter().any(|field| field.name == name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn checked(shape: Shape, value: Value) -> Result<Value, String> {
        let mut given = Map::from_iter([("it".to_string(), value)]);
        let problems = problems_in(&[Field::new("it", shape, "")], &mut given);
        if problems.is_empty() {
            return Ok(given.remove("it").unwrap());
        }
        let told = problems
            .iter()
            .map(|(at, what)| format!("{}: {what}", at.join(".")));
        Err(told.collect::<Vec<_>>().join("; "))
    }

    #[test]
    fn a_value_is_what_its_shape_says_or_the_answer_says_what_is_wrong() {
        for value in [json!(3), json!(0), json!(2.0)] {
            assert!(checked(Shape::Count, value).is_ok());
        }
        assert_eq!(checked(Shape::Count, json!(2.0)), Ok(json!(2)));
        assert_eq!(checked(Shape::Integer, json!(-2)), Ok(json!(-2)));
        for (shape, value, problem) in [
            (Shape::Count, json!(-1), "it: Too small: expected number to be >=0"),
            (Shape::Count, json!(2.5), "it: Invalid input: expected int, received number"),
            (Shape::Text, json!(7), "it: Invalid input: expected string, received number"),
            (Shape::Text, json!(null), "it: Invalid input: expected string, received null"),
            (
                Shape::list(Shape::Text),
                json!(["a", 1, []]),
                "it.1: Invalid input: expected string, received number; it.2: Invalid input: expected string, received array",
            ),
            (
                Shape::OneOf(vec![Shape::Text, Shape::list(Shape::Text)]),
                json!(3),
                "it: Invalid input: expected string or array, received number",
            ),
        ] {
            assert_eq!(checked(shape, value), Err(problem.to_string()));
        }
        let mut none = Arguments::new();
        let input = [
            Field::new("a", Shape::Text, ""),
            Field::new("b", Shape::Text, "").optional(),
        ];
        assert_eq!(
            problems_in(&input, &mut none),
            [(
                vec!["a".to_string()],
                "Invalid input: expected string, received undefined".to_string()
            )]
        );
    }

    #[test]
    fn of_several_shapes_the_nearest_says_what_is_wrong() {
        let one = Shape::Record(vec![
            Field::new("argument", Shape::Integer, ""),
            Field::new("type", Shape::Text, ""),
        ]);
        let other = Shape::Record(vec![
            Field::new("name", Shape::Text, ""),
            Field::new("type", Shape::Text, ""),
        ]);
        let shape = || Shape::OneOf(vec![Shape::Integer, one.clone(), other.clone()]);
        assert!(checked(shape(), json!(3)).is_ok());
        assert!(checked(shape(), json!({ "name": "a", "type": "Int" })).is_ok());
        assert_eq!(
            checked(shape(), json!({ "name": "a", "type": 3 })),
            Err("it.type: Invalid input: expected string, received number".to_string())
        );
        assert_eq!(
            checked(
                one.clone(),
                json!({ "argument": 1, "type": "Int", "x": 1, "y": 2 })
            ),
            Err("it: Unrecognized keys: \"x\", \"y\"".to_string())
        );
    }

    #[test]
    fn a_list_or_an_object_can_come_as_the_text_of_its_json() {
        let names = || Shape::OneOf(vec![Shape::Text, Shape::list(Shape::Text)]).or_its_json();
        assert_eq!(
            checked(names(), json!("[\"a\", \"b\"]")),
            Ok(json!(["a", "b"]))
        );
        assert_eq!(checked(names(), json!("7")), Ok(json!("7")));
        assert_eq!(checked(names(), json!("[a")), Ok(json!("[a")));
        // Elm code can read like JSON of another kind
        let code = Shape::OneOf(vec![Shape::Text, Shape::by_name(Shape::Text)]).or_its_json();
        for text in ["[]", "[ 1, 2 ]", "\"\"", "3"] {
            assert_eq!(checked(code.clone(), json!(text)), Ok(json!(text)));
        }
        let by_name = json!({ "a": "[]" });
        assert_eq!(checked(code, json!(by_name.to_string())), Ok(by_name));
        let codes = Shape::by_name(Shape::Text).or_its_json();
        assert_eq!(
            checked(codes, json!("{\"_\": \"Id _\"}")),
            Ok(json!({ "_": "Id _" }))
        );
    }
}
