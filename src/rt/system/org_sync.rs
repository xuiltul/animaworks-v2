//! v1 `core/org/org_sync.py` 37-198: `sync_org_structure`, run once at server startup
//! (`server/app.py` 521-527, after the animas start and before the gateways).
//!
//! `status.json` / IDENTITY.md are the source of truth for each anima's supervisor and
//! company; this copies them into `config.json` and prunes entries with no directory.
use crate::rt::config::{AnimaModelConfig, update_config_at};
use crate::rt::mcp::surface::read_anima_supervisor;
use crate::rt::prompt::readers::read_anima_company;
use indexmap::IndexMap;
use std::collections::HashSet;
use std::path::Path;

/// v1 `_detect_circular_references`.
pub(crate) fn detect_circular_references(
    relationships: &IndexMap<String, Option<String>>,
) -> Vec<Vec<String>> {
    let mut cycles = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    for start in relationships.keys() {
        if visited.contains(start) {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut path_set: HashSet<String> = HashSet::new();
        let mut current: Option<String> = Some(start.clone());
        while let Some(name) = current.clone() {
            if visited.contains(&name) {
                break;
            }
            if path_set.contains(&name) {
                let cycle_start = path.iter().position(|p| *p == name).unwrap_or(0);
                cycles.push(path[cycle_start..].to_vec());
                break;
            }
            path.push(name.clone());
            path_set.insert(name.clone());
            current = relationships.get(&name).cloned().flatten();
        }
        visited.extend(path_set);
    }
    cycles
}

/// v1 `sync_org_structure(animas_dir, config_path)`. Returns `{name: supervisor}` for every
/// discovered anima, like v1. Errors from the config write are returned for the caller to log
/// (v1 logs them at the call site and carries on).
pub fn sync_org_structure(
    animas_dir: &Path,
    config_path: &Path,
) -> anyhow::Result<IndexMap<String, Option<String>>> {
    if !animas_dir.is_dir() {
        return Ok(IndexMap::new());
    }

    // Phase 1: `sorted(animas_dir.iterdir())`, dirs with IDENTITY.md only.
    let mut entries: Vec<String> = std::fs::read_dir(animas_dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    entries.sort();
    let mut discovered: IndexMap<String, Option<String>> = IndexMap::new();
    let mut companies: IndexMap<String, Option<String>> = IndexMap::new();
    for name in entries {
        let anima_dir = animas_dir.join(&name);
        if !anima_dir.is_dir() || !anima_dir.join("IDENTITY.md").exists() {
            continue;
        }
        discovered.insert(name.clone(), read_anima_supervisor(&anima_dir));
        companies.insert(name, read_anima_company(&anima_dir));
    }
    if discovered.is_empty() {
        return Ok(discovered);
    }
    eprintln!("Org sync: discovered {} animas from disk", discovered.len());

    // Phase 2: circular references.
    let mut circular: HashSet<String> = HashSet::new();
    for cycle in detect_circular_references(&discovered) {
        eprintln!(
            "Org sync: circular supervisor reference detected: {} -> {}",
            cycle.join(" -> "),
            cycle[0]
        );
        circular.extend(cycle);
    }

    // Phases 3 and 4, in one config update (v1 `update_config(reconcile_config, path)`).
    let mut changed = false;
    update_config_at(config_path, |config| {
        for (name, disk_supervisor) in &discovered {
            if circular.contains(name) {
                eprintln!("Org sync: skipping {name} due to circular reference");
                continue;
            }
            let disk_company = companies.get(name).cloned().flatten();
            let Some(existing) = config.animas.get_mut(name) else {
                config.animas.insert(
                    name.clone(),
                    AnimaModelConfig {
                        supervisor: disk_supervisor.clone(),
                        company: disk_company,
                        ..AnimaModelConfig::default()
                    },
                );
                changed = true;
                continue;
            };
            if existing.supervisor != *disk_supervisor {
                existing.supervisor = disk_supervisor.clone();
                changed = true;
            }
            if existing.company != disk_company {
                existing.company = disk_company;
                changed = true;
            }
        }
        let names: Vec<String> = config.animas.keys().cloned().collect();
        for name in names {
            if discovered.contains_key(&name) {
                continue;
            }
            if !animas_dir.join(&name).is_dir() {
                config.animas.shift_remove(&name);
                changed = true;
                eprintln!("Org sync: pruned config entry '{name}' (no directory on disk)");
            }
        }
        Ok(())
    })?;
    if changed {
        eprintln!("Org sync: config.json updated");
    }
    Ok(discovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn rel(pairs: &[(&str, Option<&str>)]) -> IndexMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
            .collect()
    }

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let target = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    #[test]
    fn org_sync_golden() {
        let fixture_root =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/org_sync");
        let cases = [
            "add",
            "update",
            "unchanged",
            "prune",
            "cycle",
            "non-dir",
            "empty",
            "company",
            "unknown",
        ];
        for case in cases {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().join(case);
            copy_tree(&fixture_root.join("seed").join(case), &data);
            let config_path = data.join("config.json");
            let animas_dir = data.join("animas");

            let result = sync_org_structure(&animas_dir, &config_path).unwrap();

            let expected_dir = fixture_root.join("expected").join(case);
            let expected_config = fs::read_to_string(expected_dir.join("config.json")).unwrap();
            let actual_config = fs::read_to_string(&config_path).unwrap();
            assert_eq!(
                actual_config, expected_config,
                "config.json mismatch for case {case}"
            );

            let expected_result: IndexMap<String, Option<String>> = serde_json::from_str(
                &fs::read_to_string(expected_dir.join("result.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(result, expected_result, "result mismatch for case {case}");
        }
    }

    #[test]
    fn circular_references_match_v1_walk() {
        let cycles = detect_circular_references(&rel(&[
            ("a", Some("b")),
            ("b", Some("c")),
            ("c", Some("a")),
            ("d", Some("a")),
            ("e", None),
            ("f", Some("f")),
        ]));
        assert_eq!(
            cycles,
            vec![
                vec!["a".to_string(), "b".into(), "c".into()],
                vec!["f".to_string()],
            ]
        );
        assert!(detect_circular_references(&rel(&[("x", Some("y"))])).is_empty());
    }
}
