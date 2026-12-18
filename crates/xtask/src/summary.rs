//! The two numbers the sprint 0 demo prints: dependency count and vet exemption count.

/// Counts external packages in `Cargo.lock`: the `[[package]]` entries that have a `source`.
#[must_use]
pub fn dependency_count(lock: &str) -> usize {
    let mut count = 0;
    let mut has_source = false;
    let mut in_package = false;
    for line in lock.lines().chain(std::iter::once("[[end]]")) {
        if line.starts_with('[') {
            if in_package && has_source {
                count += 1;
            }
            in_package = line == "[[package]]";
            has_source = false;
        } else if in_package && line.starts_with("source = ") {
            has_source = true;
        }
    }
    count
}

/// Counts `[[exemptions.<crate>]]` entries in the cargo-vet `config.toml`.
#[must_use]
pub fn exemption_count(vet_config: &str) -> usize {
    vet_config
        .lines()
        .filter(|l| l.starts_with("[[exemptions."))
        .count()
}

/// Renders the summary line.
#[must_use]
pub fn render(lock: &str, vet_config: &str) -> String {
    format!(
        "dependencies={} vet-exemptions={}",
        dependency_count(lock),
        exemption_count(vet_config)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_packages_with_a_source_count() {
        let lock = "[[package]]\nname = \"a\"\n\n[[package]]\nname = \"b\"\nsource = \"registry+x\"\n\n[[package]]\nname = \"c\"\nsource = \"registry+x\"\n";
        assert_eq!(dependency_count(lock), 2);
    }

    #[test]
    fn exemptions_are_counted_by_header() {
        let cfg = "[[exemptions.a]]\nversion = \"1\"\n[[exemptions.b]]\n[policy.x]\n";
        assert_eq!(exemption_count(cfg), 2);
    }
}
