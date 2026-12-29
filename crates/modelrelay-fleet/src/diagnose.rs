//! Reads the end of a failed instance's log for a cause its owner can act on.
//!
//! The boot script knows that the model server stopped, not why: the why is
//! in what the server printed last. A few causes come up again and again and
//! lie in the model's own configuration, so another machine would fail the
//! same way. Those are named here, with what to change.

use modelrelay_protocol::fleet_api::{RuntimeKind, VirtualModelSpec};

use crate::driver;

/// What the boot script reports when the model server stops without giving a
/// reason of its own.
pub const SERVER_EXITED: &str = "the model server exited before it was ready";

/// How much of a log line is quoted in a reason.
const QUOTE_CHARS: usize = 300;

/// How much of the end of an instance's log is kept, in characters. A Python
/// server that dies prints the cause first and then a traceback or two of
/// what gave up because of it, each a few thousand characters long.
pub const LOG_TAIL_CHARS: usize = 16_000;

/// Exceptions that only say another process failed, and point at its log.
const WRAPPERS: [&str; 2] = ["Engine core initialization failed", "See root cause above"];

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
const OUT_OF_MEMORY: [&str; 6] = [
    "CUDA out of memory",
    "torch.OutOfMemoryError",
    "No available memory for the cache blocks",
    "larger than the maximum number of tokens that can be stored in KV cache",
    "ggml_backend_cuda_buffer_type_alloc_buffer",
    "cudaMalloc failed: out of memory",
];

/// vLLM finding that a request as long as the model's whole context would
/// not fit in what the weights left of the GPU's memory.
const CONTEXT_TOO_LONG: &str = "larger than the available KV cache memory";

/// vLLM, asked to fit the context to the GPU, finding room for none of it
/// once the weights are loaded.
const NO_ROOM_FOR_CONTEXT: &str = "Cannot auto-fit max_model_len";

/// The disk filling up.
const DISK_FULL: [&str; 1] = ["No space left on device"];

/// How the boot script begins a failure that lies in the model's source:
/// nothing is at the URL, or what is there is not a model the runtime can
/// load. Another machine would find the same.
pub(crate) const SOURCE_PROBLEMS: [&str; 9] = [
    "could not download the model from its source URL: its host answered",
    "nothing could be listed at the model's source URL",
    "the model's source directory holds no files of its own",
    "the model's source directory has a config.json but none of the weights",
    "the source must be a directory of model files",
    "the model's source holds no .gguf file",
    "the model's source is not a single NInfer v3 or v4 artifact",
    "the model's source is not a Basalt pack",
    "the NInfer artifact does not match NINFER_SHA256",
];

/// How llama.cpp begins the line that refuses its command line.
const LLAMA_REFUSALS: [&str; 3] = [
    "error: invalid argument:",
    "error while handling argument",
    "error while handling environment variable",
];

