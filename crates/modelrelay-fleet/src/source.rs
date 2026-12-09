//! The one "source" field of a virtual model.
//!
//! The rule is the owner's: if the text parses as an `http(s)` URL it is a
//! URL to a model file or archive; anything else is a Hugging Face path.
//! Hugging Face's own page and file URLs are recognised and turned back into
//! paths, so pasting a link from the browser does the expected thing.

/// Where a model's weights come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSource {
    /// Nothing was given. Only the Dockerfile runtime allows this.
    None,
    /// A Hugging Face repository, or part of one.
    HuggingFace {
        /// `org/name`, or a bare `name`.
        repo: String,
        /// Branch, tag or commit, when one was given with `@rev`.
        revision: Option<String>,
        /// A file inside the repository, when the path points at one.
        file: Option<String>,
        /// A quantization tag given as `repo:TAG`, as llama.cpp takes it.
        quant: Option<String>,
    },
    /// A URL to a model file, to an archive of a model directory, or to a
    /// directory of model files. Which one is found out on the machine.
    Url(String),
}

impl ModelSource {
    /// The URL to download from when this source must be fetched as a file:
    /// the URL itself, or the `resolve` URL of a Hugging Face file.
    #[must_use]
    pub fn download_url(&self) -> Option<String> {
        match self {
            Self::Url(url) => Some(url.clone()),
            Self::HuggingFace {
                repo,
                revision,
                file: Some(file),
                ..
            } => Some(format!(
                "https://huggingface.co/{repo}/resolve/{}/{file}",
                revision.as_deref().unwrap_or("main")
            )),
            _ => None,
        }
    }
}

/// Parses the source field.
///
/// # Errors
///
/// Returns a sentence for the owner when the text is neither a usable URL
/// nor a plausible Hugging Face path.
pub fn parse_source(raw: &str) -> Result<ModelSource, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(ModelSource::None);
    }
    if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("the source must not contain spaces or line breaks".to_string());
    }
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return parse_url(text);
    }
    let path = text
        .strip_prefix("hf://")
        .or_else(|| text.strip_prefix("hf:"))
        .unwrap_or(text);
    parse_hf_path(path)
}

fn parse_url(url: &str) -> Result<ModelSource, String> {
    let after_scheme = url.split_once("://").map_or("", |(_, rest)| rest);
    let (authority, path_and_query) = after_scheme
        .split_once('/')
        .map_or((after_scheme, ""), |(host, rest)| (host, rest));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() || !host.contains(|c: char| c.is_ascii_alphanumeric()) {
        return Err("the source URL has no host".to_string());
    }
    if matches!(
        host.as_str(),
        "huggingface.co" | "www.huggingface.co" | "hf.co"
    ) && let Some(source) = parse_hf_url_path(path_and_query)
    {
        return Ok(source);
    }
    Ok(ModelSource::Url(url.to_string()))
}

/// Recognises `org/repo`, `org/repo/tree/rev`, and
/// `org/repo/(resolve|blob)/rev/path` on huggingface.co.
fn parse_hf_url_path(path_and_query: &str) -> Option<ModelSource> {
    let path = path_and_query
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    let parts = path.split('/').collect::<Vec<_>>();
    // Dataset and Space pages are not models.
    if matches!(
        parts.first(),
        Some(&("datasets" | "spaces" | "api" | "docs"))
    ) {
        return None;
    }
    let [org, name, rest @ ..] = parts.as_slice() else {
        return None;
    };
    if !valid_repo_part(org) || !valid_repo_part(name) {
        return None;
    }
    let repo = format!("{org}/{name}");
    match rest {
        [] => Some(ModelSource::HuggingFace {
            repo,
            revision: None,
            file: None,
            quant: None,
        }),
        ["tree", revision] => Some(ModelSource::HuggingFace {
            repo,
            revision: Some((*revision).to_string()).filter(|rev| rev != "main"),
            file: None,
            quant: None,
        }),
        ["resolve" | "blob", revision, file @ ..] if !file.is_empty() => {
            Some(ModelSource::HuggingFace {
                repo,
                revision: Some((*revision).to_string()).filter(|rev| rev != "main"),
                file: Some(file.join("/")),
                quant: None,
            })
        }
        _ => None,
    }
}

fn valid_repo_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 96
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !part.starts_with(['.', '-'])
}

