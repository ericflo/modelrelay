//! Reads the end of a failed instance's log for a cause its owner can act on.
//!
//! The boot script knows that the model server stopped, not why: the why is
//! in what the server printed last. A few causes come up again and again and
//! lie in the model's own configuration, so another machine would fail the
//! same way. Those are named here, with what to change.

use modelrelay_protocol::fleet_api::{RuntimeKind, VirtualModelSpec};

/// What the boot script reports when the model server stops without giving a
/// reason of its own.
pub const SERVER_EXITED: &str = "the model server exited before it was ready";

/// How much of a log line is quoted in a reason.
const QUOTE_CHARS: usize = 200;

/// Why an instance failed, as far as its report tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// The reason to show the model's owner.
    pub reason: String,
    /// The cause lies in the model's configuration, so nothing more is
    /// launched for the model until its owner changes something.
    pub hold: bool,
}

/// Transformers refusing to run the code a model repository ships.
const REMOTE_CODE: [&str; 4] = [
    "contains custom code which must be executed",
    "requires you to execute the",
    "pass the argument `trust_remote_code=True`",
    "set the option `trust_remote_code=True`",
];

/// Hugging Face refusing a gated repository.
const GATED: [&str; 3] = [
    "GatedRepoError",
    "Cannot access gated repo",
    "is restricted and you are not in the authorized list",
];

/// Hugging Face not finding the repository, or hiding a private one.
const NOT_FOUND: [&str; 2] = ["RepositoryNotFoundError", "Repository Not Found for url"];

/// The model, or the context asked of it, not fitting in the GPU.
const OUT_OF_MEMORY: [&str; 4] = [
    "CUDA out of memory",
    "torch.OutOfMemoryError",
    "No available memory for the cache blocks",
    "larger than the maximum number of tokens that can be stored in KV cache",
];

/// The disk filling up.
const DISK_FULL: [&str; 1] = ["No space left on device"];

/// Why a failed instance failed: `reported` is the reason it gave itself,
/// `log` the end of its log, `spec` the model it was serving.
#[must_use]
pub fn diagnose(spec: Option<&VirtualModelSpec>, reported: &str, log: &str) -> Diagnosis {
    let has = |needles: &[&str]| needles.iter().any(|needle| log.contains(needle));
    let hold = |reason: &str| Diagnosis {
        reason: reason.to_string(),
        hold: true,
    };

    // A server already told to run the repository's code prints the same
    // words when it echoes its settings.
    let allowed = spec.is_some_and(|spec| {
        spec.args
            .iter()
            .any(|arg| arg.starts_with("--trust-remote-code"))
    });
    if has(&REMOTE_CODE) && !allowed {
        return hold(
            if matches!(
                spec.map(|spec| spec.runtime),
                Some(RuntimeKind::Vllm | RuntimeKind::Sglang)
            ) {
                "the model's repository ships code of its own, which the server runs only when \
                 told to: add --trust-remote-code to the model's extra arguments to allow it"
            } else {
                "the model's repository ships code of its own, which the server runs only when \
                 told to: allow it in the server's own settings (trust_remote_code)"
            },
        );
    }
    if has(&GATED) {
        return hold(
            "Hugging Face refused access to the model, which is gated: store a Hugging Face \
             token whose account has been granted access, then save the model again",
        );
    }
    if has(&NOT_FOUND) {
        return hold(
            "Hugging Face has no repository at the model's source, or it is private: correct \
             the source, or store a Hugging Face token that can read it and save the model again",
        );
    }
    if has(&OUT_OF_MEMORY) {
        return hold(
            "the model did not fit in the GPU's memory: raise the model's VRAM per GPU, or \
             lower its context length",
        );
    }
    if has(&DISK_FULL) {
        return hold("the instance ran out of disk space: raise the model's disk size");
    }

    let reason = match last_line(log) {
        Some(line) if reported == SERVER_EXITED => {
            format!("{SERVER_EXITED}; its log ends: {line}")
        }
        _ => reported.to_string(),
    };
    Diagnosis {
        reason,
        hold: false,
    }
}