/// Why a failed instance failed: `reported` is the reason it gave itself,
/// `log` the end of its log, `spec` the model it was serving.
#[must_use]
#[allow(clippy::too_many_lines)]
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
                 told to: add --trust-remote-code to the model's arguments to allow it"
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
    if log.contains(CONTEXT_TOO_LONG) {
        let context = number_after(log, "max seq len (");
        let fits = number_after(log, "estimated maximum model length is ");
        return hold(&match (context, fits) {
            (Some(context), Some(fits)) => format!(
                "the model's context of {context} tokens does not fit in the GPU memory left \
                 after its weights, where about {fits} would: set the model's context length, \
                 or raise its VRAM per GPU"
            ),
            _ => "the model's whole context does not fit in the GPU memory left after its \
                  weights: set the model's context length, or raise its VRAM per GPU"
                .to_string(),
        });
    }
    if log.contains(NO_ROOM_FOR_CONTEXT) {
        return hold(
            "the model's weights fill the GPU's memory and leave no room for a context: raise \
             the model's VRAM per GPU",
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
    if SOURCE_PROBLEMS
        .iter()
        .any(|problem| reported.starts_with(problem))
    {
        return hold(reported);
    }
    if let Some(refusal) = refused_arguments(log) {
        return hold(&format!(
            "the model server refused its arguments: {refusal}"
        ));
    }
    // The machine's fault, not the model's: one with a newer driver serves
    // it. The reason names the driver, for the next rental to go by.
    if let Some(found) = driver::found_too_old(log) {
        return Diagnosis {
            reason: driver::too_old_reason(found),
            hold: false,
        };
    }
    if let Some(line) = driver::native_driver_error_line(log) {
        return Diagnosis {
            reason: format!(
                "the machine's NVIDIA driver is too old or incompatible for the model's CUDA \
                 runtime; its log says: {}",
                shorten(line)
            ),
            hold: false,
        };
    }

    let reason = match cause_line(log) {
        Some(line) if reported == SERVER_EXITED => {
            format!("{SERVER_EXITED}; its log says: {line}")
        }
        _ => reported.to_string(),
    };
    Diagnosis {
        reason,
        hold: false,
    }
}

/// What a server said when it would not start on the command line it was
/// given: an option it does not know, a value it does not take, a parser it
/// does not have. Every machine would be told the same.
fn refused_arguments(log: &str) -> Option<String> {
    let lines = log.lines().map(message).collect::<Vec<_>>();
    // argparse, which vLLM and SGLang use, prints how the command is used
    // and then `program: error: what is wrong`.
    let usage = lines.iter().any(|line| line.starts_with("usage:"));
    let refusal = lines.iter().rev().find(|line| {
        (usage && line.contains(": error: "))
            || LLAMA_REFUSALS.iter().any(|start| line.starts_with(start))
            // vLLM checks what argparse cannot: `TypeError: Error:
            // --enable-auto-tool-choice requires --tool-call-parser`.
            || line.contains("Error: Error: --")
            || ((line.contains("Tool parser '") || line.contains("Reasoning parser '"))
                && line.contains("' not found"))
    })?;
    Some(shorten(refusal))
}

/// At most [`QUOTE_CHARS`] of a line.
fn shorten(text: &str) -> String {
    let mut quoted = text.chars().take(QUOTE_CHARS).collect::<String>();
    if text.chars().count() > QUOTE_CHARS {
        quoted.push('…');
    }
    quoted
}

/// The whole number that follows the last `marker` in the log.
fn number_after(log: &str, marker: &str) -> Option<u64> {
    let rest = &log[log.rfind(marker)? + marker.len()..];
    let digits = rest
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse().ok()
}

/// The line that best says why the server stopped: the last exception it
/// raised that is not just pointing at another, or failing that the last
/// line it printed.
fn cause_line(log: &str) -> Option<String> {
    let lines = log
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                // The boot script's own lines.
                && !line.starts_with("[mr ")
                // The pointer pydantic adds under the error it describes.
                && !line.starts_with("For further information visit")
        })
        .collect::<Vec<_>>();
    let raised = lines
        .iter()
        .rposition(|line| raises(line) && !WRAPPERS.iter().any(|wrapper| line.contains(wrapper)));
    let text = match raised {
        // Pydantic names the error on one line and says what is wrong on the next.
        Some(at) if lines[at].contains("validation error") && at + 1 < lines.len() => {
            format!("{} {}", message(lines[at]), lines[at + 1])
        }
        Some(at) => message(lines[at]).to_string(),
        None => message(lines.last()?).to_string(),
    };
    Some(shorten(&text))
}

/// A log line without the process and logger prefixes vLLM puts in front,
/// as in `(EngineCore pid=1389) ERROR 12-09 20:51:14 [core.py:1100] ...`.
fn message(line: &str) -> &str {
    let mut rest = line;
    if rest.starts_with('(')
        && let Some(end) = rest.find(") ")
    {
        rest = &rest[end + 2..];
    }
    if ["ERROR ", "WARNING ", "INFO ", "CRITICAL "]
        .iter()
        .any(|level| rest.starts_with(level))
        && let Some(end) = rest.find("] ")
    {
        rest = &rest[end + 2..];
    }
    rest.trim()
}

