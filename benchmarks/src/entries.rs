//! Finds what a check command can compile besides. A target counts only where the command
//! compiles every file that the change can break, so what it leaves out costs targets.

use serde_json::json;
use std::collections::HashSet;

use crate::checkout::Checkout;
use crate::elm::Module;
use crate::plan::{named, survey};

/// Adds the modules that nothing imports to the check command, each where the build succeeds
/// with it, and prints the command for the config. Test modules need another one.
pub fn find(checkout: &Checkout) -> Result<(), String> {
    let codebase = checkout.codebase;
    let (project, compiled) = survey(checkout)?;
    let is_test = |module: &Module| module.file.starts_with("tests/");
    let others = project.modules.iter().filter(|it| !is_test(it));
    let imports = others.flat_map(|module| &module.imports);
    let imported: HashSet<&String> = imports.map(|import| &import.module).collect();
    let mut check = codebase.check.clone();
    let last = named(&check, &project).iter().rposition(Option::is_some);
    let mut end = last.map_or(check.len(), |last| last + 1);
    for (place, module) in project.modules.iter().enumerate() {
        if compiled.contains(&place) || is_test(module) || imported.contains(&module.name) {
            continue;
        }
        let mut wider = check.clone();
        wider.insert(end, module.file.clone());
        if checkout.build(&wider)?.problem().is_none() {
            (check, end) = (wider, end + 1);
        }
    }
    let (label, some, all) = (&codebase.label, compiled.len(), project.modules.len());
    println!("{label}: the check command compiles {some} of {all} modules");
    println!("\"check\": {}", json!(check));
    Ok(())
}
