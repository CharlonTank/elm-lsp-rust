//! The files that a plan, a run and a report are made of

use serde::{de::DeserializeOwned, Serialize};
use std::fmt::Display;
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::path::Path;

/// Words an error of the system so that it tells the path
pub fn at<E: Display>(path: &Path) -> impl Fn(E) -> String + '_ {
    move |error| format!("{}: {error}", path.display())
}

/// A JSON file
pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = fs::read_to_string(path).map_err(at(path))?;
    serde_json::from_str(&text).map_err(at(path))
}

/// Writes a file whole or not at all
pub fn write(path: &Path, text: &str) -> Result<(), String> {
    let part = path.with_extension("part");
    fs::write(&part, text).map_err(at(&part))?;
    fs::rename(&part, path).map_err(at(path))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(at(path))?;
    write(path, &(text + "\n"))
}

/// A few letters that stand for some bytes
pub fn digest(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_file_is_written_whole_and_read_again() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("a.json");
        write_json(&path, &[1, 2]).unwrap();
        assert_eq!(read::<Vec<u8>>(&path).unwrap(), [1, 2]);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        let missing = read::<Vec<u8>>(&directory.path().join("none")).unwrap_err();
        assert!(missing.contains("none: No such file"), "{missing}");
        assert_ne!(digest(b"one"), digest(b"other"));
    }
}
