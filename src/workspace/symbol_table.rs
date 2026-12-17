//! The top-level symbols of the project's files by name.

use std::collections::HashMap;
use std::ops::Range;
use tower_lsp::lsp_types::Url;

use super::GlobalSymbol;

/// The symbols of each name in the order in which their files entered the
/// index. Each symbol is numbered as it enters, and the symbols of one file
/// get consecutive numbers. A file that leaves the index leaves gaps in the
/// lists of its names, which are closed once they are half of a list. So
/// taking out the files of a large change does not shift the long lists of
/// the names that every module declares, such as `view` or `Model`, once
/// per file.
#[derive(Default)]
pub struct SymbolTable {
    by_name: HashMap<String, Named>,
    next: u64,
}

#[derive(Default)]
struct Named {
    /// By number, `None` where the symbol left
    entries: Vec<(u64, Option<GlobalSymbol>)>,
    gaps: usize,
}

impl SymbolTable {
    /// The number that the next symbol gets
    pub fn next_number(&self) -> u64 {
        self.next
    }

    pub fn insert(&mut self, symbol: GlobalSymbol) {
        let number = self.next;
        self.next += 1;
        self.by_name
            .entry(symbol.name.clone())
            .or_default()
            .entries
            .push((number, Some(symbol)));
    }

    /// Take out the symbols of this name of the file at `uri` whose numbers
    /// lie in `numbers`
    pub fn remove(&mut self, name: &str, numbers: &Range<u64>, uri: &Url) {
        let Some(named) = self.by_name.get_mut(name) else {
            return;
        };
        let first = named.entries.partition_point(|(n, _)| *n < numbers.start);
        for (n, symbol) in &mut named.entries[first..] {
            if *n >= numbers.end {
                break;
            }
            if symbol.as_ref().is_some_and(|s| s.definition_uri == *uri) {
                *symbol = None;
                named.gaps += 1;
            }
        }
        named.close_gaps();
        if named.entries.is_empty() {
            self.by_name.remove(name);
        }
    }

    /// Take out every symbol of the file at `uri`, by a look at every name
    pub fn remove_everywhere(&mut self, uri: &Url) {
        self.by_name.retain(|_, named| {
            for (_, symbol) in &mut named.entries {
                if symbol.as_ref().is_some_and(|s| s.definition_uri == *uri) {
                    *symbol = None;
                    named.gaps += 1;
                }
            }
            named.close_gaps();
            !named.entries.is_empty()
        });
    }

    /// The symbols of this name, in the order in which their files entered
    pub fn get(&self, name: &str) -> impl Iterator<Item = &GlobalSymbol> {
        self.by_name
            .get(name)
            .into_iter()
            .flat_map(|named| named.entries.iter().filter_map(|(_, s)| s.as_ref()))
    }
}

impl Named {
    fn close_gaps(&mut self) {
        if self.gaps * 2 > self.entries.len() {
            self.entries.retain(|(_, symbol)| symbol.is_some());
            self.gaps = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Range as LspRange, SymbolKind};

    fn symbol(name: &str, file: &str) -> GlobalSymbol {
        GlobalSymbol {
            name: name.to_string(),
            module_name: file.to_string(),
            kind: SymbolKind::FUNCTION,
            definition_uri: Url::parse(&format!("file:///{file}.elm")).unwrap(),
            definition_range: LspRange::default(),
        }
    }

    fn modules(table: &SymbolTable, name: &str) -> Vec<String> {
        table.get(name).map(|s| s.module_name.clone()).collect()
    }

    #[test]
    fn a_name_keeps_the_order_in_which_its_files_entered() {
        let mut table = SymbolTable::default();
        let mut ranges = Vec::new();
        for file in ["A", "B", "C", "D"] {
            let start = table.next_number();
            table.insert(symbol("view", file));
            table.insert(symbol("update", file));
            ranges.push(start..table.next_number());
        }
        // B leaves and enters again, which puts it last, as a list would
        let uri = |file: &str| Url::parse(&format!("file:///{file}.elm")).unwrap();
        table.remove("view", &ranges[1], &uri("B"));
        table.remove("update", &ranges[1], &uri("B"));
        let start = table.next_number();
        table.insert(symbol("view", "B"));
        ranges[1] = start..table.next_number();
        assert_eq!(modules(&table, "view"), ["A", "C", "D", "B"]);
        assert_eq!(modules(&table, "update"), ["A", "C", "D"]);
        // Enough gaps to close them keeps the order too
        // A file under another spelling is not this one
        table.remove("view", &ranges[0], &uri("Other"));
        assert_eq!(modules(&table, "view"), ["A", "C", "D", "B"]);
        table.remove("view", &ranges[0], &uri("A"));
        table.remove("view", &ranges[2], &uri("C"));
        table.remove("view", &ranges[3], &uri("D"));
        assert_eq!(modules(&table, "view"), ["B"]);
        table.remove_everywhere(&uri("A"));
        assert_eq!(modules(&table, "update"), ["C", "D"]);
        assert!(modules(&table, "missing").is_empty());
    }
}
