//! Types for workspace operations.
//!
//! Contains result types for move, rename, and removal operations.

use lsp_types::{Position, Range, TextEdit, Url};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

use super::Changes;

/// Result of a file rename/move operation
#[derive(Debug)]
pub struct FileOperationResult {
    pub old_module_name: String,
    pub new_module_name: String,
    pub old_path: String,
    pub new_path: String,
    pub files_updated: usize,
    pub changes: HashMap<Url, Vec<TextEdit>>,
}

// ============================================================================
// Variant Removal Types
// ============================================================================

/// A place that names a variant
#[derive(Debug, Clone)]
pub struct VariantUsage {
    pub line: u32,
    pub context: String,
    pub function_name: Option<String>,
    pub module_name: String,
}

/// What takes a variant out of its type
#[derive(Debug)]
pub struct RemovedVariant {
    pub message: String,
    pub changes: Changes,
}

// ============================================================================
// Variant Addition Types
// ============================================================================

/// Information about a case expression that needs a new branch
#[derive(Debug, Clone)]
pub struct CaseExpressionInfo {
    pub uri: Url,
    pub line: u32,
    pub context: String,
    pub module_name: String,
    pub has_wildcard: bool,
    /// Range where to insert the new branch
    pub insert_range: Range,
    /// The indentation to use for the new branch
    pub indentation: String,
    /// The patterns of the branches that the case needs, none where a
    /// catch-all takes the new variant already
    pub patterns: Vec<BranchPattern>,
    /// The branches that take the new variant unasked
    pub taken_by: Option<TakenBy>,
}

/// The branches of a case that take values of a variant which none of them names
#[derive(Debug, Clone)]
pub struct TakenBy {
    /// Their patterns as they are written, `_` for one. Each but the last one
    /// takes the variant only with some values of what else the case is about.
    pub patterns: Vec<String>,
    /// Where the first one begins. A branch that takes the variant instead goes in front of it.
    pub at: Position,
    /// The pattern of such a branch, none where the tool cannot write it
    pub own: Option<BranchPattern>,
    /// The top-level declaration that the case is in
    pub declaration: String,
}

/// A place that the compiler accepts as it is once a type has another variant,
/// and that somebody has to decide about all the same
#[derive(Debug, Clone, PartialEq)]
pub struct VariantDecision {
    pub uri: Url,
    /// The top-level declaration that it is in
    pub declaration: String,
    /// Where it begins
    pub at: Position,
    pub place: VariantPlace,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VariantPlace {
    /// Branches that were written before there was a new variant take it. One
    /// that names it would go in front of those.
    TakenBy {
        /// The patterns of the branches that take it, in their order
        patterns: Vec<String>,
        indentation: String,
        /// The pattern of the branch that would name it
        own_pattern: Option<String>,
        /// Whether they take only some of its values, and the case gets a new
        /// branch for the others
        partly: bool,
    },
    /// An expression picks out variants by their names: a comparison, or a list
    Names {
        end: Position,
        /// Those that it names, in the order of the type
        variants: Vec<String>,
        is_list: bool,
        /// What a comparison gives for the new variant, if it hangs on nothing else
        gives: Option<bool>,
        /// The code with the new variant beside the others, where that takes no
        /// more than another comparison of the same value, or another item
        with_it: Option<String>,
        /// The part of it that a function of the value can stand in for
        asks: Option<Asks>,
    },
    /// A declaration names each of the other variants, or all of them `but`
    /// some, as a value in some other way, as a function that reads them from
    /// a text does
    NamesAll {
        but: Vec<String>,
        /// Where it names the others
        names: Vec<Position>,
    },
}

/// Code that does nothing but ask whether a value is one of some variants
#[derive(Debug, Clone, PartialEq)]
pub struct Asks {
    pub start: Position,
    pub end: Position,
    /// The code of the value
    pub value: String,
    /// The variants that it is true for, of those that the type had
    pub of: Vec<String>,
    /// The others of those
    pub not_of: Vec<String>,
    /// What stands in front of a name of the type's module there, as
    /// "Ticket." does, which is nothing in that module itself
    pub qualifier: String,
}

/// The pattern of a new branch, written around the new variant. In a case
/// on a tuple it is "( Help, _ )", and in a case on a Maybe "Just Help".
#[derive(Debug, Clone, PartialEq)]
pub struct BranchPattern {
    /// What stands before the variant
    pub before: String,
    /// The qualifier that the other branches write the variants with, or none
    pub qualifier: Option<String>,
    /// What stands after the variant
    pub after: String,
    /// Whether the variant is the argument of another one, where it needs
    /// brackets once it takes arguments of its own
    pub in_argument: bool,
}

impl BranchPattern {
    /// The pattern with the variant in it, and a wildcard for each of its arguments
    pub fn with(&self, variant: &str, arity: usize) -> String {
        let qualified = match &self.qualifier {
            Some(qualifier) => format!("{}.{}", qualifier, variant),
            None => variant.to_string(),
        };
        let applied = format!("{}{}", qualified, " _".repeat(arity));
        let written = if self.in_argument && arity > 0 {
            format!("({})", applied)
        } else {
            applied
        };
        format!("{}{}{}", self.before, written, self.after)
    }
}

/// Names of declarations by the file that has them
pub type DeclarationsByFile = BTreeMap<Url, Vec<String>>;

/// What a type and the code about it are like before the type gets another variant
#[derive(Debug)]
pub struct PreparedVariant {
    pub existing_variants: Vec<String>,
    pub case_expressions: Vec<CaseExpressionInfo>,
    /// Each place where the compiler would ask for a branch that this tool
    /// cannot write, with its module, line and code. elm_add_variant changes
    /// nothing while there is one.
    pub unhandled: Vec<String>,
    /// The places that name the other variants as values and that the compiler
    /// accepts as they are
    pub mentions: Vec<VariantDecision>,
    /// The declarations with a list that names some of them and that is about
    /// something else
    pub passed_over: DeclarationsByFile,
    /// The other declarations that name one to give it as a value
    pub given: DeclarationsByFile,
}

impl PreparedVariant {
    /// The cases that need a branch for the new variant, in the order in which
    /// their code is given
    pub fn needing_branch(&self) -> impl Iterator<Item = &CaseExpressionInfo> {
        let cases = self.case_expressions.iter();
        cases.filter(|case| !case.has_wildcard)
    }
}

/// Configuration for a single branch when adding a variant.
///
/// JSON format examples:
/// - `"AddDebug"` → inserts Debug.todo
/// - `{"AddCode": "LightTheme"}` → inserts custom code
/// - `{"AddCodeWithImports": {"imports": ["Module"], "code": "expr"}}` → code + imports
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BranchConfig {
    /// Use Debug.todo for this branch
    Debug(DebugVariant),
    /// Custom code expression
    Code(CodeVariant),
    /// Custom code with imports
    CodeWithImports(CodeWithImportsVariant),
}

#[derive(Debug, Clone, Deserialize)]
pub enum DebugVariant {
    AddDebug,
}

#[derive(Debug, Clone, Deserialize)]
pub enum CodeVariant {
    AddCode(String),
}

#[derive(Debug, Clone, Deserialize)]
pub enum CodeWithImportsVariant {
    AddCodeWithImports { imports: Vec<String>, code: String },
}

impl BranchConfig {
    /// Get the code expression, or None for Debug.todo
    pub fn code(&self) -> Option<&str> {
        match self {
            BranchConfig::Debug(_) => None,
            BranchConfig::Code(CodeVariant::AddCode(code)) => Some(code),
            BranchConfig::CodeWithImports(CodeWithImportsVariant::AddCodeWithImports {
                code,
                ..
            }) => Some(code),
        }
    }

