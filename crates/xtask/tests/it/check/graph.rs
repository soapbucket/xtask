//! Workspace manifest graph and doc/include reference scanning.

use super::*;

#[test]
fn doc_refs_finds_relative_joined_and_walked_forms() {
    let text = r#"
        let a = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/fable");
        let b = include_str!("../../../../docs/fable/README.md");
        let c = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/limits.md");
        let d = format!("../../docs/fable/{page}.md");
        let e = "mydocs/not.md and see docs/storage.md).";
    "#;
    let refs: Vec<String> = doc_refs(text).into_iter().collect();
    assert_eq!(
        refs,
        names(&["docs/fable", "docs/fable/README.md", "docs/limits.md"])
    );
    assert!(doc_refs(r#"const MESSAGE: &str = "docs/storage.md: Reference check";"#).is_empty());
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test scans a fixture crate in a temporary directory"
)]
fn fixture_readers(text: &str) -> Result<DocReaders, String> {
    let temp = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let src = temp.path().join("crates/fable/src");
    std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    std::fs::write(src.join("lib.rs"), text).map_err(|e| e.to_string())?;
    xtask::check::scan_doc_readers(temp.path(), &graph())
}

#[test]
fn message_literal_selects_nothing() -> Result<(), String> {
    for text in [
        r#"const MESSAGE: &str = "docs/operations.md: Reference check";"#,
        r#"const MESSAGE: &str = "see docs/storage.md for details";"#,
        r#"const MESSAGE: &str = "api/spec.yaml is generated";"#,
        r#"const MESSAGE: &str = "see clients/sdk/README.md";"#,
        r##"const MESSAGE: &str = r#"see "docs/operations.md" for details"#;"##,
        "stringify!(docs/operations.md)",
        "stringify!(api/spec.yaml)",
        "stringify!(clients/sdk/README.md)",
        // Punctuation in the last bytes of the literal still makes it prose: the literal runs to
        // its closing quote, not `docs/`'s length short of it.
        r#"assert!(output.contains("docs/operations.md:"));"#,
        r#"assert!(output.contains("docs/x.md (a)"));"#,
    ] {
        assert!(doc_refs(text).is_empty(), "{text}");
        let readers = fixture_readers(text)?;
        assert!(readers.by_crate.is_empty(), "{text}: {readers:?}");
    }
    Ok(())
}

#[test]
fn each_read_form_selects_its_crate() -> Result<(), String> {
    let cases = [
        (
            r#"include_str!("../../../docs/fixture-page.md")"#,
            "docs/fixture-page.md",
        ),
        (
            r#"include_bytes!("../../../docs/fixture-page.md")"#,
            "docs/fixture-page.md",
        ),
        (
            r#"concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/fixture-page.md")"#,
            "docs/fixture-page.md",
        ),
        (
            r#"std::fs::read_to_string(root.join("docs/fixture-page.md"))"#,
            "docs/fixture-page.md",
        ),
        (
            r#"std::fs::read(root.join("docs/fixture-page.md"))"#,
            "docs/fixture-page.md",
        ),
        (
            r#"std::fs::File::open(root.join("docs/fixture-page.md"))"#,
            "docs/fixture-page.md",
        ),
        (
            r#"gatekit::read(root, "docs/fixture-page.md")"#,
            "docs/fixture-page.md",
        ),
        (
            r#"read(root, "docs/fixture-page.md")"#,
            "docs/fixture-page.md",
        ),
        (r#"format!("docs/fable/{page}.md")"#, "docs/fable"),
        (
            r#"std::fs::read_to_string(root.join("docs").join("fixture-page.md"))"#,
            "docs/fixture-page.md",
        ),
        (
            r#"root.join("docs").join("fable").join("fixture-page.md")"#,
            "docs/fable/fixture-page.md",
        ),
    ];
    for (text, wanted) in cases {
        let refs = doc_refs(text);
        assert!(refs.contains(wanted), "{text}: {refs:?}");
        let readers = fixture_readers(text)?;
        assert_eq!(readers.by_crate.get("fable"), Some(&refs), "{text}");
        let selected_page = if wanted.starts_with("docs/fable") {
            "docs/fable/fixture-page.md"
        } else {
            "docs/fixture-page.md"
        };
        let planned = readers.without_dynamic();
        let scope = scope_with(&paths(&[selected_page]), &graph(), &planned);
        assert_eq!(scope, Scope::Crates(names(&["fable"])), "{text}");
        if wanted == selected_page {
            assert_eq!(
                scope_with(
                    &paths(&["docs/fable/other.md", "docs/other.md"]),
                    &graph(),
                    &planned
                ),
                Scope::None,
                "{text}"
            );
        }
    }
    Ok(())
}

#[test]
fn dynamic_docs_path_records_bare_docs_and_matches_every_page() {
    assert_eq!(
        doc_refs(r#"format!("docs/{name}.md")"#)
            .into_iter()
            .collect::<Vec<_>>(),
        names(&["docs"])
    );
    let mut readers = DocReaders::default();
    readers
        .by_crate
        .insert("fable".to_owned(), names(&["docs"]).into_iter().collect());
    let scope = scope_with(&paths(&["docs/research/x.md"]), &graph(), &readers);
    assert!(matches!(scope, Scope::Crates(c) if c.contains(&"fable".to_owned())));
}

#[test]
fn dynamic_api_path_records_bare_api_and_glued_markers_record_nothing() {
    for text in [r#"root.join("api/")"#, r#"format!("api/{f}")"#] {
        assert_eq!(
            doc_refs(text).into_iter().collect::<Vec<_>>(),
            names(&["api"]),
            "{text}"
        );
    }
    assert!(doc_refs("openapi/x mydocs/y").is_empty());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes fixture sources into a temp directory outside a runtime"
)]
fn scan_doc_readers_reads_src_and_tests_and_fails_on_unreadable_source() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!("scan-doc-readers-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let w = |rel: &str, text: &[u8]| -> Result<(), String> {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())
    };
    w(
        "crates/fable/tests/it/a.rs",
        br#"include_str!("../../../../docs/fable/README.md")"#,
    )?;
    w("crates/fable/tests/it/notes.txt", b"docs/ignored.md")?;
    w("crates/sprout/src/lib.rs", b"// no docs here")?;
    let graph = graph();
    let found = xtask::check::scan_doc_readers(&root, &graph)?;
    let expected: Vec<_> = vec![("fable".to_owned(), names(&["docs/fable/README.md"]))];
    let got: Vec<_> = found
        .by_crate
        .iter()
        .map(|(k, v)| (k.clone(), v.iter().cloned().collect::<Vec<_>>()))
        .collect();
    assert_eq!(got, expected);
    // A source that is not UTF-8 is an error, never a silent skip.
    w("crates/sprout/src/bad.rs", &[0xff, 0xfe])?;
    let err = xtask::check::scan_doc_readers(&root, &graph).unwrap_err();
    assert!(err.contains("bad.rs"), "{err}");
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn scan_doc_readers_ignores_commented_source_includes() -> Result<(), String> {
    commented_includes("src/lib.rs", "../../..")
}

#[test]
fn scan_doc_readers_ignores_commented_build_script_includes() -> Result<(), String> {
    commented_includes("build.rs", "../..")
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous filesystem scanner fixture"
)]
fn commented_includes(file: &str, relative: &str) -> Result<(), String> {
    let temp = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let crate_dir = temp.path().join("crates/sprout");
    std::fs::create_dir_all(crate_dir.join("src")).map_err(|e| e.to_string())?;
    std::fs::write(
        crate_dir.join(file),
        format!(
            r#"
const ACTIVE: &str = include_str!("{relative}/docs/active.md");
// const LINE: &str = include_str!("{relative}/docs/line.md");
/* outer /* nested */ const BLOCK: &[u8] = include_bytes!("{relative}/docs/block.md"); */
"#
        ),
    )
    .map_err(|e| e.to_string())?;
    let found = xtask::check::scan_doc_readers(temp.path(), &graph())?;
    assert_eq!(
        found.by_crate.get("sprout"),
        Some(&["docs/active.md".to_owned()].into_iter().collect()),
        "{file}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes a fixture source into a temp directory outside a runtime"
)]
fn scan_doc_readers_fails_on_a_symlink_loop() -> Result<(), String> {
    let root = std::env::temp_dir().join(format!("scan-doc-loop-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&root));
    let src = root.join("crates/sprout/src");
    std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    std::fs::write(src.join("lib.rs"), "// none").map_err(|e| e.to_string())?;
    std::os::unix::fs::symlink(&src, src.join("loop")).map_err(|e| e.to_string())?;
    let err = xtask::check::scan_doc_readers(&root, &graph()).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn include_refs_resolve_from_the_source_directory() {
    let text = "const A: &str = include_str!(\"../../../../docs/api/v1.md\");\n\
        let b = include_bytes!(\n  \"../fixtures/x.bin\");\n\
        let c = include_str!(concat!(\"../../quality-rules/\", $id, \".pos.rs\"));\n\
        let d = include_str!(\"analyze.rs\");";
    let found =
        xtask::check::include_refs(std::path::Path::new("crates/sprout/tests/it/x.rs"), text);
    let want: std::collections::BTreeSet<String> = [
        "docs/api/v1.md",
        "crates/sprout/tests/fixtures/x.bin",
        "crates/sprout/quality-rules",
        "crates/sprout/tests/it/analyze.rs",
    ]
    .map(str::to_owned)
    .into();
    assert_eq!(found, want);
}

#[test]
fn doc_refs_records_scripts_docker_infra_and_the_ignore_file() {
    let text = r#"read("scripts/setup.sh"); root.join("docker/Dockerfile.builder"); "deploy/terraform/tests/cloud_test.sh"; ".dockerignore""#;
    let found: Vec<String> = doc_refs(text).into_iter().collect();
    assert_eq!(
        found,
        names(&[
            ".dockerignore",
            "deploy/terraform/tests/cloud_test.sh",
            "docker/Dockerfile.builder",
            "scripts/setup.sh"
        ])
    );
}

#[test]
fn graph_reads_path_dependencies_from_manifests() -> Result<(), String> {
    let manifests = vec![
        (
            "crates/a".to_owned(),
            "[package]\nname = \"a\"\n[features]\ntesting = []\n".to_owned(),
        ),
        (
            "crates/b".to_owned(),
            "[package]\nname = \"b\"\n[features]\nother = []\n[dependencies]\na.workspace = true\nserde = { workspace = true }\n"
                .to_owned(),
        ),
    ];
    let graph = graph_from_manifests(&manifests)?;
    let b = graph.crates.iter().find(|c| c.name == "b").ok_or("no b")?;
    assert_eq!(b.deps, names(&["a"]));
    assert_eq!(b.dir, "crates/b");
    let a = graph.crates.iter().find(|c| c.name == "a").ok_or("no a")?;
    assert!(a.testing);
    assert!(!b.testing);
    Ok(())
}

fn graph_for(b_manifest: &str) -> Result<WorkspaceGraph, String> {
    graph_from_manifests(&[
        (
            "crates/sprout".to_owned(),
            "[package]\nname = \"sprout\"\n".to_owned(),
        ),
        (
            "crates/wisp".to_owned(),
            format!("[package]\nname = \"wisp\"\n{b_manifest}"),
        ),
    ])
}

fn writer_deps(graph: &WorkspaceGraph) -> Result<Vec<String>, String> {
    Ok(graph
        .crates
        .iter()
        .find(|c| c.name == "wisp")
        .ok_or("no writer")?
        .deps
        .clone())
}

#[test]
fn graph_reads_table_renamed_and_quoted_deps() -> Result<(), String> {
    for manifest in [
        "[dependencies.sprout]\npath = \"../sprout\"\n",
        "[dependencies]\nst = { package = \"sprout\", path = \"../sprout\" }\n",
        "[dependencies]\nst.package = \"sprout\"\nst.path = \"../sprout\"\n",
        "[dependencies]\n\"sprout\" = { path = \"../sprout\" }\n",
        "[target.'cfg(unix)'.dependencies.sprout]\nworkspace = true\n",
        "[dev-dependencies.st]\npackage = \"sprout\"\nworkspace = true\n",
        "[dependencies]\nst = { package = 'sprout', workspace = true }\n",
        "[dependencies]\nst = { features = [\"package=\\\"x\"], package = \"sprout\", workspace = true }\n",
        "[dependencies]\nst . package = \"sprout\"\nst . path = \"../sprout\"\n",
        "[target.'cfg(target_os = \"linux\")'.dependencies.sprout]\npath = \"../sprout\"\n",
    ] {
        let graph = graph_for(manifest)?;
        assert_eq!(writer_deps(&graph)?, names(&["sprout"]), "{manifest}");
        let scope = scope_for(&paths(&["crates/sprout/src/lib.rs"]), &graph);
        assert_eq!(
            scope,
            Scope::Crates(names(&["sprout", "wisp"])),
            "{manifest}"
        );
    }
    Ok(())
}

#[test]
fn graph_reads_dev_build_and_target_sections() -> Result<(), String> {
    for section in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target.'cfg(unix)'.dependencies",
        "target.'cfg(unix)'.dev-dependencies",
        "target.'cfg(target_os = \"linux\")'.dependencies",
        "target.\"cfg(target_os = \\\"linux\\\")\".dependencies",
        "target.'cfg(unix)'. dependencies",
    ] {
        let graph = graph_for(&format!("[{section}]\nsprout = {{ workspace = true }}\n"))?;
        assert_eq!(writer_deps(&graph)?, names(&["sprout"]), "{section}");
    }
    let unrelated =
        graph_for("[features]\nsprout = []\n[package.metadata.dependencies]\nsprout = 1\n")?;
    assert_eq!(writer_deps(&unrelated)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn graph_refuses_unresolved_path_dep() -> Result<(), String> {
    for manifest in [
        "[dependencies]\nstorage = { path = \"../storage\" }\n",
        "[dependencies.storage]\npath = \"../storage\"\n",
        "[dependencies]\nst.path = \"../storage\"\n",
        "[target.'cfg(target_os = \"linux\")'.dependencies]\nnope = { path = \"../nope\" }\n",
        "[dependencies]\nst = { package = 'nope', path = \"../nope\" }\n",
    ] {
        let err = graph_for(manifest)
            .err()
            .ok_or_else(|| format!("accepted: {manifest}"))?;
        assert!(err.contains("crates/wisp/Cargo.toml"), "{err}");
        assert!(err.contains("path dependency"), "{err}");
    }
    // A registry dependency that is not a workspace crate is fine.
    let registry = graph_for("[dependencies]\nbytes = { workspace = true }\n")?;
    assert_eq!(writer_deps(&registry)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn graph_ignores_path_text_inside_strings() -> Result<(), String> {
    for manifest in [
        "[dependencies]\nfoo = { git = \"https://example.invalid/r?path=x\" }\n",
        "[dependencies]\nfoo = { version = \"1\", features = [\"xpath=\"] }\n",
    ] {
        assert_eq!(
            writer_deps(&graph_for(manifest)?)?,
            Vec::<String>::new(),
            "{manifest}"
        );
    }
    Ok(())
}

#[test]
fn crate_depending_on_a_train_only_crate_is_refused() {
    for kind in [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target.'cfg(unix)'.dev-dependencies",
    ] {
        let manifests = [
            (
                "crates/quarry".to_owned(),
                format!(
                    "[package]\nname = \"quarry\"\n[{kind}]\nember = {{ package = \"ember\", path = \"../ember\" }}\n"
                ),
            ),
            (
                "crates/ember".to_owned(),
                "[package]\nname = \"ember\"\n[package.metadata.gate]\ntier = \"train\"\n"
                    .to_owned(),
            ),
        ];
        let error = graph_from_manifests(&manifests).unwrap_err();
        assert!(
            error.contains("quarry") && error.contains("ember"),
            "{kind}: {error}"
        );
    }
}

#[test]
fn gate_key_is_the_only_train_package_list() -> Result<(), String> {
    let (plan, _) = train_plan(train_graph(false)?, &["crates/quarry/src/x.rs"], &[])?;
    assert_train_steps(&plan, "ember", true);
    for metadata in [
        "[package.metadata.gate]\ntier = 'train'\n",
        "[package.metadata]\ngate = { tier = \"train\" }\n",
    ] {
        let graph = graph_from_manifests(&[
            (
                "crates/quarry".to_owned(),
                "[package]\nname = \"quarry\"\n".to_owned(),
            ),
            (
                "crates/ember".to_owned(),
                format!(
                    "[package]\nname = \"ember\"\n{metadata}[dev-dependencies]\nquarry = {{ path = \"../quarry\" }}\n"
                ),
            ),
        ])?;
        let (plan, _) = train_plan(graph, &["crates/quarry/src/x.rs"], &[])?;
        assert_train_steps(&plan, "ember", false);
    }
    Ok(())
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn missing_manifest_skips_only_untracked_directories() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let missing = dir.path().join("crates/stale");
    std::fs::create_dir_all(&missing).map_err(|e| e.to_string())?;
    git(dir.path(), &["init", "-q"])?;
    let mut runner = SystemRunner {
        root: dir.path().to_owned(),
    };
    assert_eq!(runner.graph()?.crates, Vec::<CrateNode>::new());
    std::fs::write(missing.join("source.rs"), "").map_err(|e| e.to_string())?;
    assert_eq!(runner.graph()?.crates, Vec::<CrateNode>::new());
    git(dir.path(), &["add", "crates/stale/source.rs"])?;
    let error = runner.graph().unwrap_err();
    assert!(error.contains("crates/stale/Cargo.toml"), "{error}");
    Ok(())
}

#[test]
fn an_unreadable_fuzz_manifest_is_an_error_not_an_absent_one() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    // A directory where the manifest should be fails with a kind other than NotFound.
    std::fs::create_dir_all(dir.path().join("crates")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.path().join("fuzz/Cargo.toml")).map_err(|e| e.to_string())?;
    git(dir.path(), &["init", "-q"])?;
    let mut runner = SystemRunner {
        root: dir.path().to_owned(),
    };
    let error = runner.graph().unwrap_err();
    assert!(error.contains("fuzz/Cargo.toml"), "{error}");
    Ok(())
}

#[test]
fn unknown_gate_tier_is_refused() {
    for value in ["\"nightly\"", "\"\"", "true", "42", "[]", "{}", "train"] {
        let error = graph_from_manifests(&[(
            "crates/a".to_owned(),
            format!("[package]\nname = \"a\"\n[package.metadata.gate]\ntier = {value}\n"),
        )])
        .unwrap_err();
        assert!(
            error.contains("package.metadata.gate.tier") && error.contains(value),
            "{error}"
        );
    }
}

#[test]
fn graph_from_manifests_refuses_malformed_package_and_features() {
    for (manifest, want) in [
        ("package = 3\n", "package must be a table, got integer"),
        ("[dependencies]\n", "has no package.name"),
        ("[package]\nversion = \"1\"\n", "has no package.name"),
        (
            "[package]\nname = 3\n",
            "package.name must be a string, got integer",
        ),
        (
            "features = 3\n[package]\nname = \"a\"\n",
            "features must be a table, got integer",
        ),
    ] {
        let error =
            graph_from_manifests(&[("crates/a".to_owned(), manifest.to_owned())]).unwrap_err();
        assert!(
            error.contains("crates/a/Cargo.toml") && error.contains(want),
            "{manifest}: {error}"
        );
    }
}

/// D374: a path named only in a comment is not a read, in every comment form, and a literal that
/// holds a quote, a `//` or a lifetime does not hide a comment after it. A string literal still is.
#[test]
fn doc_refs_ignore_a_path_named_only_in_a_comment() {
    for text in [
        "// see docs/a.md\nfn f() {}",
        "/// see docs/a.md\nfn f() {}",
        "//! see docs/a.md\n",
        "/* see docs/a.md */ fn f() {}",
        "/** see docs/a.md */ fn f() {}",
        "/* outer /* nested */ docs/a.md */ fn f() {}",
        "/* see docs/*.md */ fn f() {}",
        "let s = \"*\"; // docs/a.md\nlet t = \"\";",
        "let c = '\"'; // docs/a.md\n",
        "let s = \"\\\"\"; // docs/a.md\n",
        "let q = '\\''; // docs/a.md\n",
        "fn f<'a>(x: &'a str) {} // docs/a.md\n",
        "let r = r#\"a\"b\"#; // docs/a.md\n",
        "let r = br\"a\"; // docs/a.md\n",
    ] {
        assert!(doc_refs(text).is_empty(), "{text}: {:?}", doc_refs(text));
    }
    for text in [
        "let p = \"docs/a.md\"; // docs/b.md",
        "let p = \"//docs/a.md\";",
        "let p = r#\"//docs/a.md\"#;",
        "/* docs/b.md */ let p = \"../../docs/a.md\";",
        "// docs/b.md\nlet p = \"docs/a.md\";",
    ] {
        assert_eq!(
            doc_refs(text).into_iter().collect::<Vec<_>>(),
            names(&["docs/a.md"]),
            "{text}"
        );
    }
    assert!(doc_refs("let p = \"/* docs/a.md */\";").is_empty());
    assert!(doc_refs("let p = \"see // docs/a.md\";").is_empty());
}

/// A crate that names another crate's `tests` or `benches` directory outside a comment (a
/// `#[path]` module, a fixture literal) reads it; a comment mention does not.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes fixture sources into a temp directory outside a runtime"
)]
fn scan_doc_readers_records_another_crates_test_dir_named_outside_a_comment() -> Result<(), String>
{
    let temp = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = temp.path();
    let w = |rel: &str, text: &str| -> Result<(), String> {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())
    };
    w(
        "crates/quarry/tests/it/f.rs",
        "#[path = \"../../../fable/tests/it/shared.rs\"]\nmod shared;\n// sprout/tests/x.rs\n",
    )?;
    w(
        "crates/harbor/src/lib.rs",
        "const P: &str = \"crates/wisp/benches/b.rs\";",
    )?;
    w(
        "crates/hearth/src/lib.rs",
        "/* sprout/tests/ and sprout/benches/ */",
    )?;
    let found = xtask::check::scan_doc_readers(root, &graph())?;
    let got: Vec<_> = found
        .by_crate
        .iter()
        .map(|(k, v)| (k.clone(), v.iter().cloned().collect::<Vec<_>>()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("harbor".to_owned(), names(&["crates/wisp/benches"])),
            ("quarry".to_owned(), names(&["crates/fable/tests"])),
        ]
    );
    Ok(())
}
