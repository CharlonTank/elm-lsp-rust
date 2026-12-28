//! The names of modules: what can be one, and which one a file must have where
//! it lies.

use icu_normalizer::ComposingNormalizerBorrowed;
use icu_properties::props::GeneralCategory;
use icu_properties::CodePointMapData;
use std::path::Path;

use super::Workspace;
use crate::failure::{refused, Outcome};
use crate::wording::name_from;

/// Whether a directory or a file, without its extension, can be one part of
/// a module name: an upper-case letter, then letters, the digits 0 to 9 and
/// underscores. A letter is one of any script, as it is for the compiler,
/// which builds a module Été. What only looks like a letter is none for
/// either: a numeral such as Ⅷ, a mark that joins the letter in front of
/// it, a letter in a square. The compiler also takes a name that starts with
/// one of the few letters that are two capitals in one, ǅ. The grammar that
/// the index reads a file with does not, so no tool gives a module such a
/// name.
pub(crate) fn is_module_segment(name: &str) -> bool {
    is_name(name, true)
}

/// Whether Elm takes a word as a name that begins with an upper-case letter, or
/// with a lower-case one, unless it is a word that it keeps for itself
pub(crate) fn is_name(word: &str, is_upper: bool) -> bool {
    use GeneralCategory::*;
    let category_of = CodePointMapData::<GeneralCategory>::new();
    let wanted = if is_upper {
        UppercaseLetter
    } else {
        LowercaseLetter
    };
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|first| category_of.get(first) == wanted)
        && chars.all(|c| {
            c.is_ascii_digit()
                || c == '_'
                || matches!(
                    category_of.get(c),
                    UppercaseLetter
                        | LowercaseLetter
                        | TitlecaseLetter
                        | ModifierLetter
                        | OtherLetter
                )
        })
}

/// The module name that a path below a source directory spells, with dots
/// for the separators and every accent as one letter. The error is the part
/// that can be no part of a name, or nothing where the path names no file.
fn module_name_below(below: &Path) -> Result<String, Option<String>> {
    let segments: Vec<String> = below
        .with_extension("")
        .components()
        .map(|component| composed(&component.as_os_str().to_string_lossy()))
        .collect();
    if let Some(odd) = segments.iter().find(|segment| !is_module_segment(segment)) {
        return Err(Some(odd.clone()));
    }
    if segments.is_empty() {
        return Err(None);
    }
    Ok(segments.join("."))
}

/// A name with every accent written as one letter, the form a module's name
/// has for the compiler. A disk can keep the same name as a letter with a
/// mark behind it, and finds it under either form.
pub(crate) fn composed(name: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(name)
        .into_owned()
}

impl Workspace {
    /// The name a module must have to live at `path`: the path below its
    /// source directory, with dots for the separators and every accent as
    /// one letter, whichever form the disk keeps it in. An error when the path
    /// is in no source directory, or a part of it can be no part of a name.
    pub(crate) fn module_name_at(&self, path: &Path) -> Outcome<String> {
        // Of nested source directories, the innermost holds the file
        let below = self
            .source_dirs
            .iter()
            .filter_map(|dir| path.strip_prefix(dir).ok())
            .min_by_key(|below| below.components().count());
        let Some(below) = below else {
            let listed = self.source_dirs.iter();
            let listed = listed.map(|dir| name_from(&self.root_path, dir));
            let listed: Vec<String> = listed.collect();
            return refused(format!(
                "{} is in no source directory of elm.json ({})",
                path.display(),
                listed.join(", ")
            ));
        };

        match module_name_below(below) {
            Ok(name) => Ok(name),
            Err(Some(odd)) => refused(format!(
                "\"{}\" cannot be part of a module name. Below the source directory, every directory and the file need a name that starts with an upper-case letter and holds only letters, digits and underscores",
                odd
            )),
            Err(None) => refused(format!("{} names no file", path.display())),
        }
    }

    /// True when the file at `path` lies where a module of this name belongs:
    /// below a source directory, at the path that spells the name. That is
    /// where the compiler looks for the module. Source directories can lie
    /// inside one another, and any of them will do: with "src" and "src/Sub"
    /// in elm.json, src/Sub/Utils.elm is the home of Utils and of Sub.Utils.
    pub(super) fn is_at_home(&self, path: &Path, module_name: &str) -> bool {
        self.source_dirs
            .iter()
            .filter_map(|dir| path.strip_prefix(dir).ok())
            .any(|below| module_name_below(below).is_ok_and(|spelled| spelled == module_name))
    }
}

