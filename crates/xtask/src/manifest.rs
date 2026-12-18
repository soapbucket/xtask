//! Checks over crate manifests: one declaration per dependency and bounded test binaries.

const DEP_SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// One dependency declaration read from a crate manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepEntry {
    /// Section name, such as `dependencies` or `target.cfg(unix).dependencies`.
    pub section: String,
    /// Local dependency key as written in the manifest.
    pub local: String,
    /// Optional renamed package name from `package = "..."`.
    pub package: Option<String>,
    /// Whether the dependency declares a `path = "..."`.
    pub path: bool,
    /// Whether the dependency declares `workspace = true`.
    pub workspace: bool,
    /// Optional version requirement string.
    pub version: Option<String>,
}

fn push_section_deps(
    section: &str,
    table: &toml::Table,
    out: &mut Vec<DepEntry>,
) -> Result<(), String> {
    for (local, value) in table {
        if let Some(version) = value.as_str() {
            out.push(DepEntry {
                section: section.to_owned(),
                local: local.clone(),
                package: None,
                path: false,
                workspace: false,
                version: Some(version.to_owned()),
            });
            continue;
        }
        let Some(dep) = value.as_table() else {
            return Err(format!(
                "{section}.{local} must be a string or table, got {}",
                value.type_str()
            ));
        };
        let package = match dep.get("package") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| {
                        format!(
                            "{section}.{local}.package must be a string, got {}",
                            v.type_str()
                        )
                    })?
                    .to_owned(),
            ),
        };
        let path = match dep.get("path") {
            None => false,
            Some(v) => {
                if !v.is_str() {
                    return Err(format!(
                        "{section}.{local}.path must be a string, got {}",
                        v.type_str()
                    ));
                }
                true
            }
        };
        let workspace = match dep.get("workspace") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                format!(
                    "{section}.{local}.workspace must be a boolean, got {}",
                    v.type_str()
                )
            })?,
        };
        let version = match dep.get("version") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| {
                        format!(
                            "{section}.{local}.version must be a string, got {}",
                            v.type_str()
                        )
                    })?
                    .to_owned(),
            ),
        };
        out.push(DepEntry {
            section: section.to_owned(),
            local: local.clone(),
            package,
            path,
            workspace,
            version,
        });
    }
    Ok(())
}

/// Walks top-level `dependencies`, `dev-dependencies`, `build-dependencies`, and every
/// `target.<cfg>.<kind>` dependency table in `table`.
///
/// # Errors
///
/// Returns a message naming the offending key when a dependency section, `target` table, or
/// dependency field has an unexpected TOML value type.
pub fn dep_tables(table: &toml::Table) -> Result<Vec<DepEntry>, String> {
    let mut out = Vec::new();
    for kind in DEP_SECTIONS {
        if let Some(value) = table.get(kind) {
            let deps = value
                .as_table()
                .ok_or_else(|| format!("{kind} must be a table, got {}", value.type_str()))?;
            push_section_deps(kind, deps, &mut out)?;
        }
    }
    if let Some(target_value) = table.get("target") {
        let targets = target_value
            .as_table()
            .ok_or_else(|| format!("target must be a table, got {}", target_value.type_str()))?;
        for (cfg, cfg_value) in targets {
            let cfg_table = cfg_value.as_table().ok_or_else(|| {
                format!("target.{cfg} must be a table, got {}", cfg_value.type_str())
            })?;
            for kind in DEP_SECTIONS {
                if let Some(value) = cfg_table.get(kind) {
                    let section = format!("target.{cfg}.{kind}");
                    let deps = value.as_table().ok_or_else(|| {
                        format!("{section} must be a table, got {}", value.type_str())
                    })?;
                    push_section_deps(&section, deps, &mut out)?;
                }
            }
        }
    }
    Ok(out)
}

/// Returns one message per dependency that does not use `workspace = true` or a `path`.
///
/// # Errors
///
/// Returns a message when `manifest` is not valid TOML or contains a dependency entry with an
/// unexpected TOML value type.
pub fn undeclared_dependencies(manifest: &str) -> Result<Vec<String>, String> {
    let table: toml::Table =
        toml::from_str(manifest).map_err(|e| format!("cannot parse Cargo.toml: {e}"))?;
    let entries = dep_tables(&table)?;
    Ok(entries
        .into_iter()
        .filter(|e| !e.workspace && !e.path)
        .map(|e| {
            let value = e
                .version
                .as_deref()
                .map_or_else(|| "{ ... }".to_owned(), |v| format!("{v:?}"));
            format!(
                "{}: {} = {} (use {{ workspace = true }})",
                e.section, e.local, value
            )
        })
        .collect())
}

fn has_bool(table: &toml::Table, section: &str, key: &str, want: bool) -> bool {
    table
        .get(section)
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get(key))
        .and_then(toml::Value::as_bool)
        == Some(want)
}

