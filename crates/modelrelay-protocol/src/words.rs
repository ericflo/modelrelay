//! Command lines as their owners type them: splitting one into words, and
//! writing words back as one.
//!
//! A virtual model's arguments are stored as words, each handed to the
//! server untouched. People write and read them as a command line, so the
//! two forms have to agree exactly: `split_words(&join_words(w)) == w`.

use std::fmt;

use serde::Deserializer;
use serde::de::{Error, SeqAccess, Visitor};

/// Splits text typed as on a command line into its words.
///
/// Spaces, tabs and line breaks separate words. Single quotes keep
/// everything between them as it is. Double quotes do too, except that a
/// backslash before `"`, `\`, `$` or a backquote stands for that character.
/// Outside quotes a backslash makes the next character ordinary, and a
/// backslash at the end of a line joins it to the next, as in a pasted
/// multi-line command. Nothing else is interpreted: `$NAME`, `*`, `~` and
/// `#` are ordinary characters.
///
/// # Errors
///
/// Returns a sentence for the owner when a quote is never closed.
pub fn split_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    // A word can be empty (`''`), so whether one has begun is kept apart
    // from what it holds.
    let mut begun = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if begun {
                    words.push(std::mem::take(&mut word));
                    begun = false;
                }
            }
            '\'' => {
                begun = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => word.push(inner),
                        None => return Err(unclosed('\'')),
                    }
                }
            }
            '"' => {
                begun = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => word.push(escaped),
                            Some('\n') => {}
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(unclosed('"')),
                        },
                        Some(inner) => word.push(inner),
                        None => return Err(unclosed('"')),
                    }
                }
            }
            '\\' => match chars.next() {
                // A line continuation, or the backslash that ends a command
                // copied without its last line.
                Some('\n') | None => {}
                // The same continuation with the other kind of line ending.
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                }
                Some(escaped) => {
                    begun = true;
                    word.push(escaped);
                }
            },
            other => {
                begun = true;
                word.push(other);
            }
        }
    }
    if begun {
        words.push(word);
    }
    Ok(words)
}

fn unclosed(quote: char) -> String {
    format!("the arguments open a {quote} quote and never close it")
}

