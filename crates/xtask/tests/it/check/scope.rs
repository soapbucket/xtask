//! Crate scope and gate tier selection from changed paths.

use super::*;

/// A page selects the crates that read it, not their reverse dependencies (D374).
#[test]
fn docs_page_selects_the_crates_that_read_it() {
    let scope = scope_with(&paths(&["docs/fable/schema.md"]), &graph(), &readers());
    assert_eq!(scope, Scope::Crates(names(&["fable"])));
    let scope = scope_with(&paths(&["docs/limits.md"]), &graph(), &readers());
    assert_eq!(scope, Scope::Crates(names(&["hearth"])));
    // A sibling that only shares a name prefix with a walked directory is not read.
    let scope = scope_with(&paths(&["docs/fable-extra.md"]), &graph(), &readers());
    assert_eq!(scope, Scope::None);
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn api_spec_selects_its_reader_alone() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!("scan-api-reader-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let dir = root.join("crates/fable/tests");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("spec.rs"),
        r#"include_str!("../../../api/spec.yaml")"#,
    )
    .map_err(|e| e.to_string())?;
    let graph = graph();
    let readers = xtask::check::scan_doc_readers(&root, &graph)?;
    assert_eq!(
        scope_with(&paths(&["api/spec.yaml"]), &graph, &readers),
        Scope::Crates(names(&["fable"]))
    );
    std::fs::remove_dir_all(root).map_err(|e| e.to_string())
}

#[test]
fn docs_page_no_crate_reads_stays_inert() {
    let changed = paths(&["docs/research/x.md", "docs/ROADMAP.md"]);
    assert_eq!(scope_with(&changed, &graph(), &readers()), Scope::None);
}

#[test]
fn scope_is_touched_crate_and_dependents() {
    let scope = scope_for(&paths(&["crates/sprout/src/lib.rs"]), &graph());
    assert_eq!(scope, Scope::Crates(names(&["hearth", "sprout", "wisp"])));
}

#[test]
fn scope_follows_transitive_dependents() {
    let scope = scope_for(&paths(&["crates/fable/src/lib.rs"]), &graph());
    assert_eq!(
        scope,
        Scope::Crates(names(&[
            "fable", "harbor", "hearth", "quarry", "sprout", "wisp"
        ]))
    );
}

#[test]
fn scope_is_all_for_root_config() {
    for file in [
        "Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        "clippy.toml",
        "rustfmt.toml",
        ".cargo/config.toml",
    ] {
        assert_eq!(scope_for(&paths(&[file]), &graph()), Scope::All, "{file}");
    }
}

fn tier_of(changed: &[&str], readers: &DocReaders) -> xtask::check::TierChoice {
    xtask::check::tier_for(&paths(changed), &graph(), readers, &Unread)
}

#[test]
fn a_docs_and_script_diff_picks_the_light_tier() {
    use xtask::check::Tier;
    let choice = tier_of(
        &[
            "docs/a.md",
            "scripts/kit/ready.py",
            "scripts/setup.sh",
            "AGENTS.md",
        ],
        &readers(),
    );
    assert_eq!(choice.tier, Tier::Light, "{choice:?}");
    assert!(
        choice.reason.contains("none a Rust or Cargo input"),
        "{choice:?}"
    );
    assert_eq!(tier_of(&[], &readers()).tier, Tier::Light);
    assert_eq!(tier_of(&[], &readers()).reason, "empty diff");
}

#[test]
fn a_markdown_a_crate_embeds_picks_the_full_tier() {
    use xtask::check::Tier;
    // A crate names docs/limits.md in its sources (the stub readers table).
    let choice = tier_of(&["docs/limits.md"], &readers());
    assert_eq!(choice.tier, Tier::Full, "{choice:?}");
    // A root markdown a crate include_str!s, and a script a crate names.
    let mut table = readers();
    table.by_crate.insert(
        "sprout".to_owned(),
        ["NOTES.md", "scripts/demo.sh"].map(str::to_owned).into(),
    );
    assert_eq!(tier_of(&["NOTES.md"], &table).tier, Tier::Full);
    assert_eq!(tier_of(&["scripts/demo.sh"], &table).tier, Tier::Full);
}

/// #4918: a crate-local Markdown no crate reads selects no crate, so the diff takes the light
/// tier; the reason names the unread Markdown paths.
#[test]
fn crate_markdown_no_reader_picks_the_light_tier() {
    use xtask::check::Tier;
    let choice = tier_of(&["crates/fable/AGENTS.md"], &readers());
    assert_eq!(choice.tier, Tier::Light, "{choice:?}");
    assert!(
        choice.reason.contains("none a Rust or Cargo input"),
        "{choice:?}"
    );
    assert!(
        choice
            .reason
            .contains("crates/fable/AGENTS.md: markdown, no reader"),
        "{choice:?}"
    );
    assert_eq!(
        scope_with(&paths(&["crates/fable/AGENTS.md"]), &graph(), &readers()),
        Scope::None
    );
    assert!(
        xtask::check::direct_crates(
            &paths(&["crates/fable/AGENTS.md"]),
            &graph(),
            &readers(),
            &Unread,
        )
        .is_empty()
    );
}