/// Whether a line is where Python names an exception: `ValueError: ...`, or
/// with its module, `torch._dynamo.exc.Unsupported: ...`.
fn raises(line: &str) -> bool {
    let Some((name, _)) = message(line).split_once(':') else {
        return false;
    };
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return false;
    }
    let class = name.rsplit('.').next().unwrap_or(name);
    let named_like_one = ["Error", "Exception", "Interrupt", "Exit"]
        .iter()
        .any(|ending| class.ends_with(ending));
    // A class named with its module is an exception whatever it is called;
    // a bare word before a colon is more often a label.
    let qualified = name.contains('.')
        && class.starts_with(|c: char| c.is_ascii_uppercase())
        && class.contains(|c: char| c.is_ascii_lowercase());
    named_like_one || qualified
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
        assert!(
            found.reason.contains("the model's arguments"),
            "{}",
            found.reason
        );

        // A Dockerfile's server takes the setting in its own way.
        let own = diagnose(
            Some(&spec("dockerfile", &[])),
            SERVER_EXITED,
            REMOTE_CODE_LOG,
        );
        assert!(own.hold);
        assert!(
            !own.reason.contains("the model's arguments"),
            "{}",
            own.reason
        );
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
            !found.reason.contains("the model's arguments"),
            "{}",
            found.reason
        );
    }

    #[test]
    fn a_machine_that_is_not_what_was_listed_is_the_machines_fault_not_the_models() {
        // What the boot script reports when the GPU is smaller than the
        // cloud said: another machine would do, so the model is not held.
        let reported = "this machine's GPU has 8 GB of memory, not the 48 GB the model asks \
                        for: the cloud listed it wrongly";
        let found = diagnose(Some(&spec("vllm", &[])), reported, "");
        assert!(!found.hold);
        assert_eq!(found.reason, reported);
    }

    #[test]
    fn a_driver_too_old_for_the_server_is_the_machines_fault_and_is_named() {
        // PyTorch's own words, as a rented RTX A6000's vLLM printed them. The
        // engine process dies of it, and what dies after it says less.
        let log = "[mr 11:45:50] loading: starting the model server\n\
            (EngineCore pid=412) ERROR 12-10 11:46:02 [core.py:1100] EngineCore failed to start.\n\
            (EngineCore pid=412) ERROR 12-10 11:46:02 [core.py:1100] RuntimeError: The NVIDIA \
            driver on your system is too old (found version 12060). Please update your GPU \
            driver by downloading and installing a new version from the URL: \
            http://www.nvidia.com/Download/index.aspx Alternatively, go to: https://pytorch.org \
            to install a PyTorch version that has been compiled with your version of the CUDA \
            driver.\n\
            (APIServer pid=405) RuntimeError: Engine core initialization failed. See root cause \
            above. Failed core proc(s): {}\n\
            torch.multiprocessing.spawn.ProcessExitedException: process 0 terminated with exit \
            code 1\n";
        let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, log);
        assert!(
            !found.hold,
            "a machine with a newer driver serves the model"
        );
        assert_eq!(found.reason, driver::too_old_reason(12060));
        assert_eq!(driver::found_too_old(&found.reason), Some(12060));
        assert!(
            found.reason.starts_with(
                "the machine's NVIDIA driver is too old for the model's server, whose log says: \
                 The NVIDIA driver on your system is too old (found version 12060). That driver \
                 is for CUDA 12.6; a machine listed with one short of CUDA 13 is no longer rented"
            ),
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
    fn a_context_too_long_for_the_gpu_says_how_much_would_fit() {
        let log = "(EngineCore pid=1528) ERROR 12-09 21:02:56 [core.py:1808] ValueError: To serve at \
                   least one request with the model's max seq len (524288), (88.0 GiB KV cache is \
                   needed, which is larger than the available KV cache memory (0.89 GiB). Based on \
                   the available memory, the estimated maximum model length is 5248. The extensible \
                   KV cache already takes all device memory left";
        let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, log);
        assert!(found.hold);
        assert_eq!(
            found.reason,
            "the model's context of 524288 tokens does not fit in the GPU memory left after its \
             weights, where about 5248 would: set the model's context length, or raise its VRAM \
             per GPU"
        );

        // Without the figures the advice is the same.
        let bare = diagnose(None, SERVER_EXITED, CONTEXT_TOO_LONG);
        assert!(bare.hold);
        assert!(bare.reason.contains("context length"), "{}", bare.reason);

        // Told to fit the context itself, vLLM may find room for none.
        let none = diagnose(
            None,
            SERVER_EXITED,
            "ValueError: Cannot auto-fit max_model_len: not enough GPU memory available to serve \
             even a single token.",
        );
        assert!(none.hold);
        assert!(none.reason.contains("VRAM per GPU"), "{}", none.reason);
        assert!(!none.reason.contains("context length"), "{}", none.reason);
    }

    #[test]
    fn an_unknown_exit_quotes_the_servers_last_line() {
        let log = "[mr 10:00:00] loading: starting the model server\n\
                   INFO 12-09 10:00:01 [api_server.py:1] vLLM API server version 0.35.0\n\
                   Illegal instruction (core dumped)\n\n\
                   [mr 10:00:02] note\n";
        let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, log);
        assert!(!found.hold);
        assert_eq!(
            found.reason,
            format!("{SERVER_EXITED}; its log says: Illegal instruction (core dumped)")
        );

        let endless = "x".repeat(500);
        let clipped = diagnose(None, SERVER_EXITED, &endless).reason;
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().count() < 400);
    }

    #[test]
    fn the_exception_that_caused_the_exit_is_quoted_not_the_one_that_reports_it() {
        // vLLM's engine process dies of the cause; the server process then
        // dies of that, under a traceback of its own.
        let log = "\
(EngineCore pid=1389) ERROR 12-09 20:51:13 [core.py:1100] EngineCore failed to start.
(EngineCore pid=1389) ERROR 12-09 20:51:13 [core.py:1100] Traceback (most recent call last):
(EngineCore pid=1389) ERROR 12-09 20:51:13 [core.py:1100]   File \"core.py\", line 1, in run
(EngineCore pid=1389) ERROR 12-09 20:51:13 [core.py:1100] torch._dynamo.exc.Unsupported: the model's code cannot be compiled
(APIServer pid=148) Traceback (most recent call last):
(APIServer pid=148)   File \"utils.py\", line 1494, in wait_for_engine_startup
(APIServer pid=148)     raise RuntimeError(
(APIServer pid=148) RuntimeError: Engine core initialization failed. See root cause above. Failed core proc(s): {}
";
        let found = diagnose(None, SERVER_EXITED, log);
        assert!(!found.hold);
        assert_eq!(
            found.reason,
            format!(
                "{SERVER_EXITED}; its log says: torch._dynamo.exc.Unsupported: the model's code \
                 cannot be compiled"
            )
        );

        // Pydantic's own line names only the kind of error.
        let pydantic = "\
pydantic_core._pydantic_core.ValidationError: 1 validation error for ModelConfig
  Value error, max_model_len must be positive [type=value_error]
    For further information visit https://errors.pydantic.dev/2.14/v/value_error
";
        let found = diagnose(None, SERVER_EXITED, pydantic);
        assert!(
            found.reason.ends_with(
                "1 validation error for ModelConfig Value error, max_model_len must be positive \
                 [type=value_error]"
            ),
            "{}",
            found.reason
        );
    }

    #[test]
    fn a_server_that_refuses_its_arguments_holds_the_model() {
        // argparse, as vLLM and SGLang print it.
        let vllm = "[mr 21:40:02] loading: starting the model server\n\
            usage: vllm serve [model_tag] [options]\n\
            vllm serve: error: unrecognized arguments: --enable-tool-choice\n";
        let found = diagnose(
            Some(&spec("vllm", &["--enable-tool-choice"])),
            SERVER_EXITED,
            vllm,
        );
        assert!(found.hold);
        assert_eq!(
            found.reason,
            "the model server refused its arguments: vllm serve: error: unrecognized arguments: \
             --enable-tool-choice"
        );

        let sglang = "usage: launch_server.py [-h] --model-path MODEL_PATH\n\
            launch_server.py: error: argument --port: invalid int value: 'http'\n";
        let found = diagnose(Some(&spec("sglang", &[])), SERVER_EXITED, sglang);
        assert!(found.hold);
        assert!(
            found
                .reason
                .ends_with("argument --port: invalid int value: 'http'")
        );

        // What vLLM checks after argparse has let the command line through.
        for (log, quoted) in [
            (
                "Traceback (most recent call last):\n  File \"x.py\", line 1\n\
                 TypeError: Error: --enable-auto-tool-choice requires --tool-call-parser\n",
                "TypeError: Error: --enable-auto-tool-choice requires --tool-call-parser",
            ),
            (
                "(APIServer pid=1) KeyError: \"Tool parser 'nanbeige' not found.\"\n",
                "KeyError: \"Tool parser 'nanbeige' not found.\"",
            ),
            (
                "KeyError: \"Reasoning parser 'nanbeige' not found. Available parsers: qwen3\"\n",
                "KeyError: \"Reasoning parser 'nanbeige' not found. Available parsers: qwen3\"",
            ),
        ] {
            let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, log);
            assert!(found.hold, "{log}");
            assert_eq!(
                found.reason,
                format!("the model server refused its arguments: {quoted}")
            );
        }

        let llama = "error: invalid argument: --ctxsize\n";
        let found = diagnose(Some(&spec("llama_cpp", &[])), SERVER_EXITED, llama);
        assert!(found.hold);
        assert!(found.reason.ends_with("error: invalid argument: --ctxsize"));
        let llama =
            "error while handling argument \"--threads\": stoi\n\nusage:\n-t, --threads N\n";
        let found = diagnose(Some(&spec("llama_cpp", &[])), SERVER_EXITED, llama);
        assert!(found.hold);
        assert!(
            found
                .reason
                .contains("error while handling argument \"--threads\": stoi"),
            "{}",
            found.reason
        );

        // A server that logs an error of its own while running is not one
        // that refused its command line.
        let running = "INFO 12-09 21:00:00 [api.py:1] request: error: tool not found\n\
            RuntimeError: the engine died\n";
        let found = diagnose(Some(&spec("vllm", &[])), SERVER_EXITED, running);
        assert!(!found.hold, "{}", found.reason);
    }

    #[test]
    fn a_source_with_no_model_behind_it_holds_the_model() {
        let nothing = "could not download the model from its source URL: its host answered 404";
        let found = diagnose(Some(&spec("vllm", &[])), nothing, "");
        assert!(found.hold);
        assert_eq!(found.reason, nothing);
        let several = "the model's source directory holds no files of its own, only other \
                       directories (checkpoint-1000, checkpoint-500): point the source at the \
                       one to serve";
        assert!(diagnose(None, several, "").hold);

        // A download that broke off may go through on another machine.
        let broke = "could not download the model from its source URL";
        assert!(!diagnose(None, broke, "").hold);
        let part = "could not download model-00002-of-00002.safetensors from the model's source \
                    directory";
        assert!(!diagnose(None, part, "").hold);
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

    #[test]
    fn native_ggml_cuda_driver_and_oom_errors_are_diagnosed() {
        let driver_log = "ggml_cuda_init: found 1 CUDA devices\n\
            CUDA error: cudaErrorCallRequiresNewerDriver: operation not supported on this driver\n\
            RuntimeError: ACE-Step failed to produce a take\n";
        let found = diagnose(Some(&spec("dockerfile", &[])), SERVER_EXITED, driver_log);
        assert!(!found.hold, "driver mismatch should retry on another host");
        assert!(
            found.reason.contains("NVIDIA driver")
                && found.reason.contains("cudaErrorCallRequiresNewerDriver"),
            "{}",
            found.reason
        );

        let oom_log = "ggml_backend_cuda_buffer_type_alloc_buffer: allocating 5300.00 MiB on device 0: cudaMalloc failed: out of memory\n\
            RuntimeError: ACE-Step failed to produce a take\n";
        let oom = diagnose(Some(&spec("dockerfile", &[])), SERVER_EXITED, oom_log);
        assert!(oom.hold, "OOM should hold until VRAM constraint is raised");
        assert!(oom.reason.contains("GPU's memory"), "{}", oom.reason);
    }
}