/// Writes one word so that a shell, and [`split_words`], read it back as
/// exactly that word: as it is when it holds nothing a shell would
/// interpret, in single quotes otherwise.
#[must_use]
pub fn quote_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Writes words as one command line that [`split_words`] reads back as the
/// same words.
#[must_use]
pub fn join_words(words: &[String]) -> String {
    words
        .iter()
        .map(|word| quote_word(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Deserializes arguments given either as a list of words or as one string
/// holding a command line.
///
/// # Errors
///
/// Fails when the value is neither, or the string leaves a quote open.
pub fn words_or_line<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct Words;

    impl<'de> Visitor<'de> for Words {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a list of arguments, or one string typed as on a command line")
        }

        fn visit_str<E: Error>(self, line: &str) -> Result<Self::Value, E> {
            split_words(line).map_err(E::custom)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut words = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(256));
            while let Some(word) = seq.next_element::<String>()? {
                words.push(word);
            }
            Ok(words)
        }
    }

    deserializer.deserialize_any(Words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(text: &str) -> Vec<String> {
        split_words(text).expect("splits")
    }

    #[test]
    fn words_split_on_any_whitespace() {
        assert_eq!(
            split("--enable-auto-tool-choice  --tool-call-parser\thermes\n--seed 7\r\n"),
            [
                "--enable-auto-tool-choice",
                "--tool-call-parser",
                "hermes",
                "--seed",
                "7"
            ]
        );
        assert_eq!(split(""), [] as [String; 0]);
        assert_eq!(split(" \n\t "), [] as [String; 0]);
    }

    #[test]
    fn a_command_pasted_over_several_lines_is_one_command() {
        let pasted = "--enable-auto-tool-choice \\\n    --reasoning-parser qwen3 \\\r\n    --tool-call-parser qwen3_coder \\";
        assert_eq!(
            split(pasted),
            [
                "--enable-auto-tool-choice",
                "--reasoning-parser",
                "qwen3",
                "--tool-call-parser",
                "qwen3_coder"
            ]
        );
    }

    #[test]
    fn quotes_keep_a_word_together() {
        assert_eq!(
            split(r#"--chat-template '{{ messages }} it''s' --override-kwargs "{\"a\": 1}""#),
            [
                "--chat-template",
                "{{ messages }} its",
                "--override-kwargs",
                r#"{"a": 1}"#
            ]
        );
        // Single quotes keep everything; double quotes keep a backslash
        // that escapes nothing.
        assert_eq!(
            split(r#"'a\b $HOME' "a\b \$1 `""#),
            [r"a\b $HOME", r"a\b $1 `"]
        );
        assert_eq!(split(r"one\ word '' x"), ["one word", "", "x"]);
        assert_eq!(
            split("--stop=\"line one\nline two\""),
            ["--stop=line one\nline two"]
        );
    }

    #[test]
    fn nothing_but_quotes_and_backslashes_is_interpreted() {
        assert_eq!(
            split("$HOME/*.gguf ~ #not-a-comment a;b|c"),
            ["$HOME/*.gguf", "~", "#not-a-comment", "a;b|c"]
        );
    }

    #[test]
    fn an_open_quote_is_refused() {
        assert_eq!(
            split_words("--chat-template 'abc").unwrap_err(),
            "the arguments open a ' quote and never close it"
        );
        assert!(split_words("\"abc").is_err());
        assert!(split_words("\"abc\\").is_err());
    }

    #[test]
    fn joined_words_split_back_into_the_same_words() {
        let cases: [&[&str]; 6] = [
            &[],
            &["--trust-remote-code", "--port=8000", "a/b:c@d,e+f%g"],
            &["", " ", "it's", "\"double\"", "back\\slash"],
            &["line\nbreak", "tab\there", "{\"json\": [1, 2]}"],
            &["$HOME", "*", "~", "#", "a b  c", "'", "''", "\\"],
            &["héllo wörld", "模型", "\r\n"],
        ];
        for case in cases {
            let words: Vec<String> = case.iter().map(ToString::to_string).collect();
            let line = join_words(&words);
            assert_eq!(split(&line), words, "through {line:?}");
        }
        assert_eq!(
            join_words(&["--stop".to_string(), "a b".to_string(), String::new()]),
            "--stop 'a b' ''"
        );
    }

    #[test]
    fn arguments_as_the_dashboard_writes_them_read_back() {
        // One option to a line, quoted the way its script quotes.
        let shown = "--trust-remote-code\n--tool-call-parser qwen3_coder\n\
                     --chat-template '{{ m['\\''content'\\''] }}\n{% endfor %}'\n'--x={\"a\": 1}' ''";
        assert_eq!(
            split(shown),
            [
                "--trust-remote-code",
                "--tool-call-parser",
                "qwen3_coder",
                "--chat-template",
                "{{ m['content'] }}\n{% endfor %}",
                "--x={\"a\": 1}",
                ""
            ]
        );
    }

    #[test]
    fn arguments_arrive_as_a_list_or_as_a_line() {
        #[derive(serde::Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "words_or_line")]
            args: Vec<String>,
        }
        let list: Holder = serde_json::from_str(r#"{"args": ["--a", "b c"]}"#).expect("list");
        assert_eq!(list.args, ["--a", "b c"]);
        let line: Holder = serde_json::from_str(r#"{"args": "--a 'b c'"}"#).expect("line");
        assert_eq!(line.args, ["--a", "b c"]);
        let none: Holder = serde_json::from_str("{}").expect("none");
        assert_eq!(none.args, [] as [String; 0]);
        let open = serde_json::from_str::<Holder>(r#"{"args": "--a 'b"}"#)
            .err()
            .expect("refused")
            .to_string();
        assert!(open.contains("never close it"), "{open}");
        let wrong = serde_json::from_str::<Holder>(r#"{"args": 7}"#)
            .err()
            .expect("refused")
            .to_string();
        assert!(wrong.contains("a list of arguments"), "{wrong}");
    }
}
