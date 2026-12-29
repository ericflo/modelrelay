//! The boot script's model download, run for real: bash and curl against a
//! web server on this machine that answers the way each kind of host does.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::STAGE2;

/// What a test's web server answers with.
enum Reply {
    Body(Vec<u8>),
    Moved(String),
    Raw(String),
    Stall(&'static str),
}

// Every route answers with an `Option`; this keeps each of its arms to a line.
#[allow(clippy::unnecessary_wraps)]
fn body(text: &str) -> Option<Reply> {
    Some(Reply::Body(text.as_bytes().to_vec()))
}

/// A web server for one test. It answers each request from `route`, with a
/// 404 when that gives nothing, and remembers what it was asked.
struct Host {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Host {
    /// The paths asked for so far, percent-decoded, without their queries.
    fn asked(&self) -> Vec<String> {
        self.asked
            .lock()
            .expect("lock")
            .iter()
            .map(|target| unescape(target.split('?').next().unwrap_or("")))
            .collect()
    }

    /// The same, with their queries.
    fn asked_in_full(&self) -> Vec<String> {
        self.asked
            .lock()
            .expect("lock")
            .iter()
            .map(|target| unescape(target))
            .collect()
    }
}

fn host(route: impl Fn(&str, &str) -> Option<Reply> + Send + Sync + 'static) -> Host {
    host_with_headers(move |path, query, _| route(path, query))
}

fn host_with_headers(
    route: impl Fn(&str, &str, &str) -> Option<Reply> + Send + Sync + 'static,
) -> Host {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let route = Arc::new(route);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (route, seen) = (Arc::clone(&route), Arc::clone(&seen));
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(read) if read > 0 => request.extend_from_slice(&chunk[..read]),
                        _ => return,
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let target = request.split(' ').nth(1).unwrap_or("/").to_string();
                seen.lock().expect("lock").push(target.clone());
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let response = match route(&unescape(path), &unescape(query), &request) {
                    Some(Reply::Body(body)) => {
                        let mut response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        response.extend_from_slice(&body);
                        response
                    }
                    Some(Reply::Moved(to)) => format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    )
                    .into_bytes(),
                    Some(Reply::Raw(response)) => response.into_bytes(),
                    Some(Reply::Stall(response)) => {
                        stream.write_all(response.as_bytes()).unwrap();
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        // A client that waited for EOF instead of timing out
                        // would accept this suffix without ever resuming.
                        let _ = stream.write_all(b"late");
                        return;
                    }
                    None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found"
                        .to_vec(),
                };
                let _ = stream.write_all(&response);
            });
        }
    });
    Host { url, asked }
}

/// Percent-decodes a path or a query.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = hex {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Where a download ended up.
struct Downloaded {
    /// The model path the script settled on, below its data directory, or
    /// the failure it reported.
    outcome: Result<String, String>,
    data: PathBuf,
}

