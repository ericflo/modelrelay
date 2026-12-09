//! The Dockerfile runtime.
//!
//! None of the GPU clouds here can run `docker build`: they start a
//! container from an image and a command. So a pasted Dockerfile is not
//! built. Its `FROM` image is what gets rented, and the rest of it is
//! replayed at boot inside that image, in order: `ENV` and `ARG` become
//! exports, `WORKDIR` a `cd`, `RUN` a command, and `CMD`/`ENTRYPOINT` the
//! server to start. That covers what a Dockerfile without a build context
//! can do anyway; what needs a context (`COPY` of local files) or a builder
//! (several stages) is refused when the model is registered.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::shell::{double_quote, quote};

/// A Dockerfile turned into something a rented container can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerfilePlan {
    /// The `FROM` image.
    pub image: String,
    /// Bash that replays the build steps, to run before the server starts.
    pub setup: String,
    /// The bash command line that starts the server, from `ENTRYPOINT`/`CMD`.
    pub command: Option<String>,
    /// The first `EXPOSE`d port.
    pub port: Option<u16>,
    /// Instructions that were accepted but do less than they would in Docker.
    pub warnings: Vec<String>,
}

#[derive(Debug)]
struct Instruction {
    line: usize,
    keyword: String,
    rest: String,
    heredoc: Option<Heredoc>,
}

#[derive(Debug)]
struct Heredoc {
    body: String,
}

/// A `CMD` or `ENTRYPOINT` value.
#[derive(Debug, Clone)]
enum Command {
    Exec(Vec<String>),
    Shell(String),
}

/// Parses a Dockerfile into a boot plan.
///
/// # Errors
///
/// Returns a sentence naming the line and what to do instead when the
/// Dockerfile uses something that cannot be replayed at boot.
#[allow(clippy::too_many_lines)]
pub fn parse_dockerfile(text: &str) -> Result<DockerfilePlan, String> {
    let instructions = split_instructions(text)?;
    let mut build_args: HashMap<String, String> = HashMap::new();
    let mut image: Option<String> = None;
    let mut setup = String::new();
    let mut warnings = Vec::new();
    let mut shell = vec!["/bin/sh".to_string(), "-c".to_string()];
    let mut entrypoint: Option<Command> = None;
    let mut cmd: Option<Command> = None;
    let mut port = None;

    for instruction in &instructions {
        let line = instruction.line;
        let rest = instruction.rest.trim();
        if image.is_none() && !matches!(instruction.keyword.as_str(), "FROM" | "ARG") {
            return Err(format!(
                "line {line}: the Dockerfile must start with FROM (found {})",
                instruction.keyword
            ));
        }
        match instruction.keyword.as_str() {
            "FROM" => {
                if image.is_some() {
                    return Err(format!(
                        "line {line}: multi-stage builds cannot be replayed at boot. Build the \
                         image, push it to a registry, and use a one-stage `FROM your/image`."
                    ));
                }
                let mut words = rest.split_whitespace().filter(|w| !w.starts_with("--"));
                let name = words
                    .next()
                    .ok_or_else(|| format!("line {line}: FROM needs an image"))?;
                let name = substitute_args(name, &build_args);
                if name.eq_ignore_ascii_case("scratch") {
                    return Err(format!(
                        "line {line}: `FROM scratch` has no shell to replay the build in"
                    ));
                }
                if name.contains('$') {
                    return Err(format!(
                        "line {line}: FROM uses a build argument with no default value"
                    ));
                }
                image = Some(name);
            }
            "ARG" => {
                for word in rest.split_whitespace() {
                    if let Some((name, value)) = word.split_once('=') {
                        if image.is_none() {
                            build_args.insert(name.to_string(), unquote(value));
                        } else {
                            let _ = writeln!(setup, "export {word}");
                        }
                    }
                }
            }
            "ENV" => {
                let Some(first) = rest.split_whitespace().next() else {
                    return Err(format!("line {line}: ENV needs a name and a value"));
                };
                if first.contains('=') {
                    let _ = writeln!(setup, "export {rest}");
                } else {
                    // The legacy form: `ENV NAME the rest is the value`.
                    let value = rest[first.len()..].trim();
                    let _ = writeln!(setup, "export {first}={}", double_quote(value));
                }
            }
            "WORKDIR" => {
                if rest.is_empty() {
                    return Err(format!("line {line}: WORKDIR needs a path"));
                }
                let dir = double_quote(rest);
                step(
                    &mut setup,
                    line,
                    "WORKDIR",
                    &format!("mkdir -p {dir} && cd {dir}"),
                );
            }
            "RUN" => {
                let (flags, body) = split_flags(rest);
                if !flags.is_empty() {
                    warnings.push(format!(
                        "line {line}: RUN flags ({}) are ignored",
                        flags.join(" ")
                    ));
                }
                let command = run_command(body, instruction.heredoc.as_ref(), &shell, line)?;
                step(&mut setup, line, "RUN", &command);
            }
            "COPY" | "ADD" => {
                let command = copy_command(
                    &instruction.keyword,
                    rest,
                    instruction.heredoc.as_ref(),
                    line,
                )?;
                step(&mut setup, line, &instruction.keyword, &command);
            }
            "CMD" => cmd = Some(parse_command(rest, line)?),
            "ENTRYPOINT" => entrypoint = Some(parse_command(rest, line)?),
            "EXPOSE" => {
                if port.is_none() {
                    port = rest
                        .split_whitespace()
                        .next()
                        .and_then(|word| word.split('/').next())
                        .and_then(|number| number.parse().ok());
                }
            }
            "SHELL" => match parse_command(rest, line)? {
                Command::Exec(argv) if !argv.is_empty() => shell = argv,
                _ => return Err(format!("line {line}: SHELL takes a JSON array")),
            },
            "USER" => warnings.push(format!(
                "line {line}: USER is ignored; the server runs as the container's user"
            )),
            "HEALTHCHECK" => warnings.push(format!(
                "line {line}: HEALTHCHECK is ignored; set the model's health path instead"
            )),
            "LABEL" | "MAINTAINER" | "VOLUME" | "STOPSIGNAL" | "ONBUILD" => {}
            other => return Err(format!("line {line}: unknown instruction {other}")),
        }
    }

    let image = image.ok_or_else(|| "the Dockerfile has no FROM line".to_string())?;
    Ok(DockerfilePlan {
        image,
        setup,
        command: server_command(entrypoint, cmd, &shell),
        port,
        warnings,
    })
}