/// The last thing the model server itself said.
fn last_line(log: &str) -> Option<String> {
    log.lines()
        .rev()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                // The boot script's own lines.
                && !line.starts_with("[mr ")
                // The pointer pydantic adds under the error it describes.
                && !line.starts_with("For further information visit")
        })
        .map(|line| {
            let mut quoted = line.chars().take(QUOTE_CHARS).collect::<String>();
            if line.chars().count() > QUOTE_CHARS {
                quoted.push('…');
            }
            quoted
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The end of the log of a vLLM that was given a repository with code of
    /// its own, as a rented machine reported it.
    const REMOTE_CODE_LOG: &str = "[mr 20:20:31] loading: starting the model server\n\
        Traceback (most recent call last):\n  File \"/usr/local/bin/vllm\", line 10, in <module>\n    \
        sys.exit(main())\n\
        pydantic_core._pydantic_core.ValidationError: 1 validation error for ModelConfig\n  \
        Value error, The repository org/model contains custom code which must be executed to \
        correctly load the model. You can inspect the repository content at https://hf.co/org/model.\n\
        Please pass the argument `trust_remote_code=True` to allow custom code to be run. \
        [type=value_error, input_value=ArgsKwargs((), {'model': ...}), input_type=ArgsKwargs]\n    \
        For further information visit https://errors.pydantic.dev/2.14/v/value_error\n";

    fn spec(runtime: &str, args: &[&str]) -> VirtualModelSpec {
        serde_json::from_value(serde_json::json!({
            "model_id": "m",
            "runtime": runtime,
            "source": "org/model",
            "dockerfile": (runtime == "dockerfile").then_some("FROM scratch\nCMD [\"serve\"]"),
            "args": args,
        }))
        .expect("spec")
    }

    #[test]
    fn a_repository_with_its_own_code_names_the_argument_that_allows_it() {
        let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, REMOTE_CODE_LOG);
        assert!(found.hold);
        assert!(
            found.reason.contains("--trust-remote-code"),
            "{}",
            found.reason
        );
        assert!(found.reason.contains("extra arguments"), "{}", found.reason);

        // A Dockerfile's server takes the setting in its own way.
        let own = diagnose(
            Some(&spec("dockerfile", &[])),
            SERVER_EXITED,
            REMOTE_CODE_LOG,
        );
        assert!(own.hold);
        assert!(!own.reason.contains("extra arguments"), "{}", own.reason);
    }

    #[test]
    fn a_model_already_allowed_its_code_is_not_told_to_allow_it() {
        let found = diagnose(
            Some(&spec("vllm", &["--trust-remote-code"])),
            SERVER_EXITED,
            REMOTE_CODE_LOG,
        );
        assert!(!found.hold);
        assert!(
            !found.reason.contains("extra arguments"),
            "{}",
            found.reason
        );
    }

    #[test]
    fn causes_in_the_configuration_hold_the_model() {
        for (log, word) in [
            (
                "huggingface_hub.errors.GatedRepoError: 403 Client Error.",
                "gated",
            ),
            (
                "RepositoryNotFoundError: 401 Client Error.",
                "no repository",
            ),
            (
                "torch.OutOfMemoryError: CUDA out of memory. Tried to allocate",
                "VRAM",
            ),
            (
                "ValueError: No available memory for the cache blocks.",
                "VRAM",
            ),
            ("OSError: [Errno 28] No space left on device", "disk"),
        ] {
            let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, log);
            assert!(found.hold, "{log}");
            assert!(found.reason.contains(word), "{log}: {}", found.reason);
        }
    }

    #[test]
    fn an_unknown_exit_quotes_the_servers_last_line() {
        let log = "[mr 10:00:00] loading: starting the model server\n\
                   usage: vllm serve [options]\n\
                   vllm serve: error: unrecognized arguments: --nope\n\n\
                   [mr 10:00:02] note\n";
        let found = diagnose(Some(&spec("vllm", &["--nope"])), SERVER_EXITED, log);
        assert!(!found.hold);
        assert_eq!(
            found.reason,
            format!(
                "{SERVER_EXITED}; its log ends: vllm serve: error: unrecognized arguments: --nope"
            )
        );

        let endless = "x".repeat(500);
        let clipped = diagnose(None, SERVER_EXITED, &endless).reason;
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().count() < 300);
    }

    #[test]
    fn a_reason_the_boot_script_gave_is_kept() {
        let reported = "could not download the model from its source URL";
        let found = diagnose(
            None,
            reported,
            "curl: (22) The requested URL returned error: 404\n",
        );
        assert_eq!(found.reason, reported);
        assert!(!found.hold);
        // With nothing in the log there is nothing to add.
        assert_eq!(diagnose(None, SERVER_EXITED, "").reason, SERVER_EXITED);
    }
}
