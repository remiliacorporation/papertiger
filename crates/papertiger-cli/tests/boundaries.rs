//! Automated architectural boundary ratchet enforcing workspace dependency and hygiene rules.
//!
//! Enforces `.config/boundaries` crate roles, dependency direction, zero forbidden external crates,
//! `#![forbid(unsafe_code)]`, zero `dbg!`/`todo!`/`unimplemented!` in production sources,
//! and byte-identical root `AGENTS.md` / `CLAUDE.md` under 32 KiB.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn parse_boundaries(root: &Path) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let text = std::fs::read_to_string(root.join(".config/boundaries"))
        .expect("missing .config/boundaries");
    let mut roles = BTreeMap::new();
    let mut forbidden = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        match parts.as_slice() {
            ["crate", name, role] => {
                roles.insert((*name).to_owned(), (*role).to_owned());
            }
            ["forbid-ext", dep] => {
                forbidden.insert((*dep).to_owned());
            }
            other => panic!("unrecognized .config/boundaries directive: {other:?}"),
        }
    }
    (roles, forbidden)
}

#[test]
fn workspace_obeys_boundaries_and_forbids_bloat_dependencies() {
    let root = workspace_root();
    let (roles, forbidden) = parse_boundaries(&root);

    let out = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .current_dir(&root)
        .output()
        .expect("cargo metadata must run");
    assert!(out.status.success(), "cargo metadata failed");
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();

    let packages = meta["packages"].as_array().unwrap();
    let workspace_ids: BTreeSet<String> = meta["workspace_members"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();

    let mut ws_names = BTreeSet::new();
    for pkg in packages {
        let name = pkg["name"].as_str().unwrap();
        let id = pkg["id"].as_str().unwrap();
        if !workspace_ids.contains(id) {
            assert!(
                !forbidden.contains(name),
                "forbidden external crate '{name}' appeared in Cargo workspace dependency graph!"
            );
            continue;
        }

        ws_names.insert(name.to_owned());
        let role = roles
            .get(name)
            .unwrap_or_else(|| panic!("workspace crate '{name}' missing from .config/boundaries"));

        let deps = pkg["dependencies"].as_array().unwrap();
        for dep in deps {
            let dep_name = dep["name"].as_str().unwrap();
            let dep_kind = dep["kind"].as_str(); // None = normal dep
            if dep_kind.is_some() {
                continue;
            }
            if let Some(dep_role) = roles.get(dep_name) {
                match role.as_str() {
                    "core" => panic!(
                        "core crate '{name}' must not depend on workspace crate '{dep_name}'"
                    ),
                    "store" => assert_eq!(
                        dep_role, "core",
                        "store crate '{name}' may depend only on core, found '{dep_name}' ({dep_role})"
                    ),
                    "adapter" => assert!(
                        matches!(dep_role.as_str(), "core" | "store"),
                        "adapter crate '{name}' may depend only on core/store, found '{dep_name}' ({dep_role})"
                    ),
                    "verbs" => assert!(
                        matches!(dep_role.as_str(), "core" | "store" | "adapter"),
                        "verbs crate '{name}' must not depend on '{dep_name}' ({dep_role})"
                    ),
                    "transport" => assert!(
                        matches!(dep_role.as_str(), "core" | "verbs"),
                        "transport crate '{name}' may depend only on core/verbs, found '{dep_name}' ({dep_role})"
                    ),
                    "bin" => {}
                    other => panic!("unknown role '{other}'"),
                }
            } else if role == "core" {
                assert!(
                    matches!(dep_name, "serde" | "serde_json"),
                    "core crate '{name}' has unexpected external dep '{dep_name}'"
                );
            }
        }
    }

    for declared in roles.keys() {
        assert!(
            ws_names.contains(declared),
            "crate '{declared}' declared in .config/boundaries is not a workspace member"
        );
    }
}

#[test]
fn all_crates_forbid_unsafe_and_production_code_has_no_placeholders() {
    let root = workspace_root();
    let crates_dir = root.join("crates");
    for entry in std::fs::read_dir(&crates_dir).unwrap() {
        let crate_path = entry.unwrap().path();
        if !crate_path.is_dir() {
            continue;
        }
        let src_dir = crate_path.join("src");
        let entry_file = if src_dir.join("lib.rs").is_file() {
            src_dir.join("lib.rs")
        } else {
            src_dir.join("main.rs")
        };
        let entry_src = std::fs::read_to_string(&entry_file).unwrap();
        assert!(
            entry_src.contains("#![forbid(unsafe_code)]"),
            "{} must declare #![forbid(unsafe_code)]",
            entry_file.display()
        );

        for file in std::fs::read_dir(&src_dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let prod_part = text.split("#[cfg(test)]").next().unwrap_or(&text);
            for banned in ["dbg!(", "todo!(", "unimplemented!("] {
                assert!(
                    !prod_part.contains(banned),
                    "production source {} contains banned macro '{banned}'",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn agents_and_claude_docs_stay_identical_and_under_32kib() {
    let root = workspace_root();
    let agents = std::fs::read(root.join("AGENTS.md")).expect("AGENTS.md must exist");
    let claude = std::fs::read(root.join("CLAUDE.md")).expect("CLAUDE.md must exist");
    assert_eq!(
        agents, claude,
        "AGENTS.md and CLAUDE.md must stay byte-identical"
    );
    assert!(
        agents.len() < 32 * 1024,
        "AGENTS.md exceeds 32 KiB ({} B)",
        agents.len()
    );
}
