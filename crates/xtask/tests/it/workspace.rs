//! Workspace layout, lint tables, toolchain pin, supply-chain config and hygiene files.

use std::path::Path;

use xtask::manifest;

use super::{cargo, crate_dirs, root};

/// This repository's root: the hygiene rules here hold for its workspace.
fn roots() -> Vec<std::path::PathBuf> {
    vec![root()]
}

/// Parses `text` as TOML; an error names `file`.
fn parse_toml(file: &str, text: &str) -> Result<toml::Table, String> {
    toml::from_str(text).map_err(|e| format!("{file}: {e}"))
}

/// The value at the dotted `path` below `table`, if every step exists.
fn at<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(table.get(*first)?, |value, key| value.get(*key))
}

fn run_output(mut command: std::process::Command) -> Result<std::process::Output, String> {
    let out = command.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!(
            "exit {}: {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

fn run_ok(command: std::process::Command) -> Result<String, String> {
    let out = run_output(command)?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

fn run_stdout(command: std::process::Command) -> Result<String, String> {
    let out = run_output(command)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn run_stdout_drops_lock_wait_stderr() -> Result<(), String> {
    let lock_wait = || {
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "echo '{\"ok\":1}'; echo '    Blocking waiting for file lock' >&2",
        ]);
        command
    };
    let stdout = run_stdout(lock_wait())?;
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|e| format!("run_stdout parse failed: {e}"))?;
    assert_eq!(parsed, serde_json::json!({"ok": 1}));

    let joined = run_ok(lock_wait())?;
    assert!(
        joined.contains("Blocking waiting for file lock"),
        "{joined}"
    );
    let parse_err = serde_json::from_str::<serde_json::Value>(&joined)
        .expect_err("joined stdout and lock-wait stderr must fail JSON parse")
        .to_string();
    assert!(
        parse_err.contains("trailing characters at line 2 column 5"),
        "{parse_err}"
    );

    let mut failing = std::process::Command::new("sh");
    failing.args([
        "-c",
        "echo 'partial-stdout'; echo '    Blocking waiting for file lock' >&2; exit 7",
    ]);
    let err = run_stdout(failing).expect_err("non-zero exit must return Err");
    assert!(err.contains("exit "), "{err}");
    assert!(err.contains("partial-stdout"), "{err}");
    assert!(err.contains("Blocking waiting for file lock"), "{err}");
    Ok(())
}

#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn write_fixture(base: &Path, relative: &str, text: &str) -> Result<(), String> {
    let path = base.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, text).map_err(|e| e.to_string())
}

fn write_exec(base: &Path, relative: &str, text: &str) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::PermissionsExt as _;
    write_fixture(base, relative, text)?;
    let path = base.join(relative);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    Ok(path)
}

fn cargo_tree(program: &Path, root_dir: &Path, package: &str) -> Result<String, String> {
    let mut command = std::process::Command::new(program);
    command
        .args([
            "tree", "-p", package, "-e", "normal", "--prefix", "none", "--locked",
        ])
        .current_dir(root_dir);
    run_stdout(command)
}

fn check_xtask_tree(program: &Path, root_dir: &Path) -> Result<(), String> {
    let tree = cargo_tree(program, root_dir, "xtask")?;
    let members: Vec<&str> = tree
        .lines()
        .filter(|line| {
            line.contains("/crates/")
                && !line.starts_with("xtask ")
                && !line.starts_with("gatekit ")
        })
        .collect();
    if !members.is_empty() {
        return Err(format!("xtask depends on workspace crates: {members:?}"));
    }
    if !tree.starts_with("xtask ") {
        return Err(format!("unexpected cargo tree output: {tree}"));
    }
    if tree
        .lines()
        .filter(|line| line.starts_with("gatekit "))
        .count()
        != 1
    {
        return Err(format!("expected one gatekit line: {tree}"));
    }
    Ok(())
}

fn check_gatekit_tree(program: &Path, root_dir: &Path) -> Result<(), String> {
    let tree = cargo_tree(program, root_dir, "gatekit")?;
    if !tree.starts_with("gatekit ") {
        return Err(format!("unexpected cargo tree output: {tree}"));
    }
    if tree.lines().skip(1).any(|line| line.contains("/crates/")) {
        return Err(format!("gatekit depends on workspace crates: {tree}"));
    }
    Ok(())
}