/// Appends one replayed step, failing the boot with the line number if it fails.
fn step(setup: &mut String, line: usize, keyword: &str, command: &str) {
    let _ = writeln!(
        setup,
        "mr_log {}",
        quote(&format!("Dockerfile line {line}: {keyword}"))
    );
    let _ = writeln!(
        setup,
        "{command} || mr_fail {}",
        quote(&format!("Dockerfile line {line} ({keyword}) failed"))
    );
}

/// Docker's rule: an exec-form `ENTRYPOINT` takes `CMD` as its arguments; a
/// shell-form one ignores it.
fn server_command(
    entrypoint: Option<Command>,
    cmd: Option<Command>,
    shell: &[String],
) -> Option<String> {
    let in_shell = |line: &str| {
        let mut words = shell.iter().map(|word| quote(word)).collect::<Vec<_>>();
        words.push(quote(line));
        words.join(" ")
    };
    let join = |words: &[String]| words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
    match (entrypoint, cmd) {
        (Some(Command::Shell(line)), _) | (None, Some(Command::Shell(line))) => {
            Some(in_shell(&line))
        }
        (Some(Command::Exec(mut entry)), cmd) => {
            if let Some(Command::Exec(args)) = cmd {
                entry.extend(args);
            }
            (!entry.is_empty()).then(|| join(&entry))
        }
        (None, Some(Command::Exec(args))) => (!args.is_empty()).then(|| join(&args)),
        (None, None) => None,
    }
}

fn parse_command(rest: &str, line: usize) -> Result<Command, String> {
    if rest.starts_with('[') {
        let argv: Vec<String> = serde_json::from_str(rest)
            .map_err(|_| format!("line {line}: the JSON array is not valid (use double quotes)"))?;
        Ok(Command::Exec(argv))
    } else if rest.is_empty() {
        Err(format!("line {line}: the instruction needs a command"))
    } else {
        Ok(Command::Shell(rest.to_string()))
    }
}

