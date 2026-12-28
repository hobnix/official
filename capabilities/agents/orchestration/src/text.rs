//! Untrusted text before it is stored (ADR 0052 A5): no control characters, limited length.

/// At most `max` characters, without control characters except newline and tab.
pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(max)
        .collect()
}

/// The name of a subagent (A20): at most 32 characters of `[a-z0-9-]`, else nothing.
pub(crate) fn subagent(name: Option<&str>) -> Option<&str> {
    name.filter(|n| {
        (1..=32).contains(&n.len())
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}
