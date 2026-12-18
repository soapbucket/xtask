//! Shared representation of a gate step.

/// One gate step: a name for the output line and the cargo arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Name on the output line.
    pub name: &'static str,
    /// Arguments to `cargo`, or to `program` when it is set.
    pub args: Vec<String>,
    /// What the step ran on when one step name repeats, such as a fuzz target or a hygiene tool.
    pub target: Option<String>,
    /// Whether to run with `RUSTDOCFLAGS="-D warnings"`.
    pub rustdocflags: bool,
    /// A non-cargo program to run from the root instead of `cargo`.
    pub program: Option<&'static str>,
}