fn check_e2e_tree(program: &Path, root_dir: &Path) -> Result<(), String> {
    let tree = cargo_tree(program, root_dir, "ember")?;
    if tree.lines().any(|line| line.starts_with("xtask ")) {
        return Err(format!("ember depends on xtask: {tree}"));
    }
    Ok(())
}

fn tree_package_features(
    tree: &str,
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    let mut out: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    for raw in tree.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('[') {
            continue;
        }
        let (pkg_part, feat_part) = raw
            .split_once('\t')
            .ok_or_else(|| format!("missing tab in cargo tree --format line: {raw:?}"))?;
        let name = pkg_part
            .split_whitespace()
            .next()
            .ok_or_else(|| format!("missing package name in cargo tree line: {raw:?}"))?;
        let features = out.entry(name.to_owned()).or_default();
        let cleaned = feat_part.trim().trim_end_matches("(*)").trim();
        for feature in cleaned.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            features.insert(feature.to_owned());
        }
    }
    Ok(out)
}

fn cargo_bin() -> std::path::PathBuf {
    std::env::var_os("CARGO").map_or_else(
        || std::path::PathBuf::from("cargo"),
        std::path::PathBuf::from,
    )
}

/// #3101: the gate runner builds without any workspace crate, so an edit to the workspace
/// never rebuilds it and a compile error in the workspace cannot stop the gate from reporting a step.
#[test]
fn xtask_depends_on_no_workspace_crate() -> Result<(), String> {
    check_xtask_tree(&cargo_bin(), &root())
}

#[test]
fn gatekit_depends_on_no_workspace_crate() -> Result<(), String> {
    check_gatekit_tree(&cargo_bin(), &root())
}

#[test]
fn cargo_tree_feature_parser_matches_exact_packages_and_dedup_markers() -> Result<(), String> {
    let sample = "\
ivy v0.0.0 (/ws/crates/ivy)\t
[dev-dependencies]
ember v0.0.0 (/ws/crates/ember)\t
node-helper v0.1.0 (/ws/crates/node-helper)\tfoo,bar (*)
ember v0.0.0 (/ws/crates/ember)\t (*)
";
    let feats = tree_package_features(sample)?;
    assert_eq!(feats.get("ember"), Some(&std::collections::BTreeSet::new()));
    assert_eq!(
        feats.get("node-helper"),
        Some(&["bar", "foo"].into_iter().map(str::to_owned).collect())
    );
    assert!(!feats.contains_key("nimbus"));
    Ok(())
}

