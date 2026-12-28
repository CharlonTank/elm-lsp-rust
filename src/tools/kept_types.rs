//! What the agent has to know about a refactoring that changes a type whose
//! values Lamdera keeps or sends

use std::path::Path;

use crate::command_line::own_path;
use crate::failure::{refused, Outcome};
use crate::service::Service;
use crate::workspace::{KeptType, KeptTypeEffect};

/// The most types that are named
const TYPES: usize = 5;

fn describe(type_: &KeptType) -> String {
    let KeptType {
        module,
        name,
        reached_from,
        effect,
    } = type_;
    let from = match name == reached_from {
        true => String::new(),
        false => format!(" (from {reached_from})"),
    };
    let name = format!("{module}.{name}{from}");
    match effect {
        KeptTypeEffect::Migration => format!("{name} needs a migration"),
        KeptTypeEffect::Reorder {
            old_name,
            new_name,
            old_place,
            new_place,
        } => format!(
            "in {name}, {old_name} was number {old_place} in the order of the names and {new_name} is number {new_place}"
        ),
    }
}

/// What to say about a change that affects the values of these types, which can be
/// nothing. A refusal where the project takes no such change.
pub(crate) fn warning_about(kept: &[KeptType], service: &Service, root: &Path) -> Outcome<String> {
    let is_moved = |type_: &&KeptType| matches!(type_.effect, KeptTypeEffect::Reorder { .. });
    let is_guarded = service.guards(root);
    // lamdera check tells of a migration by itself
    let told = kept.iter().filter(|type_| is_guarded || is_moved(type_));
    let told: Vec<String> = told.map(describe).collect();
    if told.is_empty() {
        return Ok(String::new());
    }
    let types = told.join("; ");
    let types = match told.len() > TYPES {
        true => format!("{}; {} more", told[..TYPES].join("; "), told.len() - TYPES),
        false => types,
    };
    let danger = match kept.iter().any(|type_| is_moved(&type_)) {
        true => " Lamdera stores variants and fields by their place in that order, and lamdera check can miss such a change: \
                 values stored before the deploy are then read as others. A name that keeps the place is safe.",
        false => "",
    };
    if is_guarded {
        return refused(format!(
            "No file was changed. Lamdera keeps or sends the values of what this changes: {types}.{danger} \
             Once this is decided, make the change with {}",
            own_path().display()
        ));
    }
    Ok(format!("\nWARNING, stored data: {types}.{danger}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Options;

    fn kept(name: &str, effect: KeptTypeEffect) -> KeptType {
        KeptType {
            module: "Types".to_string(),
            name: name.to_string(),
            reached_from: "BackendModel",
            effect,
        }
    }

    fn reordered() -> KeptTypeEffect {
        KeptTypeEffect::Reorder {
            old_name: "Zed".to_string(),
            new_name: "Alpha".to_string(),
            old_place: 3,
            new_place: 1,
        }
    }

    #[test]
    fn a_name_that_changes_its_place_is_told_and_a_migration_only_where_none_may_be_needed() {
        let root = Path::new("/work/app-2");
        let open = Service::new(Options::default());
        let migration = [kept("BackendModel", KeptTypeEffect::Migration)];
        assert_eq!(warning_about(&[], &open, root), Ok(String::new()));
        assert_eq!(warning_about(&migration, &open, root), Ok(String::new()));
        let told = warning_about(&[kept("Status", reordered())], &open, root).unwrap();
        assert!(
            told.starts_with("\nWARNING, stored data: in Types.Status (from BackendModel), Zed was number 3 in the order of the names and Alpha is number 1. Lamdera stores"),
            "{told}"
        );

        let guarded = Service::new(Options {
            no_migrations: vec!["/work/app".to_string()],
            ..Options::default()
        });
        let told = warning_about(&migration, &guarded, root).unwrap_err();
        assert!(
            told.to_string()
                .contains("what this changes: Types.BackendModel needs a migration. Once"),
            "{told}"
        );
        assert!(warning_about(&migration, &guarded, Path::new("/work/other")).is_ok());
        let many: Vec<KeptType> = (0..7)
            .map(|number| kept(&format!("T{number}"), KeptTypeEffect::Migration))
            .collect();
        let told = warning_about(&many, &guarded, root).unwrap_err();
        assert!(told
            .to_string()
            .contains("T4 (from BackendModel) needs a migration; 2 more. Once"));
    }
}
