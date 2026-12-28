//! What the elm.json of a project says: where its modules are, which compiler
//! builds it, and the packages that it uses.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::packages::{Package, PackageIndex};
use super::Workspace;
use crate::failure::Outcome;
use crate::paths::{as_spelled_on_disk, is_same_file, resolved_from};
use crate::programs::{ended_within, Programs};

/// True when an elm.json lists a lamdera/* package, directly or indirectly.
/// That makes the project a Lamdera project.
pub fn depends_on_lamdera(elm_json: &serde_json::Value) -> bool {
    ["direct", "indirect"].iter().any(|kind| {
        elm_json["dependencies"][kind]
            .as_object()
            .is_some_and(|packages| packages.keys().any(|name| name.starts_with("lamdera/")))
    })
}

/// The compilers to build a project with, in the order to try them. A
/// Lamdera project needs `lamdera`, every other one `elm`. The other one
/// stands in on a machine that has only one of them.
pub fn compilers_for(elm_json: &serde_json::Value) -> [&'static str; 2] {
    if depends_on_lamdera(elm_json) {
        ["lamdera", "elm"]
    } else {
        ["elm", "lamdera"]
    }
}

/// What a call says when the elm.json of its project cannot be read
pub fn unreadable_elm_json(root: &Path, reason: impl std::fmt::Display) -> String {
    format!(
        "Cannot read {}: {}.",
        root.join("elm.json").display(),
        reason
    )
}

/// How long a compiler may take to say its version. It answers in milliseconds, and the
/// index of its project waits for that.
const PATIENCE_WITH_THE_VERSION: Duration = Duration::from_secs(10);

/// The version that a compiler reports, `None` where it cannot be started. Each new
/// index asks, because another compiler can have come in the place of the one before.
fn compiler_version(programs: &Programs, compiler: &str) -> Option<String> {
    let mut command = programs.command(compiler);
    command.arg("--version");
    let ended = ended_within(PATIENCE_WITH_THE_VERSION, command, "");
    let (status, printed, _) = ended.ok()??;
    let version = printed.trim();
    let is_part = |c: char| c.is_ascii_digit() || c == '.';
    let is_one = status.success() && !version.is_empty() && version.chars().all(is_part);
    is_one.then(|| version.to_string())
}

/// The directories of ELM_HOME where the compiler that builds the project
/// keeps the packages it downloads, then the one of elm 0.19.1. Each compiler
/// keeps them under the version it reports, elm 0.19.1 under 0.19.1 and a
/// recent lamdera under 0.19.3, so the two do not share them. The first of
/// `compilers` that can be started builds the project, as for diagnostics.
fn package_caches_of(programs: &Programs, elm_home: &Path, compilers: &[&str]) -> Vec<PathBuf> {
    let mut caches: Vec<PathBuf> = Vec::new();
    let versions = compilers
        .iter()
        .find_map(|compiler| compiler_version(programs, compiler))
        .into_iter()
        // Where neither compiler can be started, the place of elm 0.19.1
        .chain(std::iter::once("0.19.1".to_string()));
    for version in versions {
        let cache = elm_home.join(version).join("packages");
        if !caches.contains(&cache) {
            caches.push(cache);
        }
    }
    caches
}

