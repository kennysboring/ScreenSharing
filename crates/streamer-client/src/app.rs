//! What the program is called: only `desktop/app.env` says it, for the panel and for the shortcut.

const TEXT: &str = include_str!("../desktop/app.env");

/// The name people see.
pub fn name() -> &'static str {
    value(TEXT, "APP_NAME").unwrap_or("streamer-client")
}

fn value(text: &'static str, key: &str) -> Option<&'static str> {
    let mut lines = text.lines();
    let value = lines.find_map(|line| line.strip_prefix(key)?.strip_prefix('='))?;
    let value = value.trim().trim_matches('"');
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_everything_the_shortcut_needs_is_there() {
        for key in ["APP_NAME", "APP_COMMENT", "APP_ID"] {
            assert!(value(TEXT, key).is_some(), "{key}");
        }
        assert_eq!(value("# A=\"no\"\nA=\"a b\"\n", "A"), Some("a b"));
        // The page's own text would need escapes with these
        assert!(!name().contains(['<', '&', '"', '{']));
    }
}
