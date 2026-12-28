//! What a module declares: a name, where it stands and what kind of thing it is

use std::fmt;

use lsp_types::{Position, Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    /// A function, or a value without arguments
    Function,
    Type,
    Alias,
    Port,
}

impl fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            SymbolKind::Function => "function",
            SymbolKind::Type => "type",
            SymbolKind::Alias => "type alias",
            SymbolKind::Port => "port",
        })
    }
}

#[derive(Debug, Clone)]
pub struct VariantInfo {
    pub name: String,
    pub range: Range,
}

#[derive(Debug, Clone)]
pub struct ElmSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub range: Range,
    /// The name in the declaration
    pub definition_range: Range,
    pub type_annotation_range: Option<Range>,
    pub variants: Vec<VariantInfo>,
    /// True for a closed record `type alias Foo = { ... }` that creates a constructor `Foo`.
    pub is_record_alias: bool,
    /// True when the declaration sits at module top level (not inside a `let` block).
    pub is_top_level: bool,
}

impl ElmSymbol {
    pub fn is_position_on_name(&self, position: Position) -> bool {
        self.definition_range.start <= position && position <= self.definition_range.end
    }

    /// Whether it is a custom type with a variant of this name
    pub fn has_variant(&self, name: &str) -> bool {
        self.variants.iter().any(|variant| variant.name == name)
    }
}