/// The directory of a package in the first of `caches` that holds it: the
/// version that elm.json names, or for a range the newest version there is.
fn package_in(caches: &[PathBuf], name: &str, version: &str) -> Option<PathBuf> {
    let in_cache = |cache: &PathBuf| {
        let parts = name.split('/');
        parts.fold(cache.clone(), |dir, part| dir.join(part))
    };
    let exact = caches.iter().map(|cache| in_cache(cache).join(version));
    if let Some(exact) = exact.into_iter().find(|path| path.join("src").is_dir()) {
        return Some(exact);
    }
    caches.iter().find_map(|cache| {
        let mut versions: Vec<PathBuf> = std::fs::read_dir(in_cache(cache))
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("src").is_dir())
            .collect();
        versions.sort_by_key(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| {
                    n.split('.')
                        .map(|part| part.parse::<u32>().unwrap_or(0))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        versions.pop()
    })
}

/// The directory of the test modules, beside elm.json, where elm-test looks
/// for them.
pub const TEST_DIRECTORY: &str = "tests";

impl Workspace {
    /// A source directory as the index names it: the place the file system
    /// finds for what elm.json lists, spelled as the disk spells it from
    /// where it leaves the project root.
    pub(super) fn source_directory(&self, dir: &str) -> PathBuf {
        as_spelled_on_disk(
            &resolved_from(&self.root_path, Path::new(dir)),
            &self.root_path,
        )
    }

    /// What tells of the path of a file whether it is one of the project's tests
    pub(super) fn is_test(&self) -> impl Fn(&Path) -> bool {
        let tests = self.source_directory(TEST_DIRECTORY);
        move |path| path.starts_with(&tests)
    }

    /// Work out the source directories from what elm.json lists. That is
    /// done again at each comparison with the disk: a directory for generated
    /// code can come into being later, in another letter case than elm.json
    /// has for it.
    pub(super) fn spell_source_directories(&mut self) {
        self.source_dirs = self
            .listed_source_dirs
            .iter()
            .map(|dir| self.source_directory(dir))
            .collect();
        // elm-test compiles the modules in tests beside the source directories,
        // and they import the project's modules, so a rename has to reach them.
        // A test module is named by its path below tests, as elm-test names it.
        let tests = self.source_directory(TEST_DIRECTORY);
        if tests.is_dir() && !self.source_dirs.iter().any(|dir| is_same_file(dir, &tests)) {
            self.source_dirs.push(tests);
        }
    }

    pub(super) fn parse_elm_json(&mut self, content: &str) -> Outcome<()> {
        let json: serde_json::Value =
            serde_json::from_str(content).map_err(|error| error.to_string())?;

        // Detect Lamdera project by checking for lamdera/* dependencies
        self.is_lamdera_project = depends_on_lamdera(&json);

        // An application lists its source directories. A package has none to
        // list and keeps its modules in src. A directory that is not there yet
        // is kept as well: generated sources appear after the server started,
        // and the walk passes over what does not exist.
        self.listed_source_dirs = match json
            .get("source-directories")
            .and_then(|dirs| dirs.as_array())
        {
            Some(dirs) => dirs
                .iter()
                .filter_map(|dir| dir.as_str())
                .map(str::to_string)
                .collect(),
            None => vec!["src".to_string()],
        };
        self.spell_source_directories();

        Ok(())
    }

    /// The package caches to read the packages of the project from, see `package_caches_of`
    fn package_caches(&self, elm_json: &serde_json::Value) -> &[PathBuf] {
        self.package_caches.get_or_init(|| {
            let compilers = compilers_for(elm_json);
            package_caches_of(&self.programs, &Self::elm_home(), &compilers)
        })
    }

    /// Where the compiler keeps its packages: in ELM_HOME, or where a program has its
    /// own files on this system
    fn elm_home() -> PathBuf {
        if let Some(home) = std::env::var_os("ELM_HOME") {
            return PathBuf::from(home);
        }
        let own = match cfg!(windows) {
            true => dirs::config_dir().map(|data| data.join("elm")),
            false => dirs::home_dir().map(|home| home.join(".elm")),
        };
        own.unwrap_or_else(|| PathBuf::from(".elm"))
    }

    /// The packages in the versions that elm.json names, read on the first lookup
    pub fn packages(&self) -> &PackageIndex {
        self.packages
            .get_or_init(|| PackageIndex::read(&self.parser, &self.listed_packages()))
    }

    /// The packages that elm.json names, as far as the compiler has them
    pub(super) fn listed_packages(&self) -> Vec<Package> {
        let mut packages: Vec<Package> = Vec::new();
        for (_, is_direct, directory) in self.packages_by_name() {
            // A test-dependency can be a dependency as well
            let is_known = |path: &PathBuf| packages.iter().any(|one| one.directory == *path);
            let found = directory.filter(|path| !is_known(path));
            packages.extend(found.map(|directory| Package {
                directory,
                is_direct,
            }));
        }
        packages
    }

    /// The names of the others, which the compiler fetches when it builds the project
    pub(super) fn missing_packages(&self) -> Vec<String> {
        let listed = self.packages_by_name().into_iter();
        let missing = listed.filter(|(_, _, directory)| directory.is_none());
        let missing: BTreeSet<String> = missing.map(|(name, ..)| name).collect();
        missing.into_iter().collect()
    }

    /// The packages that elm.json names, each with whether the project depends on it
    /// directly, and its directory where the cache of the compiler that builds the project
    /// has it now. A build after the server started can have brought it, so they are looked
    /// for at each call.
    fn packages_by_name(&self) -> Vec<(String, bool, Option<PathBuf>)> {
        let json = self.elm_json();
        let caches = self.package_caches(&json);
        let mut packages = Vec::new();
        for section in ["dependencies", "test-dependencies"] {
            let listed = &json[section];
            // An application lists direct and indirect ones, a package one list of ranges
            let groups = match (listed.get("direct"), listed.get("indirect")) {
                (None, None) => vec![(true, Some(listed))],
                (direct, indirect) => vec![(true, direct), (false, indirect)],
            };
            for (is_direct, group) in groups {
                let group = group.and_then(|group| group.as_object());
                for (name, version) in group.into_iter().flatten() {
                    let directory = package_in(caches, name, version.as_str().unwrap_or(""));
                    packages.push((name.clone(), is_direct, directory));
                }
            }
        }
        packages
    }

    /// What elm.json holds, nothing where there is none
    pub(super) fn elm_json(&self) -> serde_json::Value {
        self.elm_json_text
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default()
    }

    /// The text of elm.json, or `None` when the project has none. A file
    /// that is there and cannot be read is an error: taking it for a missing
    /// one would index another project than the one on disk.
    pub(super) fn read_elm_json(&self) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(self.root_path.join("elm.json")) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether elm.json reads differently now than when the index was built.
    /// The source directories and the dependencies come from it, so the index
    /// has to be built anew. The file is small, and its text tells more
    /// reliably than its modification time.
    pub fn elm_json_changed(&self) -> bool {
        !self
            .read_elm_json()
            .is_ok_and(|text| text == self.elm_json_text)
    }

    /// True when `path` lies below a source directory of elm.json, where the
    /// compiler finds a file by the module name its path spells.
    pub fn is_in_source_directory(&self, path: &Path) -> bool {
        self.source_dirs.iter().any(|dir| path.starts_with(dir))
    }

    /// The path of the module that is in the file at `path`, if the index has it from a
    /// source directory. Through a link, another path can lead to the same file.
    pub(crate) fn module_path(&self, path: &Path) -> Option<PathBuf> {
        let is_module =
            |path: &PathBuf| self.module_at.contains_key(path) && self.is_in_source_directory(path);
        let given = path.to_path_buf();
        if is_module(&given) {
            return Some(given);
        }
        let real = path.canonicalize().ok()?;
        let mut others = self.source_dirs.iter().filter_map(|dir| {
            let below = real.strip_prefix(dir.canonicalize().ok()?).ok()?;
            Some(dir.join(below))
        });
        others.find(is_module)
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk::DiskChanges;
    use super::super::test_support::{project, write_settled};
    use super::*;
    use lsp_types::Url;
    use std::fs;
    use tempfile::TempDir;

    /// A compiler that answers `--version` with `version`, at a path of its own
    #[cfg(unix)]
    fn fake_compiler(dir: &Path, name: &str, version: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\necho {version}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    fn put_package(cache: &Path, name: &str, version: &str) -> PathBuf {
        let dir = name
            .split('/')
            .fold(cache.to_path_buf(), |dir, part| dir.join(part))
            .join(version);
        fs::create_dir_all(dir.join("src")).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn packages_are_read_from_the_cache_of_the_compiler_that_builds_the_project() {
        let bin = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let lamdera = fake_compiler(bin.path(), "lamdera", "0.19.3");
        let elm = fake_compiler(bin.path(), "elm", "0.19.1");
        let caches = package_caches_of(
            &Programs::default(),
            home.path(),
            &[lamdera.as_str(), elm.as_str()],
        );
        assert_eq!(
            caches,
            vec![
                home.path().join("0.19.3").join("packages"),
                home.path().join("0.19.1").join("packages"),
            ]
        );

        // A package that only lamdera downloaded is found, and its copy wins over elm's
        let only_lamdera = put_package(&caches[0], "author/shelf", "1.0.0");
        let both = put_package(&caches[0], "author/pile", "2.0.0");
        put_package(&caches[1], "author/pile", "2.0.0");
        let only_elm = put_package(&caches[1], "author/heap", "1.1.0");
        assert_eq!(
            package_in(&caches, "author/shelf", "1.0.0"),
            Some(only_lamdera)
        );
        assert_eq!(package_in(&caches, "author/pile", "2.0.0"), Some(both));
        assert_eq!(package_in(&caches, "author/heap", "1.1.0"), Some(only_elm));
    }

    #[test]
    fn a_range_takes_the_newest_version_of_the_cache() {
        let home = TempDir::new().unwrap();
        let cache = home.path().join("0.19.1").join("packages");
        put_package(&cache, "author/shelf", "1.2.0");
        let newest = put_package(&cache, "author/shelf", "1.10.0");
        assert_eq!(
            package_in(&[cache], "author/shelf", "1.0.0 <= v < 2.0.0"),
            Some(newest)
        );
    }

    #[cfg(unix)]
    #[test]
    fn without_a_compiler_the_packages_of_elm_0_19_1_are_read() {
        let home = TempDir::new().unwrap();
        let bin = TempDir::new().unwrap();
        let missing = bin.path().join("no-such-compiler").display().to_string();
        let silent = fake_compiler(bin.path(), "silent", "");
        assert_eq!(
            package_caches_of(
                &Programs::default(),
                home.path(),
                &[missing.as_str(), silent.as_str()]
            ),
            vec![home.path().join("0.19.1").join("packages")]
        );
    }

    #[test]
    fn a_lamdera_project_is_built_with_lamdera_first() {
        let lamdera: serde_json::Value = serde_json::from_str(
            r#"{"dependencies":{"direct":{"lamdera/core":"1.0.0"},"indirect":{}}}"#,
        )
        .unwrap();
        assert_eq!(compilers_for(&lamdera), ["lamdera", "elm"]);
        assert_eq!(compilers_for(&serde_json::Value::Null), ["elm", "lamdera"]);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_file_is_the_module_that_another_path_leads_to_as_well() {
        let (dir, workspace) = project(&[("Page/Home.elm", "module Page.Home exposing (..)\n")]);
        let at = |path: &str| dir.path().join(path);
        std::os::unix::fs::symlink("src/Page", at("pages")).unwrap();
        std::os::unix::fs::symlink("Home.elm", at("src/Page/Other.elm")).unwrap();
        fs::write(at("Page.elm"), "module Page exposing (..)\n").unwrap();
        let home = Some(at("src/Page/Home.elm"));
        for path in ["src/Page/Home.elm", "pages/Home.elm", "src/Page/Other.elm"] {
            assert_eq!(workspace.module_path(&at(path)), home, "{path}");
        }
        for path in ["Page.elm", "pages/None.elm", "src/Page"] {
            assert_eq!(workspace.module_path(&at(path)), None, "{path}");
        }
    }

    #[test]
    fn test_a_source_directory_outside_the_project_has_one_spelling() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("app");
        let shared = temp_dir.path().join("shared").join("Shared.elm");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(shared.parent().unwrap()).unwrap();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["./src", "../shared", "src/../lib/"] }"#,
        )
        .unwrap();
        write_settled(&shared, "module Shared exposing (..)\n");
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        assert_eq!(
            workspace.source_dirs,
            vec![
                root.join("src"),
                temp_dir.path().join("shared"),
                root.join("lib")
            ]
        );
        // The path a client names the file by, with no ".." in it
        assert_eq!(
            workspace
                .modules
                .get("Shared")
                .map(|module| module.path.clone()),
            Some(shared.clone())
        );
        workspace.update_file(
            &Url::from_file_path(&shared).unwrap(),
            "module Shared exposing (..)\n",
        );
        assert_eq!(workspace.files_beyond_the_walk(), Vec::<PathBuf>::new());
    }

    #[test]
    fn test_a_source_directory_is_spelled_as_the_disk_spells_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("app");
        let shared = temp_dir.path().join("shared");
        fs::create_dir_all(root.join("src").join("Page")).unwrap();
        fs::create_dir(&shared).unwrap();
        let home = root.join("src").join("Page").join("Home.elm");
        write_settled(&home, "module Page.Home exposing (..)\n");
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["SRC", "../Shared", "Lib"] }"#,
        )
        .unwrap();
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        if !root.join("SRC").exists() {
            // This file system tells SRC from src, so elm.json names directories that are not there
            assert_eq!(
                workspace.source_dirs,
                vec![
                    root.join("SRC"),
                    temp_dir.path().join("Shared"),
                    root.join("Lib")
                ]
            );
            return;
        }
        // One spelling, the disk's. What is not on the disk stays as elm.json has it.
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), shared, root.join("Lib")]
        );
        assert_eq!(
            workspace
                .modules
                .get("Page.Home")
                .map(|module| module.path.clone()),
            Some(home.clone())
        );
        assert_eq!(
            workspace.module_name_at(&home).map_err(|e| e.to_string()),
            Ok("Page.Home".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_source_directory_beside_a_linked_root_is_where_the_file_system_finds_it() {
        // home/app is a link to data/app, and elm.json lists "../shared". The
        // compiler reads data/shared. home/shared is another directory.
        let temp_dir = TempDir::new().unwrap();
        let temp = temp_dir.path().canonicalize().unwrap();
        let (home, data) = (temp.join("home"), temp.join("data"));
        fs::create_dir_all(data.join("app").join("src")).unwrap();
        fs::create_dir_all(data.join("shared")).unwrap();
        fs::create_dir_all(home.join("shared")).unwrap();
        fs::write(
            data.join("app").join("elm.json"),
            r#"{ "source-directories": ["src", "../shared", "src/../../shared/deep"] }"#,
        )
        .unwrap();
        write_settled(
            &data.join("shared").join("Shared.elm"),
            "module Shared exposing (..)\n",
        );
        write_settled(
            &home.join("shared").join("Other.elm"),
            "module Other exposing (..)\n",
        );
        std::os::unix::fs::symlink(data.join("app"), home.join("app")).unwrap();
        let root = home.join("app");
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();

        // What lies below the root keeps the root's spelling, link and all.
        // ".." leaves the link for the place it leads to.
        assert_eq!(
            workspace.source_dirs,
            vec![
                root.join("src"),
                data.join("shared"),
                data.join("shared").join("deep")
            ]
        );
        assert_eq!(
            workspace
                .modules
                .get("Shared")
                .map(|module| module.path.clone()),
            Some(data.join("shared").join("Shared.elm"))
        );
        assert!(!workspace.modules.contains_key("Other"));
    }

    #[test]
    fn test_a_source_directory_made_later_is_spelled_as_the_disk_spells_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(
            root.join("elm.json"),
            r#"{ "source-directories": ["src", "GEN"] }"#,
        )
        .unwrap();
        let mut workspace = Workspace::new(root.clone());
        workspace.initialize().unwrap();
        // Nothing is there yet to say how the name is spelled
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), root.join("GEN")]
        );

        // A build writes its generated code into "gen"
        fs::create_dir(root.join("gen")).unwrap();
        let api = root.join("gen").join("Api.elm");
        write_settled(&api, "module Api exposing (..)\n");
        if !root.join("GEN").exists() {
            // This file system tells GEN from gen, and elm.json still names a directory that is not there
            return;
        }
        assert_eq!(workspace.take_disk_changes().changed, vec![api.clone()]);
        assert_eq!(
            workspace.source_dirs,
            vec![root.join("src"), root.join("gen")]
        );
        assert_eq!(
            workspace.module_name_at(&api).map_err(|e| e.to_string()),
            Ok("Api".to_string())
        );
    }

    #[test]
    fn test_a_source_directory_is_found_in_the_form_the_disk_keeps_its_accent_in() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        // The disk keeps the accent as a letter and a mark, and elm.json writes it as one letter
        let on_disk = root.join("co\u{301}digo");
        fs::create_dir(&on_disk).unwrap();
        write_settled(&on_disk.join("A.elm"), "module A exposing (..)\n");
        fs::write(
            root.join("elm.json"),
            "{ \"source-directories\": [\"c\u{f3}digo\"] }",
        )
        .unwrap();
        if !root.join("c\u{f3}digo").exists() {
            // This file system tells the two forms apart, and elm.json names a directory that is not there
            return;
        }
        let mut workspace = Workspace::new(root.to_path_buf());
        workspace.initialize().unwrap();

        assert_eq!(workspace.source_dirs, vec![on_disk.clone()]);
        assert_eq!(
            workspace.modules.get("A").map(|module| module.path.clone()),
            Some(on_disk.join("A.elm"))
        );
    }

    #[test]
    fn test_elm_json_counts_as_changed_when_it_reads_differently() {
        let (temp_dir, workspace) = project(&[]);
        let elm_json = temp_dir.path().join("elm.json");
        assert!(!workspace.elm_json_changed());

        // Written again with the same text, which only moves its modification time
        fs::write(&elm_json, r#"{ "source-directories": ["src"] }"#).unwrap();
        assert!(!workspace.elm_json_changed());

        fs::write(&elm_json, r#"{ "source-directories": ["src", "lib"] }"#).unwrap();
        assert!(workspace.elm_json_changed());
        fs::remove_file(&elm_json).unwrap();
        assert!(workspace.elm_json_changed());
    }

    #[test]
    fn test_an_elm_json_that_is_there_and_cannot_be_read_is_an_error() {
        let (temp_dir, mut workspace) = project(&[]);
        let elm_json = temp_dir.path().join("elm.json");

        // Not text. Reading it fails as it does without read permission.
        fs::write(&elm_json, [0xff, 0xfe]).unwrap();
        assert!(workspace.elm_json_changed());
        let error = workspace.initialize().unwrap_err();
        assert_eq!(error.to_string(), "stream did not contain valid UTF-8");

        // A project without elm.json is a different matter: its modules are taken to be in src
        fs::remove_file(&elm_json).unwrap();
        workspace.initialize().unwrap();
        assert!(!workspace.elm_json_changed());
    }

    #[test]
    fn test_a_package_keeps_its_modules_in_src() {
        let temp_dir = TempDir::new().unwrap();
        let a = temp_dir.path().join("src").join("A.elm");
        // A package's elm.json has no source-directories
        fs::write(temp_dir.path().join("elm.json"), r#"{ "type": "package" }"#).unwrap();
        let mut workspace = Workspace::new(temp_dir.path().to_path_buf());
        workspace.initialize().unwrap();

        // src need not be there when the server starts
        fs::create_dir(a.parent().unwrap()).unwrap();
        write_settled(&a, "module A exposing (..)\n");
        assert_eq!(
            workspace.take_disk_changes(),
            DiskChanges {
                changed: vec![a],
                deleted: vec![]
            }
        );
    }
}
