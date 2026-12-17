use std::sync::Arc;
use tower_lsp::lsp_types::*;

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
}

#[derive(Debug, Clone)]
pub struct Document {
    pub text: Arc<str>,
    pub symbols: Vec<ElmSymbol>,
}