fn run_command(
    body: &str,
    heredoc: Option<&Heredoc>,
    shell: &[String],
    line: usize,
) -> Result<String, String> {
    let shell_words = shell.iter().map(|word| quote(word)).collect::<Vec<_>>();
    if let Some(heredoc) = heredoc {
        let before = body.split("<<").next().unwrap_or("").trim();
        let delimiter = heredoc_delimiter(&heredoc.body);
        // `RUN <<EOF` feeds the body to the shell; `RUN python3 <<EOF` feeds
        // it to that command.
        let reader = if before.is_empty() {
            shell
                .first()
                .map_or_else(|| "/bin/sh".to_string(), |sh| quote(sh))
        } else {
            before.to_string()
        };
        return Ok(format!(
            "{reader} <<'{delimiter}'\n{}{delimiter}\n:",
            heredoc.body
        ));
    }
    match parse_command(body, line)? {
        Command::Exec(argv) => Ok(argv.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")),
        Command::Shell(command) => Ok(format!("{} {}", shell_words.join(" "), quote(&command))),
    }
}

fn copy_command(
    keyword: &str,
    rest: &str,
    heredoc: Option<&Heredoc>,
    line: usize,
) -> Result<String, String> {
    let (flags, body) = split_flags(rest);
    if flags.iter().any(|flag| flag.starts_with("--from")) {
        return Err(format!(
            "line {line}: `{keyword} --from` copies from another build stage, which cannot be \
             replayed at boot"
        ));
    }
    let mode = flags
        .iter()
        .find_map(|flag| flag.strip_prefix("--chmod="))
        .filter(|mode| {
            mode.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-=,".contains(c))
        });
    let words = body.split_whitespace().collect::<Vec<_>>();
    let no_context = || {
        format!(
            "line {line}: {keyword} needs files from a build context, and a pasted Dockerfile \
             has none. Write the file inline with a heredoc (`COPY <<EOF /path`), fetch it with \
             `ADD https://...`, or download it in a RUN step."
        )
    };

    if let Some(heredoc) = heredoc {
        let dest = words
            .iter()
            .rev()
            .find(|word| !word.starts_with("<<"))
            .ok_or_else(|| format!("line {line}: {keyword} needs a destination"))?;
        let dest = double_quote(dest);
        let delimiter = heredoc_delimiter(&heredoc.body);
        let mut command = format!(
            "mkdir -p \"$(dirname {dest})\" && cat > {dest} <<'{delimiter}'\n{}{delimiter}\n",
            heredoc.body
        );
        match mode {
            Some(mode) => {
                let _ = write!(command, "chmod {mode} {dest}");
            }
            None => command.push(':'),
        }
        return Ok(command);
    }

    let [sources @ .., dest] = words.as_slice() else {
        return Err(format!(
            "line {line}: {keyword} needs a source and a destination"
        ));
    };
    if sources.is_empty() {
        return Err(format!(
            "line {line}: {keyword} needs a source and a destination"
        ));
    }
    let is_url = |source: &&str| source.starts_with("http://") || source.starts_with("https://");
    if !sources.iter().all(is_url) {
        return Err(no_context());
    }
    let mut commands = Vec::new();
    for source in sources {
        let name = source
            .split(['?', '#'])
            .next()
            .and_then(|path| path.rsplit('/').next())
            .filter(|name| !name.is_empty())
            .unwrap_or("download");
        // Docker's rule: a destination ending in `/` is a directory.
        let target = if dest.ends_with('/') || sources.len() > 1 {
            format!("{}/{name}", dest.trim_end_matches('/'))
        } else {
            (*dest).to_string()
        };
        let target = double_quote(&target);
        let mut command = format!("mr_fetch {} {target}", quote(source));
        if let Some(mode) = mode {
            let _ = write!(command, " && chmod {mode} {target}");
        }
        commands.push(command);
    }
    Ok(commands.join(" && "))
}

/// Splits leading `--flag` words off an instruction's arguments.
fn split_flags(rest: &str) -> (Vec<&str>, &str) {
    let mut flags = Vec::new();
    let mut remaining = rest.trim_start();
    while remaining.starts_with("--") {
        let end = remaining
            .find(char::is_whitespace)
            .unwrap_or(remaining.len());
        flags.push(&remaining[..end]);
        remaining = remaining[end..].trim_start();
    }
    (flags, remaining)
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    for quote in ['"', '\''] {
        if trimmed.len() >= 2 && trimmed.starts_with(quote) && trimmed.ends_with(quote) {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

/// Replaces `${NAME}`, `${NAME:-default}` and `$NAME` with build-argument values.
fn substitute_args(text: &str, args: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(braced) = after.strip_prefix('{') {
            let Some(end) = braced.find('}') else {
                out.push('$');
                rest = after;
                continue;
            };
            let inner = &braced[..end];
            let (name, default) = inner
                .split_once(":-")
                .map_or((inner, None), |(name, default)| (name, Some(default)));
            match args.get(name).map(String::as_str).or(default) {
                Some(value) => out.push_str(value),
                None => {
                    let _ = write!(out, "${{{inner}}}");
                }
            }
            rest = &braced[end + 1..];
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            let name = &after[..end];
            match args.get(name) {
                Some(value) if !name.is_empty() => out.push_str(value),
                _ => {
                    out.push('$');
                    out.push_str(name);
                }
            }
            rest = &after[end..];
        }
    }
    out.push_str(rest);
    out
}

/// A heredoc delimiter that does not occur as a line of `body`.
fn heredoc_delimiter(body: &str) -> String {
    let mut delimiter = "MR_EOF".to_string();
    while body.lines().any(|line| line == delimiter) {
        delimiter.push('_');
    }
    delimiter
}

/// Finds a heredoc marker (`<<EOF`, `<<-EOF`, `<<"EOF"`) in an instruction.
fn heredoc_marker(rest: &str) -> Option<(String, bool)> {
    let start = rest.find("<<")?;
    let after = &rest[start + 2..];
    // `<<<` is a here-string, not a heredoc.
    if after.starts_with('<') {
        return None;
    }
    let (after, strip_tabs) = after
        .strip_prefix('-')
        .map_or((after, false), |stripped| (stripped, true));
    let word = after
        .split_whitespace()
        .next()?
        .trim_matches(|c| c == '"' || c == '\'');
    let valid = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| (word.to_string(), strip_tabs))
}

/// Splits Dockerfile text into instructions, joining continued lines and
/// collecting heredoc bodies.
fn split_instructions(text: &str) -> Result<Vec<Instruction>, String> {
    let lines = text.lines().collect::<Vec<_>>();
    let mut instructions = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let first_line = index + 1;
        let trimmed = lines[index].trim();
        index += 1;
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut logical = String::new();
        let mut current = trimmed.to_string();
        loop {
            if let Some(continued) = current.strip_suffix('\\') {
                logical.push_str(continued);
                // Comment and blank lines inside a continuation are skipped.
                loop {
                    let Some(next) = lines.get(index) else {
                        current = String::new();
                        break;
                    };
                    index += 1;
                    let next = next.trim();
                    if next.is_empty() || next.starts_with('#') {
                        continue;
                    }
                    current = next.to_string();
                    break;
                }
                if current.is_empty() {
                    break;
                }
            } else {
                logical.push_str(&current);
                break;
            }
        }
        let logical = logical.trim().to_string();
        let (keyword, rest) = logical
            .split_once(char::is_whitespace)
            .map_or((logical.as_str(), ""), |(keyword, rest)| {
                (keyword, rest.trim())
            });
        let keyword = keyword.to_ascii_uppercase();
        let mut heredoc = None;
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD")
            && let Some((delimiter, strip_tabs)) = heredoc_marker(rest)
        {
            let mut body = String::new();
            let mut closed = false;
            while let Some(raw) = lines.get(index) {
                index += 1;
                let content = if strip_tabs {
                    raw.trim_start_matches('\t')
                } else {
                    raw
                };
                if content.trim_end() == delimiter {
                    closed = true;
                    break;
                }
                body.push_str(content);
                body.push('\n');
            }
            if !closed {
                return Err(format!(
                    "line {first_line}: the heredoc is never closed with `{delimiter}`"
                ));
            }
            heredoc = Some(Heredoc { body });
        }
        instructions.push(Instruction {
            line: first_line,
            keyword,
            rest: rest.to_string(),
            heredoc,
        });
    }
    Ok(instructions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_a_typical_server_dockerfile() {
        let plan = parse_dockerfile(
            "# syntax=docker/dockerfile:1\n\
             ARG TAG=3.12-slim\n\
             FROM python:${TAG}\n\
             ENV PIP_NO_CACHE_DIR=1 APP_HOME=\"/srv/app\"\n\
             WORKDIR /srv/app\n\
             RUN pip install fastapi \\\n    uvicorn\n\
             EXPOSE 9000/tcp\n\
             CMD [\"uvicorn\", \"app:api\", \"--port\", \"9000\"]\n",
        )
        .expect("plan");
        assert_eq!(plan.image, "python:3.12-slim");
        assert_eq!(plan.port, Some(9000));
        assert!(
            plan.setup
                .contains("export PIP_NO_CACHE_DIR=1 APP_HOME=\"/srv/app\"")
        );
        assert!(
            plan.setup
                .contains("mkdir -p \"/srv/app\" && cd \"/srv/app\"")
        );
        assert!(
            plan.setup
                .contains("'/bin/sh' '-c' 'pip install fastapi uvicorn'")
        );
        assert!(
            plan.setup
                .contains("mr_fail 'Dockerfile line 6 (RUN) failed'")
        );
        assert_eq!(
            plan.command.as_deref(),
            Some("'uvicorn' 'app:api' '--port' '9000'")
        );
        assert_eq!(plan.warnings, Vec::<String>::new());
    }

    #[test]
    fn entrypoint_and_cmd_combine_like_docker() {
        let plan = parse_dockerfile(
            "FROM ubuntu:24.04\nENTRYPOINT [\"python3\", \"serve.py\"]\nCMD [\"--port\", \"8000\"]\n",
        )
        .expect("plan");
        assert_eq!(
            plan.command.as_deref(),
            Some("'python3' 'serve.py' '--port' '8000'")
        );

        let shell_form = parse_dockerfile("FROM ubuntu:24.04\nCMD python3 serve.py --port $PORT\n")
            .expect("plan");
        assert_eq!(
            shell_form.command.as_deref(),
            Some("'/bin/sh' '-c' 'python3 serve.py --port $PORT'")
        );

        let none = parse_dockerfile("FROM ubuntu:24.04\nRUN true\n").expect("plan");
        assert_eq!(none.command, None);
    }

    #[test]
    fn heredocs_write_files_and_run_scripts() {
        let plan = parse_dockerfile(
            "FROM python:3.12\n\
             COPY --chmod=755 <<EOF /app/serve.py\n\
             import os\n\
             print('it''s $HOME')\n\
             EOF\n\
             RUN <<EOT\n\
             set -e\n\
             echo built\n\
             EOT\n\
             CMD [\"python3\", \"/app/serve.py\"]\n",
        )
        .expect("plan");
        assert!(
            plan.setup
                .contains("cat > \"/app/serve.py\" <<'MR_EOF'\nimport os\n")
        );
        assert!(plan.setup.contains("chmod 755 \"/app/serve.py\""));
        assert!(
            plan.setup
                .contains("'/bin/sh' <<'MR_EOF'\nset -e\necho built\nMR_EOF\n")
        );
    }

    #[test]
    fn add_url_downloads() {
        let plan = parse_dockerfile(
            "FROM ubuntu:24.04\nADD https://example.com/w/model.bin?sig=1 /models/\nCMD [\"serve\"]\n",
        )
        .expect("plan");
        assert!(
            plan.setup
                .contains("mr_fetch 'https://example.com/w/model.bin?sig=1' \"/models/model.bin\"")
        );
    }

    #[test]
    fn what_cannot_be_replayed_is_refused_with_advice() {
        let copy = parse_dockerfile("FROM ubuntu:24.04\nCOPY . /app\n").expect_err("refused");
        assert!(copy.contains("line 2") && copy.contains("heredoc"));

        let stages = parse_dockerfile("FROM rust AS build\nRUN cargo build\nFROM debian\n")
            .expect_err("refused");
        assert!(stages.contains("line 3") && stages.contains("multi-stage"));

        assert!(
            parse_dockerfile("RUN echo hi\n")
                .expect_err("refused")
                .contains("FROM")
        );
        assert!(parse_dockerfile("FROM scratch\n").is_err());
        assert!(parse_dockerfile("FROM ubuntu\nBOGUS x\n").is_err());
        assert!(parse_dockerfile("FROM ubuntu\nRUN <<EOF\nnever closed\n").is_err());
        assert!(parse_dockerfile("").is_err());
    }

    #[test]
    fn user_and_run_flags_warn_but_pass() {
        let plan = parse_dockerfile(
            "FROM ubuntu:24.04\nUSER app\nRUN --mount=type=cache,target=/root/.cache pip install x\nCMD [\"x\"]\n",
        )
        .expect("plan");
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.setup.contains("'pip install x'"));
    }

    #[test]
    fn legacy_env_and_shell_are_honoured() {
        let plan = parse_dockerfile(
            "FROM ubuntu:24.04\nENV GREETING hello \"there\" $USER\nSHELL [\"/bin/bash\", \"-lc\"]\nRUN echo hi\nCMD echo go\n",
        )
        .expect("plan");
        assert!(
            plan.setup
                .contains("export GREETING=\"hello \\\"there\\\" $USER\"")
        );
        assert!(plan.setup.contains("'/bin/bash' '-lc' 'echo hi'"));
        assert_eq!(plan.command.as_deref(), Some("'/bin/bash' '-lc' 'echo go'"));
    }

    #[test]
    fn build_args_substitute_in_from() {
        let mut args = HashMap::new();
        args.insert("V".to_string(), "1.2".to_string());
        assert_eq!(
            substitute_args("img:${V}-$V-${W:-x}", &args),
            "img:1.2-1.2-x"
        );
        assert_eq!(substitute_args("img:${MISSING}", &args), "img:${MISSING}");
        assert!(parse_dockerfile("ARG BASE\nFROM ${BASE}\n").is_err());
    }
}