    /// Get imports if any
    pub fn imports(&self) -> &[String] {
        match self {
            BranchConfig::Debug(_) => &[],
            BranchConfig::Code(_) => &[],
            BranchConfig::CodeWithImports(CodeWithImportsVariant::AddCodeWithImports {
                imports,
                ..
            }) => imports,
        }
    }
}

/// What gives a type another variant, and what is left to decide about
#[derive(Debug)]
pub struct AddedVariant {
    pub message: String,
    pub changes: Changes,
    /// What the compiler will not ask about
    pub decisions: Vec<VariantDecision>,
    /// The declarations with such places in the files of the tests
    pub in_tests: DeclarationsByFile,
    /// The declarations with a list that names some of the variants and that is
    /// about something else. Those of the tests are left out.
    pub passed_over: DeclarationsByFile,
    /// The other declarations that name one to give it as a value, in the same way
    pub given: DeclarationsByFile,
    /// The places that were left without the branch they need
    pub unhandled: Vec<String>,
}

// ============================================================================
// Kept Types
// ============================================================================

/// A type whose values Lamdera keeps or sends, and what a change does to them
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptType {
    pub module: String,
    pub name: String,
    /// The first of Lamdera's own types that reaches it, or is it
    pub reached_from: &'static str,
    pub effect: KeptTypeEffect,
}

/// What a change to a type does to its values that are stored or on their way
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptTypeEffect {
    /// `lamdera check` asks for a migration
    Migration,
    /// A renamed variant or field changes its place in the order of the
    /// names. `lamdera check` sees that only where the types in that order
    /// change with it. The places count from 1.
    Reorder {
        old_name: String,
        new_name: String,
        old_place: usize,
        new_place: usize,
    },
}

// ============================================================================
// Field Removal Types
// ============================================================================

/// Type of field usage for removal classification
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldUsageType {
    /// Field in type definition: { name : String }
    Definition,
    /// Field in record literal: { name = "value" }
    RecordLiteral,
    /// Field access: user.name
    FieldAccess,
    /// Field accessor function: .name
    FieldAccessor,
    /// Field in record pattern: { name }
    RecordPattern,
    /// Field in record update: { user | name = x }
    RecordUpdate,
    /// A use of the variable that a record pattern binds: { name } -> name
    PatternVariable,
    /// A use of the record alias as a constructor function: User "a" 1 or map2 User
    ConstructorUse,
}

/// A use of a field, and what removing the field does there
#[derive(Debug, Clone)]
pub struct FieldUsage {
    pub uri: String,
    pub usage_type: FieldUsageType,
    /// The stretch to replace
    pub range: Range,
    pub replacement: String,
}
