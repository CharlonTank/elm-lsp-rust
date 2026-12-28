//! A type and the names that go with its variants, which nothing links to it:
//! what an agent searches the project for if it is not told

use lsp_types::Url;
use std::path::Path;

use crate::text::file::FileText;
use crate::wording::{listed, name_of};
use crate::workspace::Companions;

/// The most lines of the type
const TYPE_LINES: u32 = 40;
/// The most names of a set, of the files that have them and of the declarations there
const NAMES: usize = 8;
const FILES: usize = 3;
const DECLARATIONS: usize = 3;

/// The code of a type, if it is short
pub(crate) fn describe_type(root: &Path, uri: &Url, name: &str, file: &FileText) -> Option<String> {
    let declaration = file.declarations.iter().find(|one| one.name == name)?;
    let is_short = declaration.end - declaration.start < TYPE_LINES;
    let lines = declaration.start as usize..declaration.end as usize + 1;
    is_short.then(|| {
        format!(
            "{}:{}\n{}",
            name_of(root, uri),
            declaration.start + 1,
            file.lines_of(lines)
        )
    })
}

/// Names that go with the variants of a type, each set with the files that have
/// them. `is_shown` tells of a declaration in a file whether the agent sees its
/// code anyway.
pub(crate) fn describe_companions(
    root: &Path,
    companions: &[Companions],
    is_shown: impl Fn(&Url, &str) -> bool,
) -> String {
    let lines = companions
        .iter()
        .filter_map(|Companions { names, places }| {
            let files = places.iter().filter_map(|place| {
                let uri = Url::parse(&place.uri).ok()?;
                let others = place.declarations.iter();
                let others: Vec<&String> = others.filter(|name| !is_shown(&uri, name)).collect();
                let named = listed(&others, DECLARATIONS, "more");
                (!others.is_empty()).then(|| format!("{} ({named})", name_of(root, &uri)))
            });
            let files: Vec<String> = files.collect();
            let names = listed(names, NAMES, "more");
            (!files.is_empty())
                .then(|| format!("- {names}: {}", listed(&files, FILES, "more file(s)")))
        });
    lines.collect::<Vec<_>>().join("\n")
}