#[cfg(test)]
mod tests {
    use super::super::file_operations::extract_module_name_from_content;
    use super::super::test_support::project;
    use super::*;
    use lsp_types::Url;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_a_module_is_named_by_its_path_below_its_source_directory() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["src", "lib", "src/Generated"] }"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut workspace = Workspace::new(root.to_path_buf());
        workspace.initialize().unwrap();
        let name = |path: &str| {
            workspace
                .module_name_at(&root.join(path))
                .map_err(|e| e.to_string())
        };

        assert_eq!(name("src/Utils/Helper.elm"), Ok("Utils.Helper".to_string()));
        assert_eq!(name("lib/Utils.elm"), Ok("Utils".to_string()));
        // Of two source directories that hold the file, the inner one names it
        assert_eq!(name("src/Generated/Api.elm"), Ok("Api".to_string()));
        // The compiler takes letters of any script, the digits 0 to 9 and underscores
        assert_eq!(name("src/Élan/Café2_b.elm"), Ok("Élan.Café2_b".to_string()));
        // Behind the first letter: one that is two capitals in one, one that only modifies, one without case
        for letters in ["A\u{1c5}", "A\u{2b0}", "A\u{5d0}"] {
            assert_eq!(name(&format!("src/{letters}.elm")), Ok(letters.to_string()));
        }
        // A disk can keep an accent as a letter and a mark. The name has it as one letter.
        assert_eq!(
            name("src/Foo/E\u{301}lan/Cafe\u{301}.elm"),
            Ok("Foo.\u{c9}lan.Caf\u{e9}".to_string())
        );
        assert_eq!(
            name("tests/X.elm"),
            Err(format!(
                "{} is in no source directory of elm.json (src, lib, src/Generated)",
                root.join("tests/X.elm").display()
            ))
        );
        // The compiler takes the first, a name that starts with two capitals in
        // one letter, and the parser of the index does not read it. Each one
        // from the fifth on is refused by the compiler as well: a lower-case
        // letter in front, a numeral in front, a numeral inside, a digit of
        // another script, two marks that join the letter before them and
        // compose with nothing, a letter in a square
        for odd in [
            "src/\u{1c5}ungla.elm",
            "src/helpers/Utils.elm",
            "src/utils.elm",
            "src/My-Module.elm",
            "src/été.elm",
            "src/Ⅷx.elm",
            "src/Aⅷ.elm",
            "src/A٣.elm",
            "src/A\u{345}.elm",
            "src/A\u{5b0}.elm",
            "src/\u{1F130}x.elm",
        ] {
            let error = name(odd).unwrap_err();
            assert!(
                error.contains("cannot be part of a module name"),
                "{odd}: {error}"
            );
        }
    }

    #[test]
    fn test_a_new_file_and_a_new_directory_are_spelled_as_the_module_name_is() {
        let (temp_dir, mut workspace) = project(&[]);
        let src = temp_dir.path().join("src");
        fs::write(src.join("Utils.elm"), "module Utils exposing (..)\n").unwrap();
        workspace.initialize().unwrap();
        let uri = Url::from_file_path(src.join("Utils.elm")).unwrap();

        // The caller writes each accent as a letter and a mark. A file system
        // that tells the two forms apart would keep that, and the compiler
        // looks for the module under the form its name has, one letter.
        let renamed = workspace
            .rename_file(&uri, "E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(renamed.new_module_name, "\u{c9}t\u{e9}");
        assert_eq!(
            renamed.new_path,
            src.join("\u{c9}t\u{e9}.elm").to_string_lossy()
        );
        let moved = workspace
            .move_file(&uri, "src/Cafe\u{301}/E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(moved.new_module_name, "Caf\u{e9}.\u{c9}t\u{e9}");
        assert_eq!(
            moved.new_path,
            src.join("Caf\u{e9}")
                .join("\u{c9}t\u{e9}.elm")
                .to_string_lossy()
        );

        // A directory that is there keeps the spelling it was called by
        fs::create_dir(src.join("Cafe\u{301}")).unwrap();
        let into = workspace
            .move_file(&uri, "src/Cafe\u{301}/E\u{301}te\u{301}.elm")
            .unwrap();
        assert_eq!(
            into.new_path,
            src.join("Cafe\u{301}")
                .join("\u{c9}t\u{e9}.elm")
                .to_string_lossy()
        );
    }

    #[test]
    fn test_every_name_that_a_tool_gives_a_module_is_one_the_parser_reads() {
        for name in [
            "Utils",
            "\u{c9}t\u{e9}",
            "Caf\u{e9}2_b",
            "A\u{1c5}",
            "A\u{2b0}",
            "A\u{5d0}",
        ] {
            assert!(is_module_segment(name), "{name}");
            assert_eq!(
                extract_module_name_from_content(&format!("module {name} exposing (..)\n")),
                Some(name.to_string())
            );
        }
        // The compiler takes a name that starts with two capitals in one letter. The parser does not.
        let two_in_one = "\u{1c5}ungla";
        assert!(!is_module_segment(two_in_one));
        assert_eq!(
            extract_module_name_from_content(&format!("module {two_in_one} exposing (..)\n")),
            None
        );
    }
}
