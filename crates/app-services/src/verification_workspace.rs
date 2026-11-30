//! Metadata-only package discovery for advisory verification in its leased worktree.
use std::io::ErrorKind;
use std::path::{Component, Path};

use crate::verification_levels::{derive_plan_commands, detect_ecosystem, VerificationPlan};

const JS_LOCKS: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

pub(super) fn discover(workspace: &Path, plan: &mut VerificationPlan) -> Result<(), &'static str> {
    let root = workspace
        .canonicalize()
        .map_err(|_| "verification workspace unavailable")?;
    for path in plan.scope.clone() {
        let relative = Path::new(&path);
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("invalid verification scope path");
        }
        let file = relative
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let extension = relative
            .extension()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let manifests: &[&str] = match (file, extension) {
            ("Cargo.toml" | "Cargo.lock", _) | (_, "rs") => &["Cargo.toml", "Cargo.lock"],
            ("go.mod" | "go.sum", _) | (_, "go") => &["go.mod", "go.sum"],
            (
                "pyproject.toml" | "setup.py" | "setup.cfg" | "poetry.lock" | "uv.lock" | "Pipfile"
                | "Pipfile.lock",
                _,
            )
            | (_, "py") => &[
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
                "poetry.lock",
                "uv.lock",
                "Pipfile",
                "Pipfile.lock",
            ],
            (
                "package.json" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "bun.lock"
                | "bun.lockb",
                _,
            )
            | (_, "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs") => &["package.json"],
            _ => continue,
        };
        let javascript = manifests == ["package.json"];
        let mut found_manifest = false;
        let mut found_lock = false;
        for parent in relative.parent().into_iter().flat_map(Path::ancestors) {
            // Inspect components from the authorized root before touching descendants.
            let mut directory = root.clone();
            let mut exists = true;
            for part in parent.components() {
                directory.push(part);
                match std::fs::symlink_metadata(&directory) {
                    Ok(metadata) if metadata.is_dir() => {}
                    Ok(_) => {
                        return Err("verification package directory is not a regular directory")
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        exists = false;
                        break;
                    }
                    Err(_) => return Err("verification package metadata unavailable"),
                }
            }
            if !exists {
                continue;
            }
            for names in [
                if found_manifest { &[][..] } else { manifests },
                if javascript && !found_lock {
                    JS_LOCKS
                } else {
                    &[][..]
                },
            ] {
                let mut found = false;
                for name in names {
                    match std::fs::symlink_metadata(directory.join(name)) {
                        Ok(metadata) if metadata.is_file() => {
                            let signal = parent
                                .join(name)
                                .to_str()
                                .ok_or("invalid package path")?
                                .to_owned();
                            if !plan.scope.contains(&signal) {
                                plan.scope.push(signal);
                            }
                            found = true;
                        }
                        Ok(_) => return Err("verification package signal is not a regular file"),
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(_) => return Err("verification package metadata unavailable"),
                    }
                }
                if names == manifests {
                    found_manifest |= found;
                }
                if names == JS_LOCKS {
                    found_lock |= found;
                }
            }
            if found_manifest && (!javascript || found_lock) {
                break;
            }
        }
    }
    // Discovery supplies ecosystem/cwd evidence, never raises the change's risk level.
    plan.ecosystem = detect_ecosystem(&plan.scope);
    plan.commands = derive_plan_commands(plan);
    Ok(())
}
