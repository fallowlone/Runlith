//! Path-only ecosystem signals; no filesystem reads or command execution.
use super::Ecosystem;

fn manifest(file: &str) -> Option<Ecosystem> {
    Some(match file.to_ascii_lowercase().as_str() {
        "cargo.toml" | "cargo.lock" => Ecosystem::Cargo,
        "go.mod" | "go.sum" => Ecosystem::Go,
        "pyproject.toml" | "setup.py" | "setup.cfg" | "poetry.lock" | "uv.lock" | "pipfile"
        | "pipfile.lock" => Ecosystem::Python,
        "package.json" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "bun.lockb"
        | "bun.lock" => Ecosystem::Unknown,
        _ => return None,
    })
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn contains(directory: &str, path: &str) -> bool {
    directory.is_empty()
        || path
            .strip_prefix(directory)
            .is_some_and(|tail| tail.starts_with('/'))
}

pub(super) fn targets<P: AsRef<str>>(paths: &[P]) -> Vec<(Ecosystem, String)> {
    let mut targets = Vec::new();
    for path in paths {
        let (directory, file) = split(path.as_ref());
        let Some(mut ecosystem) = manifest(file) else {
            continue;
        };
        if ecosystem == Ecosystem::Unknown {
            let mut managers = Vec::new();
            let mut nearest = 0;
            for candidate in paths {
                let (parent, name) = split(candidate.as_ref());
                if parent != directory && !contains(parent, directory) {
                    continue;
                }
                let manager = match name.to_ascii_lowercase().as_str() {
                    "package-lock.json" => Ecosystem::Npm,
                    "pnpm-lock.yaml" => Ecosystem::Pnpm,
                    "yarn.lock" => Ecosystem::Yarn,
                    "bun.lock" | "bun.lockb" => Ecosystem::Bun,
                    _ => continue,
                };
                if parent.len() > nearest {
                    managers.clear();
                    nearest = parent.len();
                }
                if parent.len() == nearest && !managers.contains(&manager) {
                    managers.push(manager);
                }
            }
            if let [manager] = managers.as_slice() {
                ecosystem = *manager;
            }
        }
        let target = (ecosystem, directory.to_owned());
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    for path in paths {
        let file = split(path.as_ref()).1.to_ascii_lowercase();
        if manifest(&file).is_some() {
            continue;
        }
        let ecosystem = if file.ends_with(".rs") {
            Ecosystem::Cargo
        } else if file.ends_with(".go") {
            Ecosystem::Go
        } else if file.ends_with(".py") {
            Ecosystem::Python
        } else if [".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs"]
            .iter()
            .any(|extension| file.ends_with(extension))
        {
            Ecosystem::Unknown
        } else {
            continue;
        };
        if !targets.iter().any(|(kind, directory)| {
            (*kind == ecosystem
                || ecosystem == Ecosystem::Unknown
                    && matches!(
                        kind,
                        Ecosystem::Npm | Ecosystem::Pnpm | Ecosystem::Yarn | Ecosystem::Bun
                    ))
                && contains(directory, path.as_ref())
        }) {
            let target = (ecosystem, String::new());
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets.sort_by(|a, b| (a.0.as_str(), &a.1).cmp(&(b.0.as_str(), &b.1)));
    targets
}

pub(crate) fn detect_ecosystems<P: AsRef<str>>(paths: &[P]) -> Vec<Ecosystem> {
    let mut found = Vec::new();
    for (ecosystem, _) in targets(paths) {
        if !found.contains(&ecosystem) {
            found.push(ecosystem);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification_execution::validate_plan_commands;
    use crate::verification_levels::{plan_verification, RiskTier};

    #[test]
    fn code_only_and_mixed_changes_derive_every_supported_command() {
        for (paths, programs) in [
            (vec!["src/main.rs"], vec!["cargo"]),
            (vec!["main.go"], vec!["go"]),
            (vec!["main.py"], vec!["pytest"]),
            (
                vec!["main.py", "main.go", "src/main.rs", "src/lib.rs"],
                vec!["cargo", "go", "pytest"],
            ),
        ] {
            let mut plan = plan_verification(&paths, &[], RiskTier::Standard);
            assert_eq!(
                plan.commands
                    .iter()
                    .map(|c| c.program.as_str())
                    .collect::<Vec<_>>(),
                programs
            );
            validate_plan_commands(&plan).unwrap();
            plan.commands.pop();
            assert!(validate_plan_commands(&plan).is_err());
        }
    }

    #[test]
    fn javascript_manager_requires_unambiguous_lockfile() {
        for lockfile in [
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "package-lock.json",
        ] {
            let forward = detect_ecosystems(&["package.json", lockfile]);
            assert_eq!(forward, detect_ecosystems(&[lockfile, "package.json"]));
            assert_ne!(forward, vec![Ecosystem::Unknown]);
        }
        assert_eq!(
            detect_ecosystems(&["package.json"]),
            vec![Ecosystem::Unknown]
        );
        assert_eq!(
            detect_ecosystems(&["package.json", "yarn.lock", "pnpm-lock.yaml"]),
            vec![Ecosystem::Unknown]
        );
        assert!(plan_verification(&["src/main.ts"], &[], RiskTier::Standard)
            .commands
            .is_empty());
    }

    #[test]
    fn nested_manager_selection_and_source_grouping_are_order_independent() {
        let paths = [
            "pnpm-lock.yaml",
            "UI/package.json",
            "Rust/Cargo.toml",
            "Rust/src/lib.rs",
            "other.py",
        ];
        let mut reversed = paths;
        reversed.reverse();
        assert_eq!(targets(&paths), targets(&reversed));
        assert_eq!(
            targets(&paths),
            vec![
                (Ecosystem::Cargo, "Rust".to_owned()),
                (Ecosystem::Pnpm, String::new()),
                (Ecosystem::Pnpm, "UI".to_owned()),
                (Ecosystem::Python, String::new()),
            ]
        );
        assert_eq!(
            targets(&["pnpm-lock.yaml", "UI/package.json", "UI/yarn.lock"]),
            vec![
                (Ecosystem::Pnpm, String::new()),
                (Ecosystem::Yarn, "UI".to_owned()),
            ]
        );
    }

    #[test]
    fn incomplete_mixed_plans_cannot_report_success() {
        let unresolved =
            plan_verification(&["Cargo.toml", "package.json"], &[], RiskTier::Standard);
        assert!(validate_plan_commands(&unresolved).is_err());
        let source_only = plan_verification(&["main.rs", "main.ts"], &[], RiskTier::Standard);
        assert!(validate_plan_commands(&source_only).is_err());
        let mut downgraded = plan_verification(&["main.rs", "main.go"], &[], RiskTier::Standard);
        downgraded.ecosystem = Ecosystem::Cargo;
        downgraded.commands = super::super::derive_commands(Ecosystem::Cargo, downgraded.level);
        assert!(validate_plan_commands(&downgraded).is_err());
        let mut relocated = plan_verification(&["nested/Cargo.toml"], &[], RiskTier::Standard);
        relocated.commands[0].directory.clear();
        assert!(validate_plan_commands(&relocated).is_err());
    }

    #[test]
    fn mixed_manifests_do_not_drop_commands() {
        let plan = plan_verification(
            &["Cargo.toml", "go.mod", "pyproject.toml"],
            &[],
            RiskTier::Standard,
        );
        assert_eq!(plan.ecosystem, Ecosystem::Mixed);
        for program in ["cargo", "go", "pytest"] {
            assert!(plan
                .commands
                .iter()
                .any(|command| command.program == program));
        }
        validate_plan_commands(&plan).unwrap();
    }
}