fn parse_hf_path(path: &str) -> Result<ModelSource, String> {
    let (path, revision) = match path.rsplit_once('@') {
        Some((before, rev)) if !rev.is_empty() && !rev.contains('/') => {
            (before, Some(rev.to_string()))
        }
        Some(_) => return Err("a revision is written as `org/repo@revision`".to_string()),
        None => (path, None),
    };
    let (path, quant) = match path.rsplit_once(':') {
        Some((before, tag)) if !tag.is_empty() && !tag.contains('/') => {
            (before, Some(tag.to_string()))
        }
        Some(_) => return Err("a quantization is written as `org/repo:Q4_K_M`".to_string()),
        None => (path, None),
    };
    let parts = path.trim_matches('/').split('/').collect::<Vec<_>>();
    let (repo, file) = match parts.as_slice() {
        [name] if valid_repo_part(name) => ((*name).to_string(), None),
        [org, name] if valid_repo_part(org) && valid_repo_part(name) => {
            (format!("{org}/{name}"), None)
        }
        [org, name, file @ ..] if valid_repo_part(org) && valid_repo_part(name) => {
            if file.iter().any(|part| part.is_empty() || *part == "..") {
                return Err("the file path inside the repository is not valid".to_string());
            }
            (format!("{org}/{name}"), Some(file.join("/")))
        }
        _ => {
            return Err(format!(
                "`{path}` is neither an http(s) URL nor a Hugging Face path like `org/repo`"
            ));
        }
    };
    if file.is_some() && quant.is_some() {
        return Err("give a file path or a quantization tag, not both".to_string());
    }
    Ok(ModelSource::HuggingFace {
        repo,
        revision,
        file,
        quant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hf(
        repo: &str,
        revision: Option<&str>,
        file: Option<&str>,
        quant: Option<&str>,
    ) -> ModelSource {
        ModelSource::HuggingFace {
            repo: repo.to_string(),
            revision: revision.map(str::to_string),
            file: file.map(str::to_string),
            quant: quant.map(str::to_string),
        }
    }

    #[test]
    fn plain_paths_are_hugging_face() {
        assert_eq!(
            parse_source("Qwen/Qwen3-8B"),
            Ok(hf("Qwen/Qwen3-8B", None, None, None))
        );
        assert_eq!(parse_source(" gpt2 "), Ok(hf("gpt2", None, None, None)));
        assert_eq!(
            parse_source("org/repo@refs-pr-3"),
            Ok(hf("org/repo", Some("refs-pr-3"), None, None))
        );
        assert_eq!(
            parse_source("unsloth/Qwen3-8B-GGUF:Q4_K_M"),
            Ok(hf("unsloth/Qwen3-8B-GGUF", None, None, Some("Q4_K_M")))
        );
        assert_eq!(
            parse_source("org/repo/sub/model-q5.gguf"),
            Ok(hf("org/repo", None, Some("sub/model-q5.gguf"), None))
        );
        assert_eq!(
            parse_source("hf://org/repo"),
            Ok(hf("org/repo", None, None, None))
        );
    }

    #[test]
    fn urls_are_urls() {
        assert_eq!(
            parse_source("https://example.com/ckpt/step-900.tar.gz?sig=abc"),
            Ok(ModelSource::Url(
                "https://example.com/ckpt/step-900.tar.gz?sig=abc".to_string()
            ))
        );
        assert_eq!(
            parse_source("HTTP://10.0.0.5:9000/model.gguf"),
            Ok(ModelSource::Url(
                "HTTP://10.0.0.5:9000/model.gguf".to_string()
            ))
        );
    }

    #[test]
    fn hugging_face_links_become_paths() {
        assert_eq!(
            parse_source("https://huggingface.co/Qwen/Qwen3-8B"),
            Ok(hf("Qwen/Qwen3-8B", None, None, None))
        );
        assert_eq!(
            parse_source("https://huggingface.co/Qwen/Qwen3-8B/tree/v2"),
            Ok(hf("Qwen/Qwen3-8B", Some("v2"), None, None))
        );
        assert_eq!(
            parse_source("https://huggingface.co/org/repo/blob/main/q/model.gguf?download=true"),
            Ok(hf("org/repo", None, Some("q/model.gguf"), None))
        );
        // Not a model page: left as a plain URL.
        assert_eq!(
            parse_source("https://huggingface.co/datasets/org/data"),
            Ok(ModelSource::Url(
                "https://huggingface.co/datasets/org/data".to_string()
            ))
        );
    }

    #[test]
    fn download_url_resolves_files() {
        assert_eq!(
            hf("org/repo", Some("v2"), Some("a/b.gguf"), None).download_url(),
            Some("https://huggingface.co/org/repo/resolve/v2/a/b.gguf".to_string())
        );
        assert_eq!(hf("org/repo", None, None, None).download_url(), None);
    }

    #[test]
    fn bad_sources_are_explained() {
        assert!(parse_source("two words").is_err());
        assert!(parse_source("https:///nohost").is_err());
        assert!(parse_source("org/repo/../etc/passwd").is_err());
        assert!(parse_source("org/repo/file.gguf:Q4").is_err());
        assert_eq!(parse_source(""), Ok(ModelSource::None));
    }
}
