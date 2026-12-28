//! Types for workspace operations.
//!
//! Contains result types for move, rename, and removal operations.

use serde::Serialize;
use std::collections::HashMap;
use tower_lsp::lsp_types::{Position, Range, TextEdit, Url};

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

/// Information about a variant usage
#[derive(Debug, Clone, serde::Serialize)]
pub struct VariantUsage {
    pub uri: String,
    pub line: u32,
    pub character: u32,
    pub context: String,
    pub function_name: Option<String>,
    pub module_name: String,
}

/// Result of a remove variant operation
#[derive(Debug)]
pub struct RemoveVariantResult {
    pub success: bool,
    pub message: String,
    pub changes: Option<HashMap<Url, Vec<TextEdit>>>,
}

impl RemoveVariantResult {
    pub fn error(message: &str) -> Self {
        Self {
            success: false,
            message: message.to_string(),
            changes: None,
        }
    }

    pub fn success(message: &str, changes: HashMap<Url, Vec<TextEdit>>) -> Self {
        Self {
            success: true,
            message: message.to_string(),
            changes: Some(changes),
        }
    }
}

// ============================================================================
// Variant Addition Types
// ============================================================================

/// Information about a case expression that needs a new branch
#[derive(Debug, Clone, serde::Serialize)]
pub struct CaseExpressionInfo {
    pub uri: String,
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
    /// That catch-all
    pub catch_all: Option<CatchAll>,
}

/// A branch that takes what the ones above it do not name, and so a new variant
/// without a word from the compiler
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CatchAll {
    pub uri: String,
    pub at: Position,
    /// Its pattern as it is written, `_` for one
    pub pattern: String,
}

/// The pattern of a new branch, written around the new variant. In a case
/// on a tuple it is "( Help, _ )", and in a case on a Maybe "Just Help".
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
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

/// Result of preparing to add a variant
#[derive(Debug)]
pub struct PrepareAddVariantResult {
    pub success: bool,
    pub message: String,
    pub type_name: String,
    pub variant_name: String,
    pub existing_variants: Vec<String>,
    pub case_expressions: Vec<CaseExpressionInfo>,
    pub cases_needing_branch: usize,
    /// Each place where the compiler would ask for a branch that this tool
    /// cannot write, with its module, line and code. elm_add_variant changes
    /// nothing while there is one.
    pub unhandled: Vec<String>,
}

impl PrepareAddVariantResult {
    pub fn error(message: &str) -> Self {
        Self {
            success: false,
            message: message.to_string(),
            type_name: String::new(),
            variant_name: String::new(),
            existing_variants: Vec::new(),
            case_expressions: Vec::new(),
            cases_needing_branch: 0,
            unhandled: Vec::new(),
        }
    }
}

/// Configuration for a single branch when adding a variant.
///
/// JSON format examples:
/// - `"AddDebug"` → inserts Debug.todo
/// - `{"AddCode": "LightTheme"}` → inserts custom code
/// - `{"AddCodeWithImports": {"imports": ["Module"], "code": "expr"}}` → code + imports
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum BranchConfig {
    /// Use Debug.todo for this branch
    Debug(DebugVariant),
    /// Custom code expression
    Code(CodeVariant),
    /// Custom code with imports
    CodeWithImports(CodeWithImportsVariant),
}

#[derive(Debug, Clone, serde::Deserialize)]
pub enum DebugVariant {
    AddDebug,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub enum CodeVariant {
    AddCode(String),
}

#[derive(Debug, Clone, serde::Deserialize)]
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

/// Result of adding a variant
#[derive(Debug)]
pub struct AddVariantResult {
    pub success: bool,
    pub message: String,
    pub changes: Option<HashMap<Url, Vec<TextEdit>>>,
    /// The branches that take the new variant unasked
    pub taken_by: Vec<CatchAll>,
    /// When there's an error about the number of branches, include the prepare info
    /// so the caller knows exactly how many are needed
    pub prepare_info: Option<PrepareAddVariantResult>,
}

impl AddVariantResult {
    pub fn error(message: &str) -> Self {
        Self {
            success: false,
            message: message.to_string(),
            changes: None,
            taken_by: Vec::new(),
            prepare_info: None,
        }
    }

    pub fn error_with_info(message: &str, prep: PrepareAddVariantResult) -> Self {
        Self {
            prepare_info: Some(prep),
            ..Self::error(message)
        }
    }

    pub fn success(
        message: &str,
        changes: HashMap<Url, Vec<TextEdit>>,
        taken_by: Vec<CatchAll>,
    ) -> Self {
        Self {
            success: true,
            message: message.to_string(),
            changes: Some(changes),
            taken_by,
            prepare_info: None,
        }
    }
}

// ============================================================================
// Kept Types
// ============================================================================

/// A type whose values Lamdera keeps or sends, and what a change does to them
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeptType {
    pub module: String,
    pub name: String,
    /// The first of Lamdera's own types that reaches it, or is it
    pub reached_from: &'static str,
    pub effect: KeptTypeEffect,
}

/// What a change to a type does to its values that are stored or on their way
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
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
