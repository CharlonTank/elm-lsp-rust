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
}

impl ElmSymbol {
    pub fn is_position_on_name(&self, position: Position) -> bool {
        self.definition_range.start <= position && position <= self.definition_range.end
    }
}

#[derive(Debug, Clone)]
pub struct Document {
    pub text: String,
    pub symbols: Vec<ElmSymbol>,
}

impl Document {
    pub fn get_symbol_at_position(&self, position: Position) -> Option<&ElmSymbol> {
        self.symbols
            .iter()
            .find(|s| s.is_position_on_name(position))
    }
}