/// Returns true when the manifest inherits the workspace lints; a manifest that does not parse
/// returns false, so the caller reports it as not inheriting.
#[must_use]
pub fn inherits_lints(manifest: &str) -> bool {
    crate::parse_table("Cargo.toml", manifest)
        .is_ok_and(|table| has_bool(&table, "lints", "workspace", true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planted_versioned_dependency_is_reported() {
        let planted = "[dependencies]\nserde = \"1\"\nsprout = { path = \"../sprout\" }\nok = { workspace = true }\n";
        let found = undeclared_dependencies(planted).unwrap();
        assert_eq!(
            found,
            vec!["dependencies: serde = \"1\" (use { workspace = true })"]
        );
    }

    #[test]
    fn target_specific_sections_are_checked() {
        let planted = "[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n";
        assert_eq!(
            undeclared_dependencies(planted).unwrap(),
            vec!["target.cfg(unix).dependencies: libc = \"0.2\" (use { workspace = true })"]
        );
    }

    #[test]
    fn table_form_dependency_is_reported() {
        let planted = "[dependencies.serde]\nversion = \"1\"\n";
        let found = undeclared_dependencies(planted).unwrap();
        assert_eq!(
            found,
            vec!["dependencies: serde = \"1\" (use { workspace = true })"]
        );
    }

    #[test]
    fn target_dev_and_build_table_forms_are_reported() {
        let target = "[target.'cfg(unix)'.dependencies.libc]\nversion = \"0.2\"\n";
        assert_eq!(
            undeclared_dependencies(target).unwrap(),
            vec!["target.cfg(unix).dependencies: libc = \"0.2\" (use { workspace = true })"]
        );
        let dev = "[dev-dependencies.x]\nversion = \"1\"\n";
        assert_eq!(
            undeclared_dependencies(dev).unwrap(),
            vec!["dev-dependencies: x = \"1\" (use { workspace = true })"]
        );
        let build = "[build-dependencies.x]\nversion = \"1\"\n";
        assert_eq!(
            undeclared_dependencies(build).unwrap(),
            vec!["build-dependencies: x = \"1\" (use { workspace = true })"]
        );
    }

    #[test]
    fn renamed_dependency_reports_versioned_and_accepts_path() {
        let planted = "[dependencies]\nfoo = { package = \"serde\", version = \"1\" }\nbar = { package = \"sprout\", path = \"../sprout\" }\n";
        let found = undeclared_dependencies(planted).unwrap();
        assert_eq!(
            found,
            vec!["dependencies: foo = \"1\" (use { workspace = true })"]
        );
    }

    #[test]
    fn dotted_and_table_workspace_forms_are_accepted() {
        let ok =
            "[dependencies]\nserde.workspace = true\n\n[dependencies.bytes]\nworkspace = true\n";
        assert_eq!(undeclared_dependencies(ok).unwrap(), Vec::<String>::new());
        let false_ws = "[dependencies]\nserde.workspace = false\n";
        assert_eq!(
            undeclared_dependencies(false_ws).unwrap(),
            vec!["dependencies: serde = { ... } (use { workspace = true })"]
        );
    }

    #[test]
    fn malformed_manifest_returns_error() {
        let err = undeclared_dependencies("[dependencies\nserde = \"1\"\n").unwrap_err();
        assert!(err.starts_with("cannot parse Cargo.toml: "), "{err}");

        for (manifest, key) in [
            ("dependencies = 3\n", "dependencies"),
            ("target = 3\n", "target"),
            ("[target]\n'cfg(unix)' = 3\n", "target.cfg(unix)"),
            (
                "[target.'cfg(unix)']\ndependencies = 3\n",
                "target.cfg(unix).dependencies",
            ),
            ("[dependencies]\nserde = 3\n", "dependencies.serde"),
            (
                "[dependencies.serde]\npackage = 3\n",
                "dependencies.serde.package",
            ),
            (
                "[dependencies.serde]\npath = 3\n",
                "dependencies.serde.path",
            ),
            (
                "[dependencies.serde]\nworkspace = \"true\"\n",
                "dependencies.serde.workspace",
            ),
            (
                "[dependencies.serde]\nversion = 1\n",
                "dependencies.serde.version",
            ),
        ] {
            let err = undeclared_dependencies(manifest).unwrap_err();
            assert!(err.contains(key), "{manifest}: {err}");
        }
    }

    #[test]
    fn dep_tables_extracts_entry_fields() {
        let manifest = "\
[dependencies]
a = \"1\"
b = { package = \"sprout\", path = \"../sprout\" }
c.workspace = true

[dev-dependencies.d]
package = \"serde\"
version = \"2\"

[build-dependencies.e]
workspace = true

[target.'cfg(unix)'.dependencies.libc]
version = \"0.2\"
";
        let table: toml::Table = toml::from_str(manifest).unwrap();
        let entries = dep_tables(&table).unwrap();
        assert_eq!(
            entries,
            vec![
                DepEntry {
                    section: "dependencies".to_owned(),
                    local: "a".to_owned(),
                    package: None,
                    path: false,
                    workspace: false,
                    version: Some("1".to_owned()),
                },
                DepEntry {
                    section: "dependencies".to_owned(),
                    local: "b".to_owned(),
                    package: Some("sprout".to_owned()),
                    path: true,
                    workspace: false,
                    version: None,
                },
                DepEntry {
                    section: "dependencies".to_owned(),
                    local: "c".to_owned(),
                    package: None,
                    path: false,
                    workspace: true,
                    version: None,
                },
                DepEntry {
                    section: "dev-dependencies".to_owned(),
                    local: "d".to_owned(),
                    package: Some("serde".to_owned()),
                    path: false,
                    workspace: false,
                    version: Some("2".to_owned()),
                },
                DepEntry {
                    section: "build-dependencies".to_owned(),
                    local: "e".to_owned(),
                    package: None,
                    path: false,
                    workspace: true,
                    version: None,
                },
                DepEntry {
                    section: "target.cfg(unix).dependencies".to_owned(),
                    local: "libc".to_owned(),
                    package: None,
                    path: false,
                    workspace: false,
                    version: Some("0.2".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn wrong_type_package_and_lints_keys_are_refused() {
        assert!(!inherits_lints("[lints]\nworkspace = \"true\"\n"));
        assert!(inherits_lints("[lints]\nworkspace = true\n"));
    }
}
