//! `cargo xtask doc-links`: every anchor in a markdown link names a heading that exists (#4263).

use std::path::Path;

use xtask::tempdir::TempDir;

/// A temp root holding `files` under `docs/`, plus `outside` files relative to the root.
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn tree_with(files: &[(&str, &str)], outside: &[(&str, &str)]) -> Result<TempDir, String> {
    let root = TempDir::with_prefix("xtask-doc-links").map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.path().join("docs")).map_err(|e| e.to_string())?;
    for (name, body) in files {
        let path = root.path().join("docs").join(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, body).map_err(|e| e.to_string())?;
    }
    for (name, body) in outside {
        std::fs::write(root.path().join(name), body).map_err(|e| e.to_string())?;
    }
    Ok(root)
}

fn tree(files: &[(&str, &str)]) -> Result<TempDir, String> {
    tree_with(files, &[])
}

fn check(root: &Path) -> Result<(bool, String), String> {
    let mut out = Vec::new();
    let ok = xtask::doc_links::check_step(root, &mut out)?;
    Ok((ok, String::from_utf8(out).map_err(|e| e.to_string())?))
}

#[test]
fn good_anchor_passes() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "See [b](b.md#two-words).\n"),
        ("b.md", "## Two words\n"),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn missing_anchor_fails_naming_file_and_line() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "first\n\nSee [b](b.md#nope).\n"),
        ("b.md", "## Two words\n"),
    ])?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: docs/a.md:3: docs/b.md#nope has no such heading\n".to_owned()
        )
    );
    Ok(())
}

#[test]
fn repeated_heading_gets_a_numbered_slug() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[b](b.md#same-1) and [b](b.md#same-2)\n"),
        ("b.md", "## Same\n\n## Same\n\n## Same\n"),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn link_inside_a_fenced_block_is_ignored() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "```\n[b](b.md#nope)\n```\n"),
        ("b.md", "## Two words\n"),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn allowlisted_miss_passes() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[b](b.md#known-miss)\n"),
        ("b.md", "## Two words\n"),
        (
            "link-allowlist.txt",
            "# known misses\n\ndocs/b.md#known-miss\n",
        ),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn unused_allowlist_entry_fails() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[b](b.md#two-words)\n"),
        ("b.md", "## Two words\n"),
        ("link-allowlist.txt", "docs/b.md#never-linked\n"),
    ])?;
    let (ok, out) = check(root.path())?;
    assert!(!ok);
    assert!(
        out.contains("stale allowlist entry") && out.contains("docs/b.md#never-linked"),
        "{out}"
    );
    Ok(())
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn external_and_non_markdown_targets_are_ignored() -> Result<(), String> {
    let root = tree(&[(
        "a.md",
        "[x](https://example.com/#nope) [m](mailto:x@example.com#nope) [p](b.png#nope)\n",
    )])?;
    std::fs::write(root.path().join("docs/b.png"), b"png").map_err(|e| e.to_string())?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn same_file_link_is_checked() -> Result<(), String> {
    let root = tree(&[("a.md", "[here](#there) and [missing](#gone)\n\n## There\n")])?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: docs/a.md:1: docs/a.md#gone has no such heading\n".to_owned()
        )
    );
    Ok(())
}

#[test]
fn explicit_anchor_counts() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[r](b.md#pinned)\n"),
        ("b.md", "<a id=\"pinned\"></a>\n\n## Elsewhere\n"),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn link_in_a_file_outside_docs_is_checked() -> Result<(), String> {
    let root = tree_with(
        &[("b.md", "## Two words\n")],
        &[(
            "README.md",
            "[ok](docs/b.md#two-words)\n[no](docs/b.md#nope)\n",
        )],
    )?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: README.md:2: docs/b.md#nope has no such heading\n".to_owned()
        )
    );
    Ok(())
}

#[test]
fn link_to_a_missing_page_fails() -> Result<(), String> {
    let root = tree(&[("a.md", "[b](gone.md#x)\n")])?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: docs/a.md:1: docs/gone.md#x no such page\n".to_owned()
        )
    );
    Ok(())
}

#[test]
fn relative_page_named_like_a_scheme_is_checked() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[h](http-api.md#nope) [s](https-setup.md#nope)\n"),
        ("http-api.md", "## Api\n"),
        ("https-setup.md", "## Setup\n"),
    ])?;
    let (ok, out) = check(root.path())?;
    assert!(!ok);
    assert_eq!(out.lines().count(), 2, "{out}");
    Ok(())
}

#[test]
fn repo_root_link_resolves_against_the_root() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[ok](/docs/b.md#two-words) [no](/docs/b.md#nope)\n"),
        ("b.md", "## Two words\n"),
    ])?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: docs/a.md:1: docs/b.md#nope has no such heading\n".to_owned()
        )
    );
    Ok(())
}

#[test]
fn slug_drops_link_targets_code_marks_and_punctuation() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[x](b.md#see-the-page-and-code-done)\n"),
        ("b.md", "## See [the page](x.md) and `code`: done ##\n"),
    ])?;
    assert_eq!(check(root.path())?, (true, String::new()));
    Ok(())
}

#[test]
fn hashes_without_a_space_or_past_six_are_not_headings() -> Result<(), String> {
    let root = tree(&[
        ("a.md", "[x](b.md#nospace) [y](b.md#seven)\n"),
        ("b.md", "#nospace\n\n####### seven\n"),
    ])?;
    let (ok, out) = check(root.path())?;
    assert!(!ok);
    assert_eq!(out.lines().count(), 2, "{out}");
    Ok(())
}

#[test]
fn indented_and_tilde_fences_hide_links_and_anchors() -> Result<(), String> {
    let root = tree(&[
        (
            "a.md",
            "  ```\n[b](b.md#nope)\n  ```\n~~~\n[b](b.md#nope)\n~~~\n[c](b.md#hidden)\n",
        ),
        ("b.md", "~~~\n<a id=\"hidden\"></a>\n~~~\n"),
    ])?;
    assert_eq!(
        check(root.path())?,
        (
            false,
            "doc-links: docs/a.md:7: docs/b.md#hidden has no such heading\n".to_owned()
        )
    );
    Ok(())
}