/// #3881: Cargo warnings or lock-wait chatter on stderr (including paths under `/crates/` or
/// lines starting with `xtask `) must not cause false failures in the three `cargo tree` checks.
#[test]
fn cargo_tree_checks_ignore_stderr_warnings() -> Result<(), String> {
    let temp =
        xtask::tempdir::TempDir::with_prefix("xtask-tree-stderr").map_err(|e| e.to_string())?;
    let ws = temp.path();
    write_fixture(
        ws,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    )?;
    // Unused manifest key under [package] makes Cargo emit a real `warning: .../crates/gatekit/Cargo.toml`
    // line on stderr during `-p gatekit` and `-p xtask` while still exiting 0.
    for (pkg, extra) in [
        ("gatekit", ""),
        (
            "xtask",
            "[dependencies]\ngatekit = { path = \"../gatekit\" }\n",
        ),
        ("ember", ""),
        ("fable", ""),
    ] {
        write_fixture(
            ws,
            &format!("crates/{pkg}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2021\"\nunused_manifest_key = 1\n{extra}"
            ),
        )?;
        write_fixture(ws, &format!("crates/{pkg}/src/lib.rs"), "")?;
    }
    write_fixture(
        ws,
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"ember\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"fable\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"gatekit\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"xtask\"\nversion = \"0.1.0\"\ndependencies = [\n \"gatekit\",\n]\n",
    )?;

    let real_cargo = cargo_bin();
    check_xtask_tree(&real_cargo, ws)?;
    check_gatekit_tree(&real_cargo, ws)?;
    check_e2e_tree(&real_cargo, ws)?;

    let noisy = write_exec(
        ws,
        "noisy-cargo.sh",
        &format!(
            "#!/bin/sh\necho 'warning: /fake/crates/fable/Cargo.toml: unused manifest key' >&2\necho 'xtask 0.1.0 (/fake/crates/xtask) stderr noise' >&2\nexec '{}' \"$@\"\n",
            real_cargo.display()
        ),
    )?;
    check_xtask_tree(&noisy, ws)?;
    check_gatekit_tree(&noisy, ws)?;
    check_e2e_tree(&noisy, ws)?;

    // Positive controls: forbidden dependencies on stdout still fail each helper.
    let bad = write_exec(
        ws,
        "bad-cargo.sh",
        "#!/bin/sh\necho 'xtask 0.1.0 (/fake/crates/xtask)'\necho 'gatekit 0.1.0 (/fake/crates/gatekit)'\necho 'fable 0.1.0 (/fake/crates/fable)'\n",
    )?;
    let bad_gatekit = write_exec(
        ws,
        "bad-gatekit-cargo.sh",
        "#!/bin/sh\necho 'gatekit 0.1.0 (/fake/crates/gatekit)'\necho 'fable 0.1.0 (/fake/crates/fable)'\n",
    )?;
    let xtask_err = check_xtask_tree(&bad, ws).expect_err("forbidden dependency must fail xtask");
    assert!(
        xtask_err.contains("xtask depends on workspace crates") && xtask_err.contains("fable"),
        "{xtask_err}"
    );
    let gatekit_header_err =
        check_gatekit_tree(&bad, ws).expect_err("unexpected header must fail gatekit");
    assert!(
        gatekit_header_err.contains("unexpected cargo tree output"),
        "{gatekit_header_err}"
    );
    let gatekit_dep_err =
        check_gatekit_tree(&bad_gatekit, ws).expect_err("forbidden dependency must fail gatekit");
    assert!(
        gatekit_dep_err.contains("gatekit depends on workspace crates")
            && gatekit_dep_err.contains("fable"),
        "{gatekit_dep_err}"
    );
    let e2e_err = check_e2e_tree(&bad, ws).expect_err("forbidden dependency must fail ember");
    assert!(e2e_err.contains("ember depends on xtask"), "{e2e_err}");
    Ok(())
}

fn default_members_match(
    root_manifest: &str,
    manifests: &[(String, String)],
) -> Result<(), String> {
    let entries = parse_toml("Cargo.toml", root_manifest)?;
    let listed = at(&entries, &["workspace", "default-members"])
        .and_then(toml::Value::as_array)
        .ok_or("no default-members")?;
    let got: std::collections::BTreeSet<&str> = listed
        .iter()
        .map(|member| {
            member
                .as_str()
                .ok_or("default-members must hold only strings")
        })
        .collect::<Result<_, _>>()?;
    let graph = xtask::check::graph_from_manifests(manifests)?;
    let want: std::collections::BTreeSet<&str> = graph
        .crates
        .iter()
        .filter(|krate| krate.name != "xtask" && !krate.train_only)
        .map(|krate| krate.dir.as_str())
        .collect();
    if got != want {
        return Err(format!(
            "default-members must list every crate except xtask and train-only crates: got {got:?}, want {want:?}"
        ));
    }
    Ok(())
}

#[test]
fn default_members_refuse_unknown_gate_tier() {
    let manifests = [(
        "crates/ember".to_owned(),
        "[package]\nname = \"ember\"\n[package.metadata.gate]\ntier = \"nightly\"\n".to_owned(),
    )];
    for listed in ["[]", "[\"crates/ember\"]"] {
        let error = default_members_match(
            &format!("[workspace]\ndefault-members = {listed}"),
            &manifests,
        )
        .unwrap_err();
        assert!(error.contains("crates/ember/Cargo.toml"), "{error}");
        assert!(
            error.contains("package.metadata.gate.tier must be \"train\""),
            "{error}"
        );
    }
}

