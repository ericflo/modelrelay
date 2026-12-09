//! Quoting text for the bash scripts the fleet generates.

/// Wraps `text` in single quotes so bash takes it as one literal word.
#[must_use]
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Wraps `text` in double quotes: one word, with `$VARIABLE` references
/// still expanded, as a Dockerfile's `ENV` and `WORKDIR` expect. Quotes,
/// backslashes and backticks are taken literally.
#[must_use]
pub fn double_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_quotes_survive() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's $HOME"), "'it'\\''s $HOME'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn double_quotes_keep_variables() {
        assert_eq!(double_quote("/opt/$NAME"), "\"/opt/$NAME\"");
        assert_eq!(
            double_quote("a \"b\" `c` \\"),
            "\"a \\\"b\\\" \\`c\\` \\\\\""
        );
    }
}
