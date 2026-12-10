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
                let response = match route(&unescape(path), &unescape(query)) {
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
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let data = std::env::temp_dir().join(format!(
        "mr-download-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&data);
    let from = STAGE2
        .find("# Downloads URL to DEST")
        .expect("where the download helpers start");
    let to = STAGE2
        .find("# Work on whichever disk")
        .expect("where the download helpers end");
    let script = format!(
        "set -u\nMR_DATA='{data}'\nmr_log() {{ :; }}\nmr_phase() {{ :; }}\n\
         mr_fail() {{ echo \"FAILED: $*\"; exit 1; }}\n{helpers}\n\
         mr_download_model '{url}'\n{then}\necho \"PATH: $MR_MODEL_PATH\"\n",
        data = data.display(),
        helpers = &STAGE2[from..to],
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

#[test]
fn a_directory_named_without_its_slash_is_still_a_directory() {
    // A web server sends the browser on to the directory's own page.
    let web = host(|path, _| match path {
        "/ckpt" => Some(Reply::Moved("/ckpt/".to_string())),
        "/ckpt/" => body(
            "<!DOCTYPE html><html><body><a href=\"config.json\">config.json</a>\
             <a href=\"model.safetensors\">model.safetensors</a></body></html>",
        ),
        "/ckpt/config.json" => body("{}"),
        "/ckpt/model.safetensors" => body("weights"),
        _ => None,
    });
    let got = download(&format!("{}/ckpt", web.url), "mr_require_model_dir");
    assert_eq!(got.outcome.as_deref(), Ok("model"));
    assert_eq!(got.names(), ["config.json", "model.safetensors"]);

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
    let store = host(move |path, _| {
        (path == "/runs/step-900.tar.gz").then(|| Reply::Body(archive.clone()))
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
}
