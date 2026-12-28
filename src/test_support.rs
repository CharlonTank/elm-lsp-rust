//! What the tests of several modules need

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where a directory of a test really is, as the program names it: macOS has its temporary
/// files behind a link, and Windows can name their directory by a short name, as RUNNER~1
pub(crate) fn real_place(directory: &Path) -> PathBuf {
    let real = directory.canonicalize().unwrap();
    // What Windows puts in front of such a place, no agent gives
    let plain = real.to_str().and_then(|it| it.strip_prefix(r"\\?\"));
    plain.map(PathBuf::from).unwrap_or(real)
}

/// Write a file, and make the directories that it is in
pub(crate) fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Fail unless a text is as elm-format writes it
pub(crate) fn assert_formatted(text: &str) {
    let elm_format = Command::new("elm-format")
        .args(["--stdin", "--elm-version=0.19"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut elm_format = elm_format.expect("the tests need elm-format on PATH");
    let mut input = elm_format.stdin.take().unwrap();
    input.write_all(text.as_bytes()).unwrap();
    drop(input);
    let output = elm_format.wait_with_output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}\n{text}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), text);
}