/// #4918: a crate-local Markdown a crate names (`include_str!`, rustdoc or a build script)
/// keeps the full tier and selects the reader alone, not the owning crate (D374 class 1).
#[test]
fn crate_markdown_with_include_reader_keeps_full() {
    use xtask::check::Tier;
    let mut table = readers();
    table.by_crate.insert(
        "hearth".to_owned(),
        ["docs/limits.md", "crates/sprout/README.md"]
            .map(str::to_owned)
            .into(),
    );
    let choice = tier_of(&["crates/sprout/README.md"], &table);
    assert_eq!(choice.tier, Tier::Full, "{choice:?}");
    assert!(choice.reason.contains("is read by hearth"), "{choice:?}");
    assert_eq!(
        scope_with(&paths(&["crates/sprout/README.md"]), &graph(), &table),
        Scope::Crates(names(&["hearth"]))
    );
}

/// #4918: a crate source change beside an unread crate Markdown keeps the full tier.
#[test]
fn crate_markdown_plus_crate_source_picks_full() {
    use xtask::check::Tier;
    let choice = tier_of(
        &["crates/fable/AGENTS.md", "crates/fable/src/lib.rs"],
        &readers(),
    );
    assert_eq!(choice.tier, Tier::Full, "{choice:?}");
    assert_eq!(
        scope_with(
            &paths(&["crates/fable/AGENTS.md", "crates/fable/src/lib.rs"]),
            &graph(),
            &readers(),
        ),
        Scope::Crates(names(&[
            "fable", "harbor", "hearth", "quarry", "sprout", "wisp",
        ]))
    );
}

/// #4918: the real reader scan resolves `#[doc = include_str!("../AGENTS.md")]` relative to the
/// including source, so a rustdoc-included crate Markdown keeps the full tier.
#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn rustdoc_include_str_on_crate_markdown_keeps_full() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!("scan-crate-md-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let dir = root.join("crates/fable/src");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("lib.rs"),
        r#"#[doc = include_str!("../AGENTS.md")]
pub fn f() {}"#,
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(root.join("crates/fable/AGENTS.md"), "# fixture\n")
        .map_err(|e| e.to_string())?;
    let graph = graph();
    let readers = xtask::check::scan_doc_readers(&root, &graph)?;
    assert!(
        readers
            .by_crate
            .get("fable")
            .is_some_and(|refs| refs.contains("crates/fable/AGENTS.md")),
        "{readers:?}"
    );
    let choice = tier_of(&["crates/fable/AGENTS.md"], &readers);
    assert_eq!(choice.tier, xtask::check::Tier::Full, "{choice:?}");
    assert!(choice.reason.contains("is read by fable"), "{choice:?}");
    // The reader runs alone (D374 class 1): the owning crate is not added, so no reverse
    // dependencies join the scope.
    assert_eq!(
        scope_with(&paths(&["crates/fable/AGENTS.md"]), &graph, &readers),
        Scope::Crates(names(&["fable"]))
    );
    std::fs::remove_dir_all(root).map_err(|e| e.to_string())
}

#[test]
fn cargo_inputs_unknown_paths_and_mixed_diffs_pick_the_full_tier() {
    use xtask::check::Tier;
    for changed in [
        &["Cargo.lock"][..],
        &["Cargo.toml"],
        &["rust-toolchain.toml"],
        &[".cargo/config.toml"],
        &[".config/nextest.toml"],
        &["build.rs"],
        &["mystery/file.bin"],
        &["docs/a.md", "crates/sprout/src/lib.rs"],
        &["docs/a.md", "Cargo.lock"],
    ] {
        let choice = tier_of(changed, &readers());
        assert_eq!(choice.tier, Tier::Full, "{changed:?}: {choice:?}");
    }
    let mixed = tier_of(&["docs/a.md", "Cargo.lock"], &readers());
    assert!(mixed.reason.starts_with("Cargo.lock"), "{mixed:?}");
}

#[test]
fn a_script_or_container_file_a_crate_names_selects_that_crate() {
    let mut table = DocReaders::default();
    let named = [
        "scripts/setup.sh",
        "docker/Dockerfile.builder",
        ".dockerignore",
        "deploy/terraform/tests/cloud_test.sh",
    ];
    table
        .by_crate
        .insert("sprout".to_owned(), named.map(str::to_owned).into());
    for path in named {
        let scope = scope_with(&paths(&[path]), &graph(), &table);
        assert!(matches!(scope, Scope::Crates(_)), "{path}: {scope:?}");
        assert_eq!(
            tier_of(&[path], &table).tier,
            xtask::check::Tier::Full,
            "{path}"
        );
    }
    // A script no crate names stays light.
    assert_eq!(
        tier_of(&["scripts/other.sh"], &table).tier,
        xtask::check::Tier::Light
    );
}