impl Downloaded {
    /// The files under the model directory, by path, with what they hold.
    fn files(&self) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, into: &mut BTreeMap<String, String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, into);
                } else {
                    let name = path
                        .strip_prefix(root)
                        .expect("below")
                        .to_string_lossy()
                        .into_owned();
                    into.insert(
                        name,
                        String::from_utf8_lossy(&std::fs::read(&path).expect("read")).into_owned(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        let root = self.data.join("model");
        walk(&root, &root, &mut files);
        files
    }

    fn names(&self) -> Vec<String> {
        self.files().into_keys().collect()
    }
}

impl Drop for Downloaded {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

/// Runs the boot script's download of `url` as stage 2 would, in a data
/// directory of its own, followed by `then` (what a runtime does next).
fn download(url: &str, then: &str) -> Downloaded {
    download_with(STAGE2, url, then)
}

fn download_with(bootstrap: &str, url: &str, then: &str) -> Downloaded {
    prepare_with(
        bootstrap,
        &format!("mr_download_model {}\n{then}", crate::shell::quote(url)),
    )
}

fn prepare_with(bootstrap: &str, prepare: &str) -> Downloaded {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let data = std::env::temp_dir().join(format!(
        "mr-download-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&data);
    let from = bootstrap
        .find("# Downloads URL to DEST")
        .expect("where the download helpers start");
    let to = bootstrap
        .find("# Work on whichever disk")
        .expect("where the download helpers end");
    let script = format!(
        "set -u\nMR_DATA='{data}'\nmr_log() {{ :; }}\nmr_phase() {{ :; }}\n\
         mr_fail() {{ echo \"FAILED: $*\"; exit 1; }}\n{helpers}\n\
         {prepare}\necho \"PATH: $MR_MODEL_PATH\"\n",
        data = data.display(),
        helpers = &bootstrap[from..to],
    );
    let output = Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .expect("bash is needed for this test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let prefix = format!("{}/", data.display());
    let outcome = stdout
        .lines()
        .find_map(|line| line.strip_prefix("PATH: "))
        .map(|path| path.strip_prefix(&prefix).unwrap_or(path).to_string())
        .ok_or_else(|| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix("FAILED: "))
                .map_or_else(
                    || {
                        format!(
                            "no outcome: {stdout} {}",
                            String::from_utf8_lossy(&output.stderr)
                        )
                    },
                    str::to_string,
                )
        });
    Downloaded { outcome, data }
}

/// Serve the wire responses in order. Keep each request to verify the
/// resume offset and validator that curl actually sent.
fn fetch_replies(prefix: &str, replies: &[&'static str]) -> (Downloaded, Vec<String>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let replies = replies.to_vec();
    let web = host_with_headers(move |path, query, request| {
        let mut seen = seen.lock().unwrap();
        let index = seen.len();
        seen.push(request.to_owned());
        if path != "/weights.gguf" || query != "sig=a/b" {
            return None;
        }
        Some(Reply::Raw(format!("HTTP/1.1 {}", replies.get(index)?)))
    });
    let got = prepare_with(
        STAGE2,
        &format!(
            r#"sleep() {{ echo "$1" >> "$MR_DATA/waits"; }}
mkdir -p "$MR_DATA/download"
printf '%s' {} > "$MR_DATA/download/weights.gguf.part"
mr_download_model '{}/weights.gguf?sig=a%2Fb'
mr_require_model_dir gguf"#,
            crate::shell::quote(prefix),
            web.url
        ),
    );
    let requests = requests.lock().unwrap().clone();
    (got, requests)
}

fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then(|| value.trim()))
}

const FIRST_DROP: &str = "200 OK\r\nETag: \"v1\"\r\nContent-Length: 12\r\n\r\nGGUF";
const SECOND_DROP: &str = "206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 4-11/12\r\nContent-Length: 8\r\n\r\nabcd";
const LAST_RANGE: &str = "206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 8-11/12\r\nContent-Length: 4\r\n\r\nefgh";
const WHOLE: &str = "200 OK\r\nETag: \"v1\"\r\nContent-Length: 12\r\n\r\nGGUFabcdefgh";

#[test]
fn boot_heartbeats_report_single_file_progress_without_exposing_the_cache_path() {
    let from = STAGE2.find("mr_phase() {").unwrap();
    let to = STAGE2.find("mr_die() {").unwrap();
    let got = prepare_with(
        STAGE2,
        &format!(
            r#"{}
mkdir -p "$MR_DATA"
MR_STATE="$MR_DATA/phase"
MR_LOG="$MR_DATA/log"
MR_MODEL_PATH="$MR_DATA/report"
mr_report() {{ echo "$1 $2" >> "$MR_MODEL_PATH"; }}
mr_deadman() {{ :; }}
partial="$MR_DATA/private path.part"
mr_phase downloading weights.gguf "$partial"
mr_beat
truncate -s 3M "$partial"
mr_beat
mr_phase loading "starting the model server"
mr_beat"#,
            &STAGE2[from..to]
        ),
    );
    assert_eq!(
        std::fs::read_to_string(got.data.join("report")).unwrap(),
        "downloading weights.gguf\ndownloading weights.gguf (3 MiB received)\nloading starting the model server\n"
    );
}

#[test]
fn a_connected_but_stalled_download_resumes_even_after_a_gateway_error() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let web = host_with_headers(move |_, _, request| {
        let mut seen = seen.lock().unwrap();
        seen.push(request.to_owned());
        match seen.len() {
            1 => Some(Reply::Stall(
                "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 12\r\n\r\nGGUFabcd",
            )),
            2 => Some(Reply::Raw(
                "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".to_string(),
            )),
            3 => Some(Reply::Raw(format!("HTTP/1.1 {LAST_RANGE}"))),
            _ => None,
        }
    });
    let got = prepare_with(
        &STAGE2.replace("--speed-time 60", "--speed-time 1"),
        &format!(
            "sleep() {{ :; }}\nmr_download_model '{}/weights.gguf'",
            web.url
        ),
    );
    assert!(got.outcome.is_ok(), "{:?}", got.outcome);
    assert_eq!(
        std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
        b"GGUFabcdefgh"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for retry in &requests[1..] {
        assert_eq!(header(retry, "range"), Some("bytes=8-"));
        assert_eq!(header(retry, "if-range"), Some("\"v1\""));
    }
}

#[test]
fn interrupted_and_capped_transfers_resume_from_the_last_byte_written() {
    let capped =
        "206 Partial Content\r\nContent-Range: bytes 4-7/12\r\nContent-Length: 4\r\n\r\nabcd";
    let capped_unknown =
        "206 Partial Content\r\nContent-Range: bytes 4-7/*\r\nContent-Length: 4\r\n\r\nabcd";
    for middle in [SECOND_DROP, capped, capped_unknown] {
        let (got, requests) = fetch_replies("", &[FIRST_DROP, middle, LAST_RANGE]);
        assert_eq!(got.outcome.as_deref(), Ok("download/weights.gguf"));
        assert_eq!(
            std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
            b"GGUFabcdefgh"
        );
        let headers: Vec<_> = requests
            .iter()
            .map(|r| (header(r, "range"), header(r, "if-range")))
            .collect();
        assert_eq!(
            headers,
            [
                (None, None),
                (Some("bytes=4-"), Some("\"v1\"")),
                (Some("bytes=8-"), Some("\"v1\""))
            ]
        );
        assert!(!got.data.join("waits").exists());
    }
}

#[test]
fn a_range_refusal_or_changed_object_restarts_without_combining_versions() {
    let changed = "200 OK\r\nETag: \"v2\"\r\nContent-Length: 4\r\n\r\nGGUF";
    let changed_range = "206 Partial Content\r\nETag: \"v2\"\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\n\r\nnew!";
    let old_prefix = "200 OK\r\nETag: \"v1\"\r\nContent-Length: 12\r\n\r\nOLD!";
    for (range_response, full, expected) in [
        (WHOLE, WHOLE, "GGUFabcdefgh"),
        (changed, changed, "GGUF"),
        (changed_range, changed, "GGUF"),
    ] {
        let (got, requests) = fetch_replies("", &[old_prefix, range_response, full]);
        assert!(got.outcome.is_ok(), "{:?}", got.outcome);
        assert_eq!(
            std::fs::read_to_string(got.data.join("download/weights.gguf")).unwrap(),
            expected
        );
        assert_eq!(requests.len(), 3);
        assert_eq!(header(&requests[1], "if-range"), Some("\"v1\""));
        assert_eq!(header(&requests[2], "range"), None);
        assert_eq!(header(&requests[2], "if-range"), None);
        assert!(!got.data.join("waits").exists());
    }
    let (got, requests) = fetch_replies("", &[FIRST_DROP, WHOLE, FIRST_DROP, WHOLE]);
    assert!(got.outcome.is_ok(), "{:?}", got.outcome);
    let offsets: Vec<_> = requests.iter().map(|r| header(r, "range")).collect();
    assert_eq!(offsets, [None, Some("bytes=4-"), None, None]);
    let (got, requests) = fetch_replies("", &[LAST_RANGE, WHOLE]);
    assert_eq!(
        std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
        b"GGUFabcdefgh"
    );
    assert_eq!(requests.len(), 2);
    assert_eq!(header(&requests[1], "range"), None);
}

#[test]
fn only_a_matching_final_object_length_can_complete_an_unsatisfied_range() {
    let eof = "416 Range Not Satisfiable\r\nContent-Range: bytes */12\r\nContent-Length: 0\r\n\r\n";
    for (prefix, reply, count) in [
        ("GGUFabcdefgh", eof, 1),
        ("GGUF", eof, 2),
        ("GGUFabcdefghijkl", eof, 2),
        (
            "GGUF",
            "416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n",
            2,
        ),
    ] {
        let (got, requests) = fetch_replies(prefix, &[reply, WHOLE]);
        assert!(got.outcome.is_ok(), "{:?}", got.outcome);
        assert_eq!(
            std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
            b"GGUFabcdefgh"
        );
        assert_eq!(requests.len(), count);
        assert!(!got.data.join("waits").exists());
    }
    let redirect = "302 Found\r\nLocation: /weights.gguf?sig=a%2Fb\r\nContent-Range: bytes */4\r\nContent-Length: 0\r\n\r\n";
    let (got, requests) = fetch_replies(
        "GGUF",
        &[
            redirect,
            "416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n",
            WHOLE,
        ],
    );
    assert_eq!(
        std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
        b"GGUFabcdefgh"
    );
    assert_eq!(requests.len(), 3);
}

#[test]
fn a_stalled_download_keeps_its_backoff_and_attempt_limit() {
    let empty = "200 OK\r\nContent-Length: 12\r\n\r\n";
    let (got, requests) = fetch_replies("", &[empty; 4]);
    assert!(got.outcome.is_err());
    assert_eq!(requests.len(), 4);
    assert_eq!(
        std::fs::read_to_string(got.data.join("waits")).unwrap(),
        "5\n10\n15\n"
    );
    assert!(!got.data.join("download/weights.gguf").exists());
}

#[test]
fn a_native_hub_load_can_reuse_image_blobs_without_importing_a_revision() {
    let git = "a".repeat(40);
    let lfs = "b".repeat(64);
    let dangling = "c".repeat(64);
    let directory = "d".repeat(40);
    let setup = format!(
        r#"
unset HF_HUB_CACHE HUGGINGFACE_HUB_CACHE HF_HUB_DISABLE_SYMLINKS
# The fixtures are newly created together, including inside container CI.
stat() {{ echo xfs; }}
HF_HOME="$MR_DATA/hf"
MR_IMAGE_HUB_CACHE="$MR_DATA/image hub"
repo=models--org--model
src="$MR_IMAGE_HUB_CACHE/$repo"
dest="$HF_HOME/hub/$repo"
mkdir -p "$src/blobs/{directory}" "$src/refs" "$src/snapshots/old" "$dest/blobs"
printf old > "$src/refs/main"
printf metadata > "$src/blobs/{git}"
printf weights > "$MR_IMAGE_HUB_CACHE/shared"
ln -s ../../shared "$src/blobs/{lfs}"
ln -s missing "$src/blobs/{dangling}"
touch "$src/blobs/{lfs}.incomplete"
printf existing > "$dest/blobs/{git}"
"#
    );
    let run = |env: &str| {
        prepare_with(
            STAGE2,
            &format!(
                "{setup}\n{env}\nmr_reuse_hub_blobs \"$repo\"\nmr_reuse_hub_blobs \"$repo\"\nMR_MODEL_PATH=\"$dest\""
            ),
        )
    };
    let got = run("");
    let dest = got.data.join(got.outcome.as_ref().unwrap());
    let blobs = dest.join("blobs");
    assert_eq!(std::fs::read(blobs.join(&git)).unwrap(), b"existing");
    assert!(!blobs.join(&git).is_symlink());
    assert!(!blobs.join(&lfs).is_symlink());
    assert_eq!(std::fs::read(blobs.join(&lfs)).unwrap(), b"weights");
    assert_eq!(std::fs::read_dir(&blobs).unwrap().count(), 2);
    std::fs::remove_file(blobs.join(&lfs)).unwrap();
    assert_eq!(
        std::fs::read(got.data.join("image hub/shared")).unwrap(),
        b"weights"
    );
    assert!(!dest.join("refs").exists());
    assert!(!dest.join("snapshots").exists());
    for env in [
        r#"export HF_HUB_CACHE="$MR_DATA/chosen""#,
        r#"export HUGGINGFACE_HUB_CACHE="$MR_DATA/legacy""#,
        r#"export HF_HOME="$MR_DATA/other home""#,
        "export HF_HUB_DISABLE_SYMLINKS=1",
        "stat() { echo overlayfs; }",
    ] {
        let skipped = run(env);
        assert!(
            !skipped
                .data
                .join(skipped.outcome.as_ref().unwrap())
                .join("blobs")
                .join(&lfs)
                .exists()
        );
    }
}

#[test]
fn a_committed_gguf_uses_the_selected_snapshot_or_fetches_that_revision() {
    let web = host(|_, _| body("GGUF from origin"));
    let key = "models--org--model/snapshots/0123456789abcdef0123456789abcdef01234567/nested/m.gguf";
    let url = format!("{}/m.gguf", web.url);
    let fixture = format!(
        r#"
        unset HF_HUB_CACHE HUGGINGFACE_HUB_CACHE
        HF_HOME="$MR_DATA/hf"
        MR_IMAGE_HUB_CACHE="$MR_DATA/image hub"
        hf_snapshot="$MR_IMAGE_HUB_CACHE/{key}"
        mkdir -p "$(dirname "$hf_snapshot")" "$MR_DATA/blobs" "$MR_DATA/download"
        printf 'GGUF from snapshot' > "$MR_DATA/blobs/weights"
        ln -s "$MR_DATA/blobs/weights" "$hf_snapshot"
        printf 'GGUF from a different pin' > "$MR_DATA/download/m.gguf"
    "#
    );
    let run = |setup: &str| {
        prepare_with(
            STAGE2,
            &format!("{fixture}\n{setup}\nmr_download_model '{url}' '{key}'"),
        )
    };
    let cached = run("");
    assert_eq!(
        cached.outcome.as_deref(),
        Ok(format!("image hub/{key}").as_str())
    );
    let chosen = run(r#"export HF_HUB_CACHE="$MR_IMAGE_HUB_CACHE""#);
    assert_eq!(chosen.outcome, cached.outcome);
    assert_eq!(web.asked().len(), 0);

    for setup in [
        r#"export HF_HUB_CACHE="$MR_DATA/another hub""#,
        r#"rm "$MR_DATA/blobs/weights""#,
        r#"printf 'bad header' > "$MR_DATA/blobs/weights""#,
    ] {
        let got = run(setup);
        let file = got.outcome.as_ref().unwrap();
        assert_eq!(file, &format!("download/{key}"));
        assert_eq!(
            std::fs::read(got.data.join(file)).unwrap(),
            b"GGUF from origin"
        );
    }
    assert_eq!(web.asked(), vec!["/m.gguf"; 3]);
}

/// Runs the bootstrap with a 64 MiB GGUF already present in the selected
/// cache. An older script can be supplied for the same fixture and origin.
#[test]
#[ignore = "local pinned GGUF cache benchmark"]
fn benchmark_pinned_gguf_cache() {
    let size = 64 * 1024 * 1024;
    let web = host(move |path, _| {
        (path == "/m.gguf").then(|| {
            let mut weights = vec![0; size];
            weights[..4].copy_from_slice(b"GGUF");
            Reply::Body(weights)
        })
    });
    let key = "models--org--model/snapshots/0123456789abcdef0123456789abcdef01234567/m.gguf";
    let prepare = format!(
        r#"
        export HF_HUB_CACHE="$MR_DATA/hub"
        cached="$HF_HUB_CACHE/{key}"
        mkdir -p "$(dirname "$cached")"
        printf GGUF > "$cached"
        truncate -s {size} "$cached"
        mr_download_model '{url}/m.gguf' '{key}'
        "#,
        url = web.url,
    );
    let baseline = std::env::var_os("MODELRELAY_BENCH_BASELINE")
        .map(|p| std::fs::read_to_string(p).expect("read baseline bootstrap.rs"));
    let mut versions = vec![("current", STAGE2)];
    if let Some(old) = baseline.as_deref() {
        versions.push(("baseline", old));
    }
    let mut samples = BTreeMap::<_, Vec<_>>::new();
    for _ in 0..7 {
        for &(label, script) in &versions {
            let requests = web.asked().len();
            let start = std::time::Instant::now();
            let got = prepare_with(script, &prepare);
            let elapsed = start.elapsed();
            let gets = web.asked().len() - requests;
            let path = got.data.join(got.outcome.as_ref().unwrap());
            let cached = got.data.join("hub").join(key);
            assert!(
                Command::new("cmp")
                    .arg(&path)
                    .arg(&cached)
                    .status()
                    .unwrap()
                    .success()
            );
            if label == "current" {
                assert_eq!(gets, 0);
                assert_eq!(path, cached);
            }
            samples
                .entry(label)
                .or_default()
                .push((elapsed, gets * size));
        }
        versions.reverse();
    }
    for (label, mut results) in samples {
        results.sort_unstable();
        let (elapsed, bytes) = results[results.len() / 2];
        eprintln!(
            "pinned GGUF {label} median {elapsed:.2?}, {bytes} bytes fetched (n={})",
            results.len()
        );
    }
}

#[test]
fn a_directory_a_web_server_lists_is_downloaded_whole() {
    // An index page as nginx, Apache and Python's server write one.
    let web = host(|path, query| {
        // A query on the source, such as a signature, goes on every request.
        if query != "sig=a/b" {
            return None;
        }
        match path {
            "/runs/step-900/" => body(
                "<html><head><title>Index of /runs/step-900/</title></head><body><pre>\n\
                 <a href=\"../\">../</a>\n<a href=\"?C=N;O=D\">Name</a>\n\
                 <a href=\"https://example.com/elsewhere.bin\">elsewhere</a>\n\
                 <a href=\"/runs/\">up</a>\n<a href=\".gitattributes\">.gitattributes</a>\n\
                 <a href=\"config.json\">config.json</a>\n\
                 <A HREF='model-00001-of-00002.safetensors'>model-00001-of-00002.safetensors</A>\n\
                 <a class=\"f\" href=\"./model-00002-of-00002.safetensors\">part two</a>\n\
                 <a href=\"my%20notes%20%26%20more.txt\">my notes &amp; more.txt</a>\n\
                 <a href=\"optimizer.pt\">optimizer.pt</a>\n<a href=\"rng_state.pth\">rng_state.pth</a>\n\
                 <a href=\"training_args.bin\">training_args.bin</a>\n\
                 <a href=\"1_Pooling/\">1_Pooling/</a>\n</pre></body></html>",
            ),
            "/runs/step-900/1_Pooling/" => {
                body("<a href=\"../\">../</a><a href=\"config.json\">config.json</a>")
            }
            "/runs/step-900/config.json" => body("{\"hidden_size\": 8}"),
            "/runs/step-900/model-00001-of-00002.safetensors" => body("weights, part one"),
            "/runs/step-900/model-00002-of-00002.safetensors" => body("weights, part two"),
            "/runs/step-900/my notes & more.txt" => body("notes"),
            "/runs/step-900/1_Pooling/config.json" => body("{\"pooling\": true}"),
            // Served, but never to be asked for.
            "/runs/step-900/optimizer.pt" | "/runs/step-900/.gitattributes" => body("unwanted"),
            _ => None,
        }
    });
    let got = download(
        &format!("{}/runs/step-900/?sig=a%2Fb", web.url),
        "mr_require_model_dir",
    );
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.files(),
        BTreeMap::from(
            [
                ("1_Pooling/config.json", "{\"pooling\": true}"),
                ("config.json", "{\"hidden_size\": 8}"),
                ("model-00001-of-00002.safetensors", "weights, part one"),
                ("model-00002-of-00002.safetensors", "weights, part two"),
                ("my notes & more.txt", "notes"),
            ]
            .map(|(name, content)| (name.to_string(), content.to_string()))
        )
    );
    // The optimizer's state is as large as the model; it is not fetched.
    let asked = web.asked();
    for unwanted in [
        "optimizer.pt",
        "rng_state.pth",
        "training_args.bin",
        ".gitattributes",
    ] {
        assert!(
            !asked.iter().any(|path| path.ends_with(unwanted)),
            "{unwanted} was asked for"
        );
    }
}

#[test]
fn only_a_stock_unsharded_export_skips_zero_optimizer_partitions() {
    use serde_json::json;

    const OPTIM: &str = "bf16_zero_pp_rank_0_mp_rank_00_optim_states.pt";
    const MODEL: &str = "zero_pp_rank_0_mp_rank_00_model_states.pt";
    const OTHER: &str = "custom_optim_states.pt";
    for (layout, mut model, skip) in [
        ("export", json!({"runtime":"vllm"}), true),
        (
            "export",
            json!({"runtime":"sglang","args":["--mem-fraction-static=0.85"]}),
            true,
        ),
        ("training", json!({"runtime":"vllm"}), false),
        ("indexed", json!({"runtime":"vllm"}), false),
        ("no-config", json!({"runtime":"sglang"}), false),
        (
            "export",
            json!({"runtime":"vllm","image":"custom/loader"}),
            false,
        ),
        (
            "export",
            json!({"runtime":"sglang","args":["--load-format=pt"]}),
            false,
        ),
        (
            "export",
            json!({"runtime":"vllm","env":{"PYTHONPATH":"/custom"}}),
            false,
        ),
    ] {
        let web = host(move |path, query| {
            if query != "sig=demo" {
                return None;
            }
            match path {
                "/ckpt/" => {
                    let mut names = vec!["global_step10/"];
                    if layout != "no-config" {
                        names.push("config.json");
                    }
                    if layout != "training" {
                        names.push("model.safetensors");
                    }
                    if layout == "indexed" {
                        names.push("model.safetensors.index.json");
                    }
                    let mut index = String::new();
                    for name in names {
                        write!(index, r#"<a href="{name}">file</a>"#).unwrap();
                    }
                    body(&index)
                }
                "/ckpt/global_step10/" => body(&format!(
                    r#"<a href="{OPTIM}">optimizer</a><a href="{MODEL}">model</a><a href="{OTHER}">other</a>"#
                )),
                path => body(path),
            }
        });
        model["model_id"] = json!("acme/chat");
        model["source"] = json!(format!("{}/ckpt/?sig=demo", web.url));
        let spec = serde_json::from_value(model).unwrap();
        let got = prepare_with(STAGE2, &crate::runtime::plan(&spec).unwrap().prepare);
        assert_eq!(got.outcome.as_deref(), Ok("model"));
        let asked = web.asked();
        let files = got.files();
        for (name, expected) in [(OPTIM, !skip), (MODEL, true), (OTHER, true)] {
            let path = format!("global_step10/{name}");
            assert_eq!(
                files.contains_key(&path),
                expected,
                "{spec:?} {layout} {name}"
            );
            assert_eq!(asked.contains(&format!("/ckpt/{path}")), expected);
        }
        if layout == "export" {
            assert_eq!(files["model.safetensors"], "/ckpt/model.safetensors");
        }
    }
}

#[test]
fn stock_native_exports_skip_only_root_tensorflow_and_flax_weights() {
    use serde_json::json;

    const FOREIGN: [&str; 6] = [
        "tf_model.h5",
        "tf_model.h5.index.json",
        "tf_model-00001-of-00002.h5",
        "flax_model.msgpack",
        "flax_model.msgpack.index.json",
        "flax_model-00002-of-00002.msgpack",
    ];
    const KEEP: [&str; 4] = [
        "tf_model.custom.h5",
        "flax_model.extra.msgpack",
        "tokenizer.json",
        "component/tf_model.h5",
    ];
    for (native, mut spec, skip) in [
        (
            &["config.json", "model.safetensors", "pytorch_model.bin"][..],
            json!({"runtime":"vllm"}),
            true,
        ),
        (
            &["config.json", "pytorch_model.bin"][..],
            json!({"runtime":"sglang"}),
            true,
        ),
        (&["config.json"][..], json!({"runtime":"vllm"}), false),
        (
            &["pytorch_model.bin"][..],
            json!({"runtime":"sglang"}),
            false,
        ),
        (
            &[
                "config.json",
                "model.safetensors",
                "model.safetensors.index.json",
            ][..],
            json!({"runtime":"vllm"}),
            false,
        ),
        (
            &[
                "config.json",
                "pytorch_model.bin",
                "pytorch_model.bin.index.json",
            ][..],
            json!({"runtime":"vllm"}),
            false,
        ),
        (
            &["config.json", "model.safetensors"][..],
            json!({"runtime":"sglang","image":"custom/loader"}),
            false,
        ),
        (
            &["config.json", "pytorch_model.bin"][..],
            json!({"runtime":"vllm","args":["--load-format","pt"]}),
            false,
        ),
    ] {
        let mut listing = String::new();
        for name in native.iter().copied().chain(FOREIGN).chain(KEEP) {
            writeln!(listing, r#"<a href="{name}">{name}</a>"#).unwrap();
        }
        let web = host(move |path, query| {
            if query != "sig=trial" {
                return None;
            }
            if path == "/m/" {
                return body(&listing);
            }
            body(path.strip_prefix("/m/")?)
        });
        spec["model_id"] = json!("acme/chat");
        spec["source"] = json!(format!("{}/m/?sig=trial", web.url));
        let planned = crate::runtime::plan(&serde_json::from_value(spec).unwrap()).unwrap();
        let got = prepare_with(STAGE2, &planned.prepare);
        assert_eq!(got.outcome.as_deref(), Ok("model"));
        let files: BTreeMap<String, String> = native
            .iter()
            .copied()
            .chain(KEEP)
            .chain(FOREIGN.into_iter().filter(|_| !skip))
            .map(|name| (name.into(), name.into()))
            .collect();
        assert_eq!(got.files(), files);
        assert_eq!(web.asked().len(), files.len() + 1);
    }
}

#[test]
fn indexed_native_exports_omit_foreign_weights_only_for_complete_listed_shards() {
    use serde_json::json;

    for (runtime, stem, ext, layout, skip) in [
        ("vllm", "model", "safetensors", "complete", true),
        ("sglang", "pytorch_model", "bin", "complete", true),
        ("vllm", "pytorch_model", "bin", "missing", false),
        ("sglang", "model", "safetensors", "partial-map", false),
        ("vllm", "model", "safetensors", "empty-shard", false),
        ("sglang", "model", "safetensors", "other-index", false),
        ("vllm", "model", "safetensors", "custom-loader", false),
    ] {
        let index = format!("{stem}.{ext}.index.json");
        let first = format!("{stem}-00001-of-00002.{ext}");
        let second = format!("{stem}-00002-of-00002.{ext}");
        let mut mapping = json!({"layer1":first, "layer2":second});
        if layout == "partial-map" {
            mapping["layer2"] = json!(first);
        }
        let mut files = BTreeMap::from([
            (String::from("config.json"), String::from("{}")),
            (index, json!({"weight_map":mapping}).to_string()),
            (first, String::from("one")),
            (String::from("tokenizer.json"), String::from("{}")),
            (String::from("extra/tf_model.h5"), String::from("component")),
        ]);
        if layout != "missing" {
            files.insert(
                second,
                if layout == "empty-shard" { "" } else { "two" }.into(),
            );
        }
        if layout == "other-index" {
            files.insert(
                String::from("pytorch_model.bin.index.json"),
                json!({"weight_map":{"other":"tf_model.h5"}}).to_string(),
            );
        }
        let mut expected = files.clone();
        for name in [
            "tf_model-00001-of-00001.h5",
            "tf_model.h5.index.json",
            "flax_model.msgpack",
            "tf_model.h5",
        ] {
            files.insert(name.into(), "alternative".into());
            if !skip {
                expected.insert(name.into(), "alternative".into());
            }
        }
        let web = host(move |path, query| {
            if query != "sig=trial" {
                return None;
            }
            if path == "/m/" {
                let mut listing = String::from(r#"<a href="extra/">component</a>"#);
                for name in files.keys().filter(|name| !name.contains('/')) {
                    write!(listing, r#"<a href="{name}">file</a>"#).unwrap();
                }
                return body(&listing);
            }
            if path == "/m/extra/" {
                return body(r#"<a href="tf_model.h5">component weights</a>"#);
            }
            body(files.get(path.strip_prefix("/m/")?)?)
        });
        let mut model = json!({"model_id":"acme/chat", "type":runtime,
            "source":format!("{}/m/?sig=trial", web.url)});
        if layout == "custom-loader" {
            model["args"] = json!(["--load-format", "pt"]);
        }
        let plan = crate::runtime::plan(&serde_json::from_value(model).unwrap()).unwrap();
        let got = prepare_with(STAGE2, &plan.prepare);
        assert_eq!(got.outcome.as_deref(), Ok("model"), "{layout}");
        assert_eq!(got.files(), expected, "{layout}");
        assert_eq!(web.asked().len(), expected.len() + 2, "{layout}");
    }
}

/// Eight component directories, each with a nested index, as well as a
/// root config that makes this one checkpoint.
fn component_tree(path: &str, query: &str) -> Option<Reply> {
    if query != "sig=a/b" {
        return None;
    }
    let path = path.strip_prefix("/components/")?;
    if path.is_empty() {
        let mut index = String::from(r#"<a href="config.json">config</a>"#);
        for i in 0..8 {
            write!(
                index,
                r#"<a href="part-{i}/">part</a><a href="./part-{i}/">again</a>"#
            )
            .unwrap();
        }
        return body(&index);
    }
    if path == "config.json" {
        return body("{}");
    }
    let (_, child) = path.split_once('/')?;
    match child {
        "" => body(r#"<a href="state/">state</a><a href=".cache/">cache</a>"#),
        "state/" => body(r#"<a href="model.safetensors">weights</a>"#),
        "state/model.safetensors" => body(path),
        _ => None,
    }
}

#[test]
fn nested_checkpoint_indexes_share_one_request_limit() {
    let active = AtomicUsize::new(0);
    let peak = Arc::new(AtomicUsize::new(0));
    let measured = Arc::clone(&peak);
    let web = host(move |path, query| {
        if path.ends_with('/') {
            measured.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
            active.fetch_sub(1, Ordering::SeqCst);
        }
        component_tree(path, query)
    });
    let got = download(
        &format!("{}/components/?sig=a%2Fb", web.url),
        "mr_require_model_dir",
    );
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    let mut files = BTreeMap::from([("config.json".into(), "{}".into())]);
    for i in 0..8 {
        let path = format!("part-{i}/state/model.safetensors");
        files.insert(path.clone(), path);
    }
    assert_eq!(got.files(), files);
    // Seventeen indexes and nine files. Duplicates, hidden links and an
    // unsigned request would all show up here.
    assert_eq!(web.asked().len(), 26);
    assert!((2..=6).contains(&peak.load(Ordering::SeqCst)));
}

/// A web server that lists `/m/` with six weights files, each of which it
/// takes a while to send, and counts how many it is sending at once.
fn slow_weights(missing: Option<&'static str>) -> (Host, Arc<AtomicUsize>) {
    let most = Arc::new(AtomicUsize::new(0));
    let sending = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&most);
    let web = host(move |path, _| {
        if path == "/m/" {
            let mut page = String::from("<a href=\"config.json\">config.json</a>");
            for part in 1..=6 {
                let _ = write!(page, "<a href=\"model-{part}.safetensors\">part</a>");
            }
            return body(&page);
        }
        if path == "/m/config.json" {
            return body("{}");
        }
        let part = path
            .strip_prefix("/m/model-")?
            .strip_suffix(".safetensors")?;
        if missing == Some(part) {
            return None;
        }
        let now = sending.fetch_add(1, Ordering::SeqCst) + 1;
        seen.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(400));
        sending.fetch_sub(1, Ordering::SeqCst);
        body(&format!("weights, part {part}"))
    });
    (web, most)
}

#[test]
fn listed_weights_take_the_first_free_download_slots() {
    // A single slot makes the request order observable without timing assertions.
    let names = [
        "merged.gguf",
        "extra-weights.opaque",
        "model-00001-of-00002.safetensors",
        "model-00002-of-00002.safetensors",
        "pytorch_model-00001-of-00001.bin",
        "pytorch_model.bin",
        "tokenizer.json",
        "config.json",
        "model.safetensors.index.json",
        "notes.txt",
    ];
    let mut index = String::new();
    for name in names.iter().rev() {
        writeln!(index, r#"<a href="{name}">{name}</a>"#).unwrap();
    }
    let web = host(move |path, query| {
        if query != "sig=trial" {
            return None;
        }
        if path == "/m/" {
            return body(&index);
        }
        body(path.strip_prefix("/m/")?)
    });
    let got = prepare_with(
        STAGE2,
        &format!("MR_FETCHES=1\nmr_download_model '{}/m/?sig=trial'", web.url),
    );
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        web.asked(),
        std::iter::once("/m/".to_string())
            .chain(names.map(|name| format!("/m/{name}")))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        got.files(),
        names.map(|name| (name.into(), name.into())).into()
    );
}

#[test]
fn the_files_of_a_directory_are_downloaded_several_at_a_time() {
    let (web, most) = slow_weights(None);
    let got = download(&format!("{}/m/", web.url), "mr_require_model_dir");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.files(),
        std::iter::once(("config.json".to_string(), "{}".to_string()))
            .chain((1..=6).map(|part| (
                format!("model-{part}.safetensors"),
                format!("weights, part {part}")
            )))
            .collect::<BTreeMap<_, _>>(),
        "every file arrives whole, whichever finished first"
    );
    let most = most.load(Ordering::SeqCst);
    // Counted, not timed: a busy machine makes any download slow.
    assert!(
        (3..=6).contains(&most),
        "{most} were being sent at once: several, and no more than six"
    );
}

#[test]
fn a_file_that_cannot_be_downloaded_is_named_though_others_were_under_way() {
    let (web, _) = slow_weights(Some("4"));
    let got = download(&format!("{}/m/", web.url), "mr_require_model_dir");
    assert_eq!(
        got.outcome.as_ref().map_err(String::as_str),
        Err("could not download model-4.safetensors from the model's source directory")
    );
}

#[test]
fn a_directory_on_a_site_with_one_index_of_all_its_files_is_read_from_that_index() {
    // As NeuralColumn serves a site: no page for a directory, and at the
    // root every file by its full path, sorted, a few to a page, with a
    // link to the page after.
    const FILES: [&str; 9] = [
        "ckpt/config.json",
        "ckpt/model.safetensors",
        "ckpt/my notes & more.txt",
        "ckpt/optimizer.pt",
        "ckpt/tokenizer/vocab.txt",
        "ckpt2/config.json",
        "other/a.txt",
        "other/b.txt",
        "other/c.txt",
    ];
    let site = host(|path, query| {
        if path != "/" {
            return FILES
                .contains(&path.trim_start_matches('/'))
                .then(|| Reply::Body(format!("contents of {path}").into_bytes()));
        }
        let link = |file: &str| file.replace(' ', "%20").replace('&', "&amp;");
        let after = query.strip_prefix("after=").unwrap_or("");
        let rest = FILES
            .iter()
            .filter(|file| **file > after)
            .collect::<Vec<_>>();
        let mut page = String::from("<!doctype html><title>Files</title><ul>");
        for file in rest.iter().take(2) {
            let _ = write!(
                page,
                "<li><a href=\"/{}\">{}</a><span>1 B</span></li>",
                link(file),
                link(file)
            );
        }
        page.push_str("</ul>");
        if let Some(last) = rest.get(1).filter(|_| rest.len() > 2) {
            let _ = write!(
                page,
                "<p><a href=\"/?after={}\">Next</a></p>",
                link(last).replace('/', "%2F")
            );
        }
        body(&page)
    });
    let got = download(&format!("{}/ckpt/", site.url), "mr_require_model_dir");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.names(),
        [
            "config.json",
            "model.safetensors",
            "my notes & more.txt",
            "tokenizer/vocab.txt"
        ]
    );
    assert_eq!(
        got.files()["my notes & more.txt"],
        "contents of /ckpt/my notes & more.txt"
    );
    // The index is read from the directory on, and no further than the
    // page on which it leaves the directory.
    let pages = site
        .asked_in_full()
        .into_iter()
        .filter(|target| target.starts_with("/?after="))
        .collect::<Vec<_>>();
    assert_eq!(
        pages,
        [
            "/?after=ckpt/",
            "/?after=ckpt/model.safetensors",
            "/?after=ckpt/optimizer.pt"
        ]
    );

    // The same directory, named without its slash.
    let got = download(&format!("{}/ckpt", site.url), "");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(got.names().len(), 4);

    // A neighbour whose name begins the same way is not part of it.
    let got = download(&format!("{}/ckpt2/", site.url), "");
    assert_eq!(got.names(), ["config.json"]);
}

/// One page of an S3 bucket listing.
fn bucket_page(keys: &[&str], next: Option<&str>) -> Option<Reply> {
    let mut page = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>ckpts</Name>",
    );
    match next {
        Some(token) => {
            page.push_str("<IsTruncated>true</IsTruncated><NextContinuationToken>");
            page.push_str(token);
            page.push_str("</NextContinuationToken>");
        }
        None => page.push_str("<IsTruncated>false</IsTruncated>"),
    }
    for key in keys {
        page.push_str("<Contents><Key>");
        page.push_str(&key.replace('&', "&amp;"));
        page.push_str("</Key><Size>1</Size></Contents>");
    }
    page.push_str("</ListBucketResult>");
    body(&page)
}

#[test]
fn a_directory_in_a_bucket_is_listed_through_the_bucket() {
    // The bucket named in the path, as S3's path style and Google's storage
    // have it, with a listing that comes in two pages.
    let by_path = host(|path, query| match (path, query) {
        ("/ckpts", "list-type=2&prefix=run 7/step-900/") => bucket_page(
            &[
                "run 7/step-900/",
                "run 7/step-900/config.json",
                "run 7/step-900/a & b.txt",
            ],
            Some("tok/1+="),
        ),
        ("/ckpts", "list-type=2&prefix=run 7/step-900/&continuation-token=tok/1+=") => bucket_page(
            &[
                "run 7/step-900/model.safetensors",
                "run 7/step-900/tokenizer/vocab.txt",
                "run 7/step-900/optimizer.pt",
            ],
            None,
        ),
        ("/ckpts/run 7/step-900/config.json", "") => body("{}"),
        ("/ckpts/run 7/step-900/a & b.txt", "") => body("both"),
        ("/ckpts/run 7/step-900/model.safetensors", "") => body("weights"),
        ("/ckpts/run 7/step-900/tokenizer/vocab.txt", "") => body("vocab"),
        _ => None,
    });
    let got = download(&format!("{}/ckpts/run%207/step-900/", by_path.url), "");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.names(),
        [
            "a & b.txt",
            "config.json",
            "model.safetensors",
            "tokenizer/vocab.txt"
        ]
    );
    assert_eq!(got.files()["a & b.txt"], "both");

    // The bucket named by the host, as S3's other style has it.
    let by_host = host(|path, query| match (path, query) {
        ("/", "list-type=2&prefix=final/") => {
            bucket_page(&["final/config.json", "final/model.gguf"], None)
        }
        ("/final/config.json", "") => body("{}"),
        ("/final/model.gguf", "") => body("GGUF and the rest"),
        _ => None,
    });
    let got = download(&format!("{}/final/", by_host.url), "mr_pick_gguf");
    assert_eq!(got.outcome.as_deref(), Ok("model/model.gguf"));
}

/// A host that serves files and lists nothing, holding a model in the
/// Hugging Face layout with code of its own.
fn unlisted(weights: &'static [(&'static str, &'static str)]) -> Host {
    host(move |path, _| {
        let name = path.strip_prefix("/public/model/")?;
        if let Some((_, content)) = weights.iter().find(|(file, _)| *file == name) {
            return body(content);
        }
        match name {
            "config.json" => body(
                "{\n  \"auto_map\": {\n    \"AutoConfig\": \"configuration_x.XConfig\",\n    \
                 \"AutoModelForCausalLM\": \"org/base--modeling_x.XModel\"\n  },\n  \"x\": 1\n}",
            ),
            "tokenizer_config.json" => {
                body("{\"auto_map\": {\"AutoTokenizer\": [\"tokenization_x.XTokenizer\", null]}}")
            }
            "tokenizer.json" => body("{\"tokens\": []}"),
            "chat_template.jinja" => body("{{ messages }}"),
            "configuration_x.py" => body("class XConfig: ..."),
            "modeling_x.py" => body("class XModel: ..."),
            "tokenization_x.py" => body("class XTokenizer: ..."),
            // There, but nothing says so.
            "notes.txt" => body("unlisted"),
            _ => None,
        }
    })
}

#[test]
fn a_directory_no_host_will_list_is_fetched_by_the_names_a_model_uses() {
    let sharded = unlisted(&[
        (
            "model.safetensors.index.json",
            "{\"metadata\": {}, \"weight_map\": {\"a\": \"model-00001-of-00002.safetensors\", \
             \"b\": \"model-00002-of-00002.safetensors\", \"c\": \"model-00001-of-00002.safetensors\"}}",
        ),
        ("model-00001-of-00002.safetensors", "part one"),
        ("model-00002-of-00002.safetensors", "part two"),
    ]);
    let got = download(
        &format!("{}/public/model/", sharded.url),
        "mr_require_model_dir",
    );
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.names(),
        [
            "chat_template.jinja",
            "config.json",
            "configuration_x.py",
            "model-00001-of-00002.safetensors",
            "model-00002-of-00002.safetensors",
            "model.safetensors.index.json",
            "modeling_x.py",
            "tokenization_x.py",
            "tokenizer.json",
            "tokenizer_config.json",
        ]
    );
    assert_eq!(got.files()["model-00002-of-00002.safetensors"], "part two");

    for single in ["model.safetensors", "pytorch_model.bin"] {
        let weights: &'static [(&str, &str)] = if single == "model.safetensors" {
            &[("model.safetensors", "all of it")]
        } else {
            &[("pytorch_model.bin", "all of it")]
        };
        let got = download(&format!("{}/public/model/", unlisted(weights).url), "");
        assert_eq!(got.outcome.as_deref(), Ok("model"), "{single}");
        assert_eq!(got.files()[single], "all of it");
    }

    // A configuration and no weights by any name looked for.
    let bare = download(&format!("{}/public/model/", unlisted(&[]).url), "");
    let why = bare.outcome.clone().expect_err("refused");
    assert!(
        why.contains("has a config.json but none of the weights"),
        "{why}"
    );

    // Nothing at all.
    let empty = download(&format!("{}/nowhere/", unlisted(&[]).url), "");
    let why = empty.outcome.clone().expect_err("refused");
    assert!(
        why.starts_with("nothing could be listed at the model's source URL"),
        "{why}"
    );
}

/// A directory with a signed query, two links to the tokenizer, and the
/// metadata tree left by the tool that downloaded the checkpoint.
fn indexed_checkpoint(path: &str, query: &str) -> Option<Reply> {
    if query != "sig=a/b" {
        return None;
    }
    match path {
        "/ckpt" => Some(Reply::Moved("/ckpt/?sig=a%2Fb".to_string())),
        "/ckpt/" => body(
            "<!DOCTYPE html><html><body><a href=\"config.json\">config.json</a>\
             <a href=\"model.safetensors\">model.safetensors</a>\
             <a href=\"tokenizer/\">text</a><a href=\"./tokenizer/\">icon</a>\
             <a href=\".cache/\">metadata</a></body></html>",
        ),
        "/ckpt/config.json" => body("{}"),
        "/ckpt/model.safetensors" => body("weights"),
        "/ckpt/tokenizer/" => body("<a href=\"vocab.txt\">vocabulary</a>"),
        "/ckpt/tokenizer/vocab.txt" => body("vocabulary"),
        "/ckpt/.cache/" => body("<a href=\"huggingface/\">huggingface</a>"),
        "/ckpt/.cache/huggingface/" => body("<a href=\"download/\">download</a>"),
        "/ckpt/.cache/huggingface/download/" => body("<a href=\"weights.metadata\">metadata</a>"),
        _ => None,
    }
}

#[test]
fn a_directory_named_without_its_slash_is_still_a_directory() {
    let web = host(indexed_checkpoint);
    let got = download(
        &format!("{}/ckpt?sig=a%2Fb", web.url),
        "mr_require_model_dir",
    );
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(
        got.names(),
        ["config.json", "model.safetensors", "tokenizer/vocab.txt"]
    );
    let mut requests = web.asked();
    requests.sort();
    assert_eq!(
        requests,
        [
            "/ckpt",
            "/ckpt/",
            "/ckpt/config.json",
            "/ckpt/model.safetensors",
            "/ckpt/tokenizer/",
            "/ckpt/tokenizer/vocab.txt"
        ]
    );

    // A bucket has nothing by the directory's name alone.
    let bare = unlisted(&[("model.safetensors", "all of it")]);
    let got = download(&format!("{}/public/model", bare.url), "");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(got.files()["model.safetensors"], "all of it");

    // And a URL with nothing behind it either way says so once.
    let got = download(&format!("{}/public/nothing.gguf", bare.url), "");
    assert_eq!(
        got.outcome.clone().expect_err("refused"),
        "could not download the model from its source URL: its host answered 404"
    );
}

#[test]
fn a_different_redirect_query_cannot_supply_the_directory_index() {
    let web = host(|path, query| match (path, query) {
        ("/ckpt", _) => Some(Reply::Moved("/ckpt/?view=public".to_string())),
        ("/ckpt/", "view=public") => body("<html><a href=\"other\">other</a></html>"),
        ("/ckpt/", "view=pinned") => body("<html><a href=\"chosen\">chosen</a></html>"),
        ("/ckpt/chosen", "view=pinned") => body("correct bytes"),
        _ => None,
    });
    let got = download(&format!("{}/ckpt?view=pinned", web.url), "");
    assert_eq!(got.files()["chosen"], "correct bytes");
    assert_eq!(
        web.asked_in_full(),
        [
            "/ckpt?view=pinned",
            "/ckpt/?view=public",
            "/ckpt/?view=pinned",
            "/ckpt/chosen?view=pinned"
        ]
    );
}

#[test]
fn a_directory_of_checkpoints_is_refused_and_a_directory_of_one_is_that_one() {
    let run = host(|path, _| match path {
        "/run/" => body(
            "<a href=\"checkpoint-500/\">checkpoint-500/</a>\
             <a href=\"checkpoint-1000/\">checkpoint-1000/</a>",
        ),
        "/run/checkpoint-500/" | "/run/checkpoint-1000/" | "/only/final/" => {
            body("<a href=\"config.json\">config.json</a><a href=\"model.safetensors\">weights</a>")
        }
        "/only/" => body("<a href=\"final/\">final/</a>"),
        "/only/final/config.json" => body("{}"),
        "/only/final/model.safetensors" => body("weights"),
        _ => None,
    });
    let got = download(&format!("{}/run/", run.url), "");
    assert_eq!(
        got.outcome.clone().expect_err("refused"),
        "the model's source directory holds no files of its own, only other directories \
         (checkpoint-1000, checkpoint-500): point the source at the one to serve"
    );
    // Nothing was downloaded to find that out.
    assert!(!run.asked().iter().any(|path| path.contains("config.json")));

    let got = download(&format!("{}/only/", run.url), "mr_require_model_dir");
    assert_eq!(got.outcome.as_deref(), Ok("model/final"));
}

#[test]
fn ninfer_accepts_v3_and_v4_but_refuses_sidecars_and_other_weights() {
    let files = host(|path, _| match path {
        "/v3.ninfer" => body("NINFER\0\u{3}<html> in a tokenizer"),
        "/v4.ninfer" => body("NINFER\0\u{4}data"),
        "/part.ninfer" => body("NINPRT\0\u{3}part"),
        "/bad.ninfer" => body("GGUF\u{3}other weights"),
        _ => None,
    });
    for version in ["v3", "v4"] {
        let got = download(
            &format!("{}/{version}.ninfer?download=1", files.url),
            "mr_require_ninfer",
        );
        assert_eq!(
            got.outcome.as_ref().unwrap(),
            &format!("download/{version}.ninfer")
        );
    }
    let mismatch = download(
        &format!("{}/v4.ninfer", files.url),
        &format!("NINFER_SHA256={} mr_require_ninfer", "0".repeat(64)),
    );
    assert_eq!(
        mismatch.outcome.as_ref().unwrap_err(),
        "the NInfer artifact does not match NINFER_SHA256"
    );
    for file in ["part", "bad"] {
        let got = download(&format!("{}/{file}.ninfer", files.url), "mr_require_ninfer");
        assert_eq!(
            got.outcome.as_ref().unwrap_err(),
            "the model's source is not a single NInfer v3 or v4 artifact"
        );
    }
}

#[test]
fn muse_reuses_a_verified_pack_and_rebuilds_a_corrupt_one() {
    let recipe = include_str!("runtime/ninfer_muse.sh");
    let setup = r#"
        dir=$(mr_model_dir)
        mkdir -p "$dir"
        cached="$dir/muse-3e1c3bce02b5.ninfer"
        printf 'NINFER\0\4test' > "$cached"
        sha256sum "$cached" | cut -d' ' -f1 > "$cached.sha256"
        mr_fetch() { mr_fail "tried to download $1"; }
    "#;
    let reused = prepare_with(STAGE2, &format!("{setup}\n{recipe}\nmr_require_ninfer"));
    assert_eq!(
        reused.outcome.as_deref(),
        Ok("model/muse-3e1c3bce02b5.ninfer")
    );
    let rebuild = prepare_with(
        STAGE2,
        &format!("{setup}\necho bad >> \"$cached\"\n{recipe}"),
    );
    assert!(
        rebuild
            .outcome
            .as_ref()
            .unwrap_err()
            .starts_with("tried to download https://github.com/astral-sh/uv/")
    );
}

#[test]
fn basalt_checks_the_pack_header_and_skips_directory_detection() {
    let files = host(|path, _| match path {
        "/model.basalt" => body("BASALTMF\u{1}<html> in a tokenizer"),
        "/other.basalt" => body("GGUF\u{3}wrong model"),
        _ => None,
    });
    let got = download(
        &format!("{}/model.basalt?download=1", files.url),
        "mr_require_basalt",
    );
    assert_eq!(got.outcome.as_deref(), Ok("download/model.basalt"));
    let wrong = download(&format!("{}/other.basalt", files.url), "mr_require_basalt");
    assert_eq!(
        wrong.outcome.as_ref().expect_err("refused"),
        "the model's source is not a Basalt pack"
    );
}

#[test]
fn a_single_file_and_an_archive_download_as_before() {
    let files = host(|path, _| match path {
        "/models/small.gguf" => body("GGUF\u{3}the rest of the file"),
        "/models/weights.bin" => body("not a model the script knows"),
        _ => None,
    });
    let got = download(
        &format!("{}/models/small.gguf?download=1", files.url),
        "mr_pick_gguf",
    );
    assert_eq!(got.outcome.as_deref(), Ok("download/small.gguf"));

    // A file that is no archive is no model directory, and the reason says
    // what would be.
    let got = download(
        &format!("{}/models/weights.bin", files.url),
        "mr_require_model_dir",
    );
    assert_eq!(
        got.outcome.clone().expect_err("refused"),
        "the source must be a directory of model files, or a tar or zip archive of one"
    );

    // An archive of one folder, made here with tar.
    let scratch = std::env::temp_dir().join(format!("mr-archive-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(scratch.join("step-900")).expect("mkdir");
    std::fs::write(scratch.join("step-900/config.json"), "{}").expect("write");
    std::fs::write(scratch.join("step-900/model.safetensors"), "weights").expect("write");
    let made = Command::new("tar")
        .args(["-czf", "step-900.tar.gz", "step-900"])
        .current_dir(&scratch)
        .status()
        .expect("tar is needed for this test");
    assert!(made.success());
    let archive = std::fs::read(scratch.join("step-900.tar.gz")).expect("archive");
    let _ = std::fs::remove_dir_all(&scratch);
    let store = host(move |path, _| match path {
        "/runs/step-900.tar.gz" => Some(Reply::Body(archive.clone())),
        "/runs/truncated" => Some(Reply::Body(archive[..archive.len() - 8].to_vec())),
        _ => None,
    });
    let got = download(
        &format!("{}/runs/step-900.tar.gz", store.url),
        "mr_require_model_dir",
    );
    assert_eq!(got.outcome.as_deref(), Ok("model/step-900"));
    assert_eq!(
        got.names(),
        ["step-900/config.json", "step-900/model.safetensors"]
    );
    let corrupt = download(
        &format!("{}/runs/truncated", store.url),
        "mr_require_model_dir",
    );
    assert_eq!(
        corrupt
            .outcome
            .as_ref()
            .expect_err("incomplete gzip refused"),
        "could not unpack the model archive"
    );
}

/// Use real backoff and the same origin behavior for both bootstraps.
#[test]
#[ignore = "local interrupted checkpoint benchmark"]
fn benchmark_interrupted_checkpoint() {
    let baseline = std::env::var_os("MODELRELAY_BENCH_BASELINE")
        .map(|p| std::fs::read_to_string(p).expect("read baseline bootstrap"));
    for (label, bootstrap) in [("baseline", baseline.as_deref()), ("current", Some(STAGE2))] {
        let Some(bootstrap) = bootstrap else { continue };
        let count = AtomicUsize::new(0);
        let sent = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::clone(&sent);
        let web = host_with_headers(move |_, _, req| {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            let reply = match (attempt, header(req, "range")) {
                (0, None) => FIRST_DROP,
                (1, Some("bytes=4-")) => SECOND_DROP,
                (_, Some("bytes=8-")) => LAST_RANGE,
                (_, None) => WHOLE,
                _ => return None,
            };
            bytes.fetch_add(
                reply.split_once("\r\n\r\n").unwrap().1.len(),
                Ordering::SeqCst,
            );
            Some(Reply::Raw(format!("HTTP/1.1 {reply}")))
        });
        let start = std::time::Instant::now();
        let got = download_with(
            bootstrap,
            &format!("{}/weights.gguf", web.url),
            "mr_require_model_dir gguf",
        );
        assert_eq!(got.outcome.as_deref(), Ok("download/weights.gguf"));
        assert_eq!(
            std::fs::read(got.data.join("download/weights.gguf")).unwrap(),
            b"GGUFabcdefgh"
        );
        eprintln!(
            "{label} {:?}, {} GETs, {} body bytes",
            start.elapsed(),
            web.asked().len(),
            sent.load(Ordering::SeqCst)
        );
    }
}

/// A listed checkpoint with twelve small configs, two weights and a tokenizer.
fn mixed_checkpoint(path: &str) -> Option<Reply> {
    if path == "/mixed/" {
        let mut index = String::new();
        for i in 0..12 {
            writeln!(index, r#"<a href="config-{i}.json">configuration</a>"#).unwrap();
        }
        for name in [
            "model-1.safetensors",
            "model-2.safetensors",
            "tokenizer.json",
        ] {
            writeln!(index, r#"<a href="{name}">data</a>"#).unwrap();
        }
        return body(&index);
    }
    // A fixed service time per payload models a per-connection bandwidth cap.
    if path.ends_with(".safetensors") || path.ends_with("tokenizer.json") {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    body(path)
}

fn assert_mixed_checkpoint(download: &Downloaded, requests: usize) {
    let files = download.files();
    assert_eq!(files.len(), 15);
    assert_eq!(requests, 1 + files.len());
    for (name, contents) in files {
        assert_eq!(contents, format!("/mixed/{name}"));
    }
}

/// A local paired benchmark. An optional older bootstrap.rs runs against the
/// very same origin and files. Every trial starts with an empty model cache.
#[test]
#[ignore = "local checkpoint preparation benchmark"]
fn benchmark_checkpoint_preparation() {
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!("mr-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let size = 128 * 1024 * 1024;
    std::fs::File::create(dir.join("weights"))
        .unwrap()
        .set_len(size)
        .unwrap();
    let archive = Command::new("tar")
        .current_dir(&dir)
        .args(["-czf", "-", "weights"])
        .output()
        .unwrap();
    assert!(archive.status.success());
    std::fs::remove_dir_all(dir).unwrap();

    let mut listing = String::new();
    for i in 0..24 {
        writeln!(listing, "<a href=\"part-{i}\">part</a>").unwrap();
    }
    let web = host(move |path, query| {
        std::thread::sleep(Duration::from_millis(50));
        match path {
            "/listed/" => body(&listing),
            p if p.starts_with("/listed/part-") => body("shard"),
            p if p.starts_with("/mixed/") => mixed_checkpoint(p),
            "/unlisted/config.json" => body("{}"),
            "/unlisted/model.safetensors" => body("shard"),
            p if p.starts_with("/components/") => component_tree(path, query),
            "/checkpoint" => Some(Reply::Body(archive.stdout.clone())),
            _ => indexed_checkpoint(path, query),
        }
    });
    let baseline = std::env::var_os("MODELRELAY_BENCH_BASELINE")
        .map(|path| std::fs::read_to_string(path).expect("read baseline bootstrap.rs"));
    let mut versions = vec![("current", STAGE2)];
    if let Some(old) = baseline.as_deref() {
        versions.push(("baseline", old));
    }
    for source in [
        "components/?sig=a%2Fb",
        "ckpt?sig=a%2Fb",
        "listed/",
        "mixed/",
        "unlisted/",
        "checkpoint",
    ] {
        let mut samples = BTreeMap::<_, Vec<_>>::new();
        for _ in 0..3 {
            for &(label, script) in &versions {
                let requests = web.asked().len();
                let start = Instant::now();
                let got = download_with(
                    script,
                    &format!("{}/{source}", web.url),
                    "mr_require_model_dir",
                );
                let elapsed = start.elapsed();
                assert_eq!(got.outcome.as_deref(), Ok("model"));
                match source {
                    "checkpoint" => assert_eq!(
                        std::fs::metadata(got.data.join("model/weights"))
                            .unwrap()
                            .len(),
                        size
                    ),
                    "listed/" => assert_eq!(got.files().len(), 24),
                    "mixed/" => assert_mixed_checkpoint(&got, web.asked().len() - requests),
                    "components/?sig=a%2Fb" => {
                        assert_eq!(got.files().len(), 9);
                        assert_eq!(web.asked().len() - requests, 26);
                    }
                    "ckpt?sig=a%2Fb" => assert_eq!(
                        got.files(),
                        BTreeMap::from([
                            ("config.json".into(), "{}".into()),
                            ("model.safetensors".into(), "weights".into()),
                            ("tokenizer/vocab.txt".into(), "vocabulary".into()),
                        ])
                    ),
                    _ => assert_eq!(got.files()["model.safetensors"], "shard"),
                }
                samples
                    .entry(label)
                    .or_default()
                    .push((elapsed, web.asked().len() - requests));
            }
            versions.reverse();
        }
        for (label, mut times) in samples {
            times.sort();
            eprintln!(
                "{source} {label} median {:.3}s, {} GETs (n={})",
                times[1].0.as_secs_f64(),
                times[1].1,
                times.len()
            );
        }
    }
}