/// Returns an error unless the toolchain file names an exact release with the two components.
fn pinned(toolchain: &str) -> Result<(), String> {
    let entries = parse_toml("rust-toolchain.toml", toolchain)?;
    let channel = at(&entries, &["toolchain", "channel"])
        .and_then(toml::Value::as_str)
        .ok_or("no channel")?;
    let parts: Vec<&str> = channel.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(format!("channel {channel} is not an exact release"));
    }
    let components = at(&entries, &["toolchain", "components"])
        .and_then(toml::Value::as_array)
        .ok_or("no components")?;
    for want in ["rustfmt", "clippy"] {
        if !components.iter().any(|c| c.as_str() == Some(want)) {
            return Err(format!("component {want} missing"));
        }
    }
    Ok(())
}

#[test]
fn toolchain_is_pinned() -> Result<(), String> {
    for root in roots() {
        pinned(&xtask::read(&root, "rust-toolchain.toml")?)?;
    }
    assert!(
        pinned("[toolchain]\nchannel = \"stable\"\ncomponents = [\"rustfmt\", \"clippy\"]\n")
            .is_err()
    );
    assert!(
        pinned("[toolchain]\nchannel = \"1.99\"\ncomponents = [\"rustfmt\", \"clippy\"]\n")
            .is_err()
    );
    assert!(pinned("[toolchain]\nchannel = \"1.99.1\"\ncomponents = [\"rustfmt\"]\n").is_err());
    assert!(pinned("[toolchain]\ncomponents = [\"rustfmt\", \"clippy\"]\n").is_err());
    Ok(())
}

#[test]
fn no_unknown_lints() -> Result<(), String> {
    // This repository's workspace: its lint table is the one these crates build under.
    let clippy = run_ok(cargo(
        &root(),
        &["clippy", "--workspace", "--all-targets", "--locked"],
    ))?;
    let mut doc = cargo(&root(), &["doc", "--workspace", "--no-deps", "--locked"]);
    doc.env("RUSTDOCFLAGS", "");
    let doc = run_ok(doc)?;
    for text in [clippy, doc] {
        for needle in [
            "unknown_lints",
            "renamed_and_removed_lints",
            "unknown lint",
            "has been removed",
            "has been renamed",
        ] {
            assert!(!text.contains(needle), "{needle} reported:\n{text}");
        }
    }
    Ok(())
}

#[test]
fn deps_declared_once() -> Result<(), String> {
    for root in roots() {
        for dir in crate_dirs(&root)? {
            let text =
                std::fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| e.to_string())?;
            let found = manifest::undeclared_dependencies(&text)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            assert!(found.is_empty(), "{}: {found:?}", dir.display());
        }
    }
    let planted = "[package]\nname = \"p\"\n\n[dependencies]\nserde = \"1\"\n";
    assert_eq!(manifest::undeclared_dependencies(planted)?.len(), 1);
    Ok(())
}

/// Every crate manifest under `root` agrees with the graph `graph_from_manifests` builds.
fn dep_tables_match_graph(root: &Path) -> Result<(), String> {
    let manifests: Vec<(String, String)> = crate_dirs(root)?
        .iter()
        .map(|dir| {
            let relative = dir
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned();
            let text =
                std::fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| e.to_string())?;
            Ok((relative, text))
        })
        .collect::<Result<_, String>>()?;
    let graph = xtask::check::graph_from_manifests(&manifests)?;
    let workspace_names: std::collections::BTreeSet<&str> =
        graph.crates.iter().map(|c| c.name.as_str()).collect();
    let mut total_entries = 0_usize;
    for ((dir, text), krate) in manifests.iter().zip(&graph.crates) {
        let table: toml::Table =
            toml::from_str(text).map_err(|e| format!("{dir}/Cargo.toml: {e}"))?;
        let entries = manifest::dep_tables(&table).map_err(|e| format!("{dir}/Cargo.toml: {e}"))?;
        let tuples: std::collections::BTreeSet<(String, String, Option<String>, bool)> = entries
            .into_iter()
            .map(|e| (e.section, e.local, e.package, e.path))
            .collect();
        total_entries += tuples.len();
        let mut via_walker = std::collections::BTreeSet::new();
        for (_section, local, package, has_path) in &tuples {
            let resolved = package.as_deref().unwrap_or(local.as_str());
            if workspace_names.contains(resolved) {
                if resolved != krate.name {
                    via_walker.insert(resolved.to_owned());
                }
            } else {
                assert!(
                    !has_path,
                    "{dir}/Cargo.toml: path dependency {resolved} is not a workspace crate"
                );
            }
        }
        let via_walker: Vec<String> = via_walker.into_iter().collect();
        assert_eq!(via_walker, krate.deps, "{dir}/Cargo.toml");
    }
    assert!(total_entries > 0, "expected workspace dependency entries");
    Ok(())
}

