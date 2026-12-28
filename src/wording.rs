//! Small pieces of what the agent is told

use lsp_types::Url;
use std::path::{Component, Path};

/// The start of a text that is too long, in characters
pub(crate) fn cut(text: &str, length: usize) -> String {
    match text.char_indices().nth(length) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// How many names of something an answer has, where nothing speaks for another number
pub(crate) const NAMES: usize = 10;

/// The first of some names, and how many others there are, which are called `more`
pub(crate) fn listed<S: AsRef<str>>(names: &[S], most: usize, more: &str) -> String {
    let shown: Vec<&str> = names.iter().take(most).map(AsRef::as_ref).collect();
    let shown = shown.join(", ");
    match names.len().saturating_sub(most) {
        0 => shown,
        others => format!("{shown} and {others} {more}"),
    }
}

/// What is told of a change that leaves each file as it is
pub(crate) fn nothing_to_do(change: &str) -> String {
    format!("There is nothing left to do for this: {change}")
}

/// Files, each with the names of some declarations in it
pub(crate) fn in_files<S: AsRef<str>>(files: impl IntoIterator<Item = (String, Vec<S>)>) -> String {
    let files = files.into_iter();
    let files = files.map(|(file, names)| match names.is_empty() {
        true => file,
        false => format!("{file} ({})", listed(&names, NAMES, "more")),
    });
    listed(&files.collect::<Vec<_>>(), NAMES, "more file(s)")
}

/// What a file is called for who works in the directory `root`
pub(crate) fn name_from(root: &Path, path: &Path) -> String {
    let (from, to): (Vec<Component>, Vec<Component>) =
        (root.components().collect(), path.components().collect());
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let up = from[shared..].iter().map(|_| "..".into());
    let down = to[shared..]
        .iter()
        .map(|part| part.as_os_str().to_string_lossy());
    up.chain(down).collect::<Vec<_>>().join("/")
}

/// The same for the file of a URI
pub(crate) fn name_of(root: &Path, uri: &Url) -> String {
    let path = uri.to_file_path();
    path.map_or(uri.to_string(), |path| name_from(root, &path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_called_by_its_way_from_the_project() {
        let from = |path: &str| name_from(Path::new("/work/app"), Path::new(path));
        assert_eq!(from("/work/app/src/Page/Home.elm"), "src/Page/Home.elm");
        assert_eq!(from("/work/shared/Ui.elm"), "../shared/Ui.elm");
        assert_eq!(from("/work/app"), "");
    }

    #[test]
    fn what_is_too_long_says_so() {
        assert_eq!(cut("été", 3), "été");
        assert_eq!(cut("étés", 3), "été…");
        let names = ["a", "b", "c"];
        assert_eq!(listed(&names, 3, "more"), "a, b, c");
        assert_eq!(listed(&names, 1, "others"), "a and 2 others");
        let file = |name: &str, names: &[&'static str]| (name.to_string(), names.to_vec());
        assert_eq!(
            in_files([
                file("src/A.elm", &["one", "two"]),
                file("src/B.elm", &["one"])
            ]),
            "src/A.elm (one, two), src/B.elm (one)"
        );
    }
}