#[test]
fn workspace_dep_tables_matches_graph_from_manifests() -> Result<(), String> {
    for root in roots() {
        dep_tables_match_graph(&root)?;
    }
    let Err(err) = xtask::check::graph_from_manifests(&[(
        "crates/bad".to_owned(),
        "[package\nname = \"bad\"\n".to_owned(),
    )]) else {
        return Err("malformed manifest must fail graph_from_manifests".to_owned());
    };
    assert!(
        err.starts_with("crates/bad/Cargo.toml: cannot read manifest: "),
        "{err}"
    );
    let Err(bad_dep) = xtask::check::graph_from_manifests(&[(
        "crates/bad".to_owned(),
        "dependencies = 3\n[package]\nname = \"bad\"\n".to_owned(),
    )]) else {
        return Err("non-table dependencies must fail graph_from_manifests".to_owned());
    };
    assert!(
        bad_dep.contains("crates/bad/Cargo.toml") && bad_dep.contains("dependencies"),
        "{bad_dep}"
    );
    Ok(())
}

const ZSTD_DICTIONARY_TOKENS: [&str; 13] = [
    "with_prepared_dictionary",
    "set_prepared_dictionary",
    "ref_cdict",
    "ref_ddict",
    "EncoderDictionary",
    "DecoderDictionary",
    "CDict",
    "DDict",
    "with_dictionary",
    "set_dictionary",
    "load_dictionary",
    "ref_prefix",
    "zstd::dict",
];

fn dictionary_token(text: &str) -> Option<&'static str> {
    dictionary_token_except(text, &[])
}

fn dictionary_token_except(text: &str, allowed: &[&str]) -> Option<&'static str> {
    ZSTD_DICTIONARY_TOKENS.into_iter().find(|token| {
        !allowed.contains(token)
            && text.match_indices(token).any(|(start, _)| {
                if !matches!(*token, "CDict" | "DDict") {
                    return true;
                }
                let word = |c: char| c.is_alphanumeric() || c == '_';
                !text
                    .get(..start)
                    .unwrap_or("")
                    .chars()
                    .next_back()
                    .is_some_and(word)
                    && !text
                        .get(start + token.len()..)
                        .unwrap_or("")
                        .chars()
                        .next()
                        .is_some_and(word)
            })
    })
}

fn zstd_resolved_features_violation(json: &str) -> Result<(), String> {
    let metadata: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let packages = metadata["packages"].as_array().ok_or("missing packages")?;
    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .ok_or("missing resolve nodes")?;
    for (name, expected) in [
        ("zstd", &["zdict_builder"][..]),
        ("zstd-safe", &["std", "zdict_builder"][..]),
        ("zstd-sys", &["std", "zdict_builder"][..]),
    ] {
        let matching: Vec<_> = packages
            .iter()
            .filter(|package| package["name"].as_str() == Some(name))
            .filter_map(|package| package["id"].as_str())
            .flat_map(|id| {
                nodes
                    .iter()
                    .filter(move |node| node["id"].as_str() == Some(id))
            })
            .collect();
        let features: Vec<Vec<&str>> = matching
            .iter()
            .map(|node| {
                node["features"]
                    .as_array()
                    .ok_or_else(|| format!("{name}: missing features"))?
                    .iter()
                    .map(|feature| {
                        feature
                            .as_str()
                            .ok_or_else(|| format!("{name}: invalid feature"))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<_, _>>()?;
        let mut sorted = features.clone();
        for list in &mut sorted {
            list.sort_unstable();
        }
        if sorted.len() != 1 || sorted.first().map(Vec::as_slice) != Some(expected) {
            return Err(format!(
                "{name} resolved features {features:?} (expected {expected:?} once) reopens the zstd and zstd-safe audits (#3180)"
            ));
        }
    }
    Ok(())
}

#[test]
fn zstd_dictionary_scanner_detects_each_guarded_input() {
    for token in ZSTD_DICTIONARY_TOKENS {
        assert_eq!(dictionary_token(&format!("call {token}();")), Some(token));
    }
    assert_eq!(dictionary_token("CDictionary DDictionary"), None);
}

#[test]
fn zstd_resolved_features_match_audits() -> Result<(), String> {
    let metadata = |zstd: &str, safe: &str, sys: &str, include_sys: bool| {
        let packages = if include_sys {
            r#", {"name":"zstd-sys","id":"sys"}"#
        } else {
            ""
        };
        let node = if include_sys {
            format!(r#", {{"id":"sys","features":{sys}}}"#)
        } else {
            String::new()
        };
        format!(
            r#"{{"packages":[{{"name":"zstd","id":"zstd"}},{{"name":"zstd-safe","id":"safe"}}{packages}],"resolve":{{"nodes":[{{"id":"zstd","features":{zstd}}},{{"id":"safe","features":{safe}}}{node}]}}}}"#
        )
    };
    zstd_resolved_features_violation(&metadata(
        "[\"zdict_builder\"]",
        "[\"std\",\"zdict_builder\"]",
        "[\"std\",\"zdict_builder\"]",
        true,
    ))?;
    for (zstd, safe, sys, include_sys, package) in [
        (
            "[\"legacy\",\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            true,
            "zstd",
        ),
        (
            "[]",
            "[\"std\",\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            true,
            "zstd",
        ),
        (
            "[\"zdict_builder\"]",
            "[\"std\",\"seekable\",\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            true,
            "zstd-safe",
        ),
        (
            "[\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            "[\"std\"]",
            true,
            "zstd-sys",
        ),
        (
            "[\"zdict_builder\"]",
            "[\"std\",\"zdict_builder\"]",
            "[]",
            false,
            "zstd-sys",
        ),
    ] {
        let error = zstd_resolved_features_violation(&metadata(zstd, safe, sys, include_sys))
            .expect_err("uncovered resolved features must fail");
        assert!(error.contains(package), "{error}");
        assert!(
            error.ends_with("reopens the zstd and zstd-safe audits (#3180)"),
            "{error}"
        );
    }
    Ok(())
}

#[test]
fn zstd_resolved_features_refuses_two_versions() -> Result<(), String> {
    let metadata = |zstd_0_13_5: &str, zstd_0_13_4: &str| {
        format!(
            r#"{{"packages":[{{"name":"zstd","id":"zstd-0.13.5","version":"0.13.5"}},{{"name":"zstd","id":"zstd-0.13.4","version":"0.13.4"}},{{"name":"zstd-safe","id":"safe"}},{{"name":"zstd-sys","id":"sys"}}],"resolve":{{"nodes":[{{"id":"zstd-0.13.5","features":{zstd_0_13_5}}},{{"id":"zstd-0.13.4","features":{zstd_0_13_4}}},{{"id":"safe","features":["std","zdict_builder"]}},{{"id":"sys","features":["std","zdict_builder"]}}]}}}}"#
        )
    };
    let Err(message) =
        zstd_resolved_features_violation(&metadata("[\"zdict_builder\"]", "[\"legacy\"]"))
    else {
        return Err("two zstd versions must be refused".to_owned());
    };
    assert!(message.contains("zstd resolved features"), "{message}");
    assert!(message.contains("\"zdict_builder\""), "{message}");
    assert!(message.contains("\"legacy\""), "{message}");
    let Err(message) =
        zstd_resolved_features_violation(&metadata("[\"zdict_builder\"]", "[\"zdict_builder\"]"))
    else {
        return Err("two zstd versions must be refused even when features match".to_owned());
    };
    assert!(message.contains("once"), "{message}");
    Ok(())
}

fn is_2926_widening_note(note: &str) -> bool {
    note.contains("issues/2926")
        && (note.contains("idened to ub-risk-2") || note.contains("ub-risk-2 widened in"))
}

#[test]
fn widening_note_matches_both_2926_wordings() {
    assert!(is_2926_widening_note(
        "widened to ub-risk-2 in https://example.com/workspace/issues/2926"
    ));
    assert!(is_2926_widening_note(
        "ub-risk-2 widened in https://example.com/workspace/issues/2926"
    ));
    assert!(!is_2926_widening_note(
        "widened to ub-risk-2 in https://example.com/workspace/issues/1785 so fable can use zerocopy"
    ));
}
