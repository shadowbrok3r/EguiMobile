use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;

fn sample(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    (0..len)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if i % 5 == 0 {
                (x & 0xff) as u8
            } else {
                (i % 251) as u8
            }
        })
        .collect()
}

fn sha(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn encode(data: &[u8], base: Option<&[u8]>, window_log: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = match base {
        Some(b) => zstd::stream::write::Encoder::with_ref_prefix(&mut out, 3, b).unwrap(),
        None => zstd::stream::write::Encoder::new(&mut out, 3).unwrap(),
    };
    enc.window_log(window_log).unwrap();
    enc.long_distance_matching(true).unwrap();
    enc.include_contentsize(true).unwrap();
    enc.set_pledged_src_size(Some(data.len() as u64)).unwrap();
    enc.write_all(data).unwrap();
    enc.finish().unwrap();
    out
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("appstore-transfer-{}-{name}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Path, `Range` header and status of one request.
type Hit = (String, Option<String>, u16);

/// A tiny store: serves files with `ETag` = sha256, one `Range`, `If-Range`, and can cut a body short.
struct Server {
    base: String,
    hits: Arc<Mutex<Vec<Hit>>>,
    /// Bytes of the next body to send before dropping the connection.
    cut: Arc<AtomicUsize>,
}

impl Server {
    fn start(files: Vec<(&str, Vec<u8>)>) -> Self {
        let files: HashMap<String, Vec<u8>> =
            files.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let cut = Arc::new(AtomicUsize::new(usize::MAX));
        let (h, c) = (hits.clone(), cut.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let (mut range, mut if_range) = (None, None);
                loop {
                    let mut l = String::new();
                    if reader.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                    let (k, v) = l.split_once(':').unwrap_or(("", ""));
                    match k.to_ascii_lowercase().as_str() {
                        "range" => range = Some(v.trim().to_string()),
                        "if-range" => if_range = Some(v.trim().to_string()),
                        _ => {}
                    }
                }
                let mut out = stream;
                let Some(body) = files.get(&path) else {
                    h.lock().unwrap().push((path, range, 404));
                    let _ = out.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                };
                let etag = format!("\"{}\"", sha(body));
                let start = range
                    .as_deref()
                    .filter(|_| if_range.as_deref().is_none_or(|t| t == etag))
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.strip_suffix('-'))
                    .and_then(|s| s.parse::<usize>().ok());
                let (status, head, slice) = match start {
                    Some(s) if s >= body.len() => (
                        416,
                        format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\n",
                            body.len()
                        ),
                        &body[..0],
                    ),
                    Some(s) => (
                        206,
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{}/{}\r\nContent-Length: {}\r\n",
                            body.len() - 1,
                            body.len(),
                            body.len() - s
                        ),
                        &body[s..],
                    ),
                    None => (
                        200,
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len()),
                        &body[..],
                    ),
                };
                h.lock().unwrap().push((path, range, status));
                let _ = out.write_all(
                    format!(
                        "{head}ETag: {etag}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
                let n = c.swap(usize::MAX, Ordering::SeqCst).min(slice.len());
                let _ = out.write_all(&slice[..n]);
            }
        });
        Server { base, hits, cut }
    }

    fn statuses(&self) -> Vec<(String, u16)> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _, s)| (p.clone(), *s))
            .collect()
    }
}

fn client() -> reqwest::Client {
    #[cfg(feature = "tls")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

fn run<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

const PLENTY: Option<Memory> = Some(Memory {
    available: 8 << 30,
    total: 12 << 30,
});

fn transfer() -> Transfer {
    Transfer {
        zst: Some(Artifact {
            url: "/a/app.apk.zst".into(),
            size: 90,
            sha256: "z".into(),
            window_log: 27,
        }),
        deltas: vec![Delta {
            from_version_code: 7,
            from_sha256: "AA".into(),
            url: "/a/delta/7.zst".into(),
            size: 10,
            sha256: "d".into(),
            window_log: 29,
        }],
    }
}

#[test]
fn routes_prefer_a_matching_delta_then_the_zst_then_the_file() {
    let t = transfer();
    let base = Path::new("/data/app/base.apk");
    let names = |r: Vec<Route>| r.iter().map(Route::name).collect::<Vec<_>>();
    assert_eq!(
        names(plan(Some(&t), Some((base, "aa")), 100, "s", PLENTY)),
        ["delta", "zst", "full"]
    );
    assert_eq!(
        names(plan(Some(&t), Some((base, "bb")), 100, "s", PLENTY)),
        ["zst", "full"],
        "another base takes no delta"
    );
    assert_eq!(
        names(plan(Some(&t), None, 100, "s", PLENTY)),
        ["zst", "full"]
    );
    assert_eq!(
        names(plan(Some(&t), Some((base, "aa")), 80, "s", PLENTY)),
        ["delta", "full"],
        "a zst no smaller than the file is skipped"
    );
    assert_eq!(
        names(plan(None, Some((base, "aa")), 100, "s", PLENTY)),
        ["full"]
    );
    assert_eq!(
        names(plan(Some(&t), Some((base, "aa")), 100, "", PLENTY)),
        ["full"],
        "nothing to check a copy against"
    );
    assert_eq!(
        names(plan(Some(&t), Some((base, "aa")), 100, "s", None)),
        ["full"],
        "unknown memory takes the plain file"
    );
    match &plan(Some(&t), Some((base, "aa")), 100, "s", PLENTY)[0] {
        Route::Delta(d, p) => assert_eq!((d.from_version_code, p.as_path()), (7, base)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn memory_decides_which_copies_are_tried() {
    let t = transfer();
    let base = Path::new("/b.apk");
    let names = |m| {
        plan(Some(&t), Some((base, "aa")), 234_000_000, "s", Some(m))
            .iter()
            .map(Route::name)
            .collect::<Vec<_>>()
    };
    let need = decode_need(29, 234_000_000) + HEADROOM;
    assert_eq!(
        need,
        234_000_000 + (2 << 20) + (256 << 20),
        "the window is bounded by the decoded size"
    );
    assert_eq!(
        names(Memory {
            available: need,
            total: 4 << 30
        }),
        ["delta", "zst", "full"]
    );
    assert_eq!(
        names(Memory {
            available: need - 1,
            total: 4 << 30
        }),
        ["zst", "full"],
        "the zst's 128 MiB window still fits"
    );
    assert_eq!(
        names(Memory {
            available: 300 << 20,
            total: 4 << 30
        }),
        ["full"]
    );
    assert_eq!(
        names(Memory {
            available: 8 << 30,
            total: (3 << 30) - 1
        }),
        ["zst", "full"],
        "low-memory devices skip deltas"
    );
    let mut big = t.clone();
    big.deltas[0].window_log = 32;
    big.zst.as_mut().unwrap().window_log = 40;
    assert_eq!(
        plan(Some(&big), Some((base, "aa")), 100, "s", PLENTY)
            .iter()
            .map(Route::name)
            .collect::<Vec<_>>(),
        ["full"]
    );
    assert_eq!(decode_need(20, 1 << 30), (1 << 20) + (2 << 20));
}

#[test]
fn meminfo_parses() {
    let text =
        "MemTotal:       11861496 kB\nMemFree:          319308 kB\nMemAvailable:    5246944 kB\n";
    assert_eq!(
        Memory::parse(text),
        Some(Memory {
            available: 5_246_944 * 1024,
            total: 11_861_496 * 1024
        })
    );
    assert_eq!(Memory::parse("MemTotal: 1 kB\n"), None);
    assert!(Memory::read().is_some(), "this host has /proc/meminfo");
}

#[test]
fn the_wire_format_tolerates_missing_and_extra_fields() {
    let t: Transfer = serde_json::from_str(r#"{"zst":null,"future":1}"#).unwrap();
    assert_eq!(t, Transfer::default());
    let t: Transfer = serde_json::from_str(
        r#"{"zst":{"url":"/x","size":3,"sha256":"ab","tar_sha256":"cd"},"deltas":[{"from_version_code":16780544,"from_sha256":"68c1","url":"/jarvis/delta/16780544.zst","size":61970447,"sha256":"bdeb","window_log":29}]}"#,
    )
    .unwrap();
    assert_eq!(t.zst.as_ref().unwrap().window_log, 0);
    assert_eq!(t.delta_for_code(16780544).map(|d| d.size), Some(61970447));
    assert!(t.delta_for_code(1).is_none());
}

#[test]
fn content_range_must_continue_the_part() {
    assert!(content_range_ok("bytes 100-999/1000", 100, 1000));
    assert!(content_range_ok("bytes 100-999/*", 100, 1000));
    assert!(!content_range_ok("bytes 0-999/1000", 100, 1000));
    assert!(!content_range_ok("bytes 100-998/1000", 100, 1000));
    assert!(!content_range_ok("bytes 100-999/2000", 100, 1000));
    assert!(!content_range_ok("", 100, 1000));
}

#[test]
fn a_zst_copy_and_a_delta_decode_to_the_file() {
    let dir = scratch("decode");
    // Over the 1 MiB read buffer, so zstd streams and checks the window.
    let old = sample(2, 2_400_000);
    let mut new = old.clone();
    new[1000..1100].copy_from_slice(&sample(3, 100));
    new.extend_from_slice(&sample(4, 5000));
    let (wire, base, out) = (dir.join("w.zst"), dir.join("base.apk"), dir.join("out.apk"));
    std::fs::write(&base, &old).unwrap();

    std::fs::write(&wire, encode(&new, None, 22)).unwrap();
    decode_checked(&wire, None, &out, new.len() as u64, &sha(&new), 22).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), new);

    let patch = encode(&new, Some(&old), 23);
    assert!(
        patch.len() < new.len() / 10,
        "a delta of a small change is small ({})",
        patch.len()
    );
    std::fs::write(&wire, &patch).unwrap();
    decode_checked(&wire, Some(&base), &out, new.len() as u64, &sha(&new), 23).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), new);

    let err =
        decode_checked(&wire, Some(&base), &out, new.len() as u64, &sha(&new), 21).unwrap_err();
    assert!(
        err.contains("decoding failed"),
        "a frame wider than the cap is refused: {err}"
    );
    assert!(!out.exists(), "a failed decode leaves no output");

    let mut wrong = old.clone();
    wrong[2000..500_000].iter_mut().for_each(|b| *b ^= 0xff);
    std::fs::write(&base, &wrong).unwrap();
    assert!(
        decode_checked(&wire, Some(&base), &out, new.len() as u64, &sha(&new), 23).is_err(),
        "the wrong base never passes"
    );
    assert!(!out.exists());

    std::fs::write(&wire, encode(&new, None, 22)).unwrap();
    let err = decode_checked(&wire, None, &out, new.len() as u64 - 1, &sha(&new), 22).unwrap_err();
    assert!(
        err.contains("larger"),
        "output past the published size stops the decode: {err}"
    );
    let mut corrupt = encode(&new, None, 22);
    let mid = corrupt.len() / 2;
    corrupt[mid] ^= 0x55;
    std::fs::write(&wire, &corrupt).unwrap();
    assert!(decode_checked(&wire, None, &out, new.len() as u64, &sha(&new), 22).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_interrupted_download_resumes_with_range_and_if_range() {
    let dir = scratch("resume");
    let body = sample(9, 300_000);
    let server = Server::start(vec![
        ("/a/app.apk", body.clone()),
        ("/a/short", body[..1000].to_vec()),
    ]);
    let client = client();
    let part = dir.join("a.full-x.part");
    let got = AtomicU64::new(0);
    let url = format!("{}/a/app.apk", server.base);

    server.cut.store(100_000, Ordering::SeqCst);
    let err = run(fetch(
        &client,
        &url,
        &part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap_err();
    assert!(err.contains("interrupted"), "{err}");
    assert_eq!(
        std::fs::read(&part).unwrap(),
        body[..100_000],
        "the cut part is kept"
    );

    run(fetch(
        &client,
        &url,
        &part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap();
    assert_eq!(std::fs::read(&part).unwrap(), body);
    assert_eq!(got.load(Ordering::Relaxed), body.len() as u64);
    let hits = server.hits.lock().unwrap().clone();
    assert_eq!(hits[1].1.as_deref(), Some("bytes=100000-"));
    assert_eq!(hits[1].2, 206);

    // A body that ends short without a transport error keeps its part too.
    let short_part = dir.join("a.zst-y.part");
    let short_url = format!("{}/a/short", server.base);
    let err = run(fetch(
        &client,
        &short_url,
        &short_part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap_err();
    assert!(err.contains("interrupted at 1000 of"), "{err}");
    assert_eq!(std::fs::metadata(&short_part).unwrap().len(), 1000);

    // A part of another build: If-Range does not match, so the server sends the whole file.
    std::fs::write(&part, sample(10, 50_000)).unwrap();
    run(fetch(
        &client,
        &url,
        &part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap();
    assert_eq!(std::fs::read(&part).unwrap(), body);
    assert_eq!(server.statuses().last().unwrap().1, 200);

    // A part of the same length but other bytes fails the hash, then downloads afresh.
    let mut bad = body.clone();
    bad[5] ^= 1;
    std::fs::write(&part, &bad[..200_000]).unwrap();
    run(fetch(
        &client,
        &url,
        &part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap();
    assert_eq!(std::fs::read(&part).unwrap(), body);

    // A part already whole is checked without a request.
    let before = server.hits.lock().unwrap().len();
    run(fetch(
        &client,
        &url,
        &part,
        body.len() as u64,
        &sha(&body),
        &got,
    ))
    .unwrap();
    assert_eq!(server.hits.lock().unwrap().len(), before);
    std::fs::remove_dir_all(&dir).ok();
}

struct Release {
    old: Vec<u8>,
    new: Vec<u8>,
    patch: Vec<u8>,
    zst: Vec<u8>,
}

fn release() -> Release {
    let old = sample(20, 400_000);
    let mut new = old.clone();
    new[5000..5600].copy_from_slice(&sample(21, 600));
    new.extend_from_slice(&sample(22, 9000));
    let patch = encode(&new, Some(&old), 21);
    let zst = encode(&new, None, 20);
    Release {
        old,
        new,
        patch,
        zst,
    }
}

fn listing(r: &Release, patch_sha: &str, zst_sha: &str) -> Transfer {
    Transfer {
        zst: Some(Artifact {
            url: "/a/app.apk.zst".into(),
            size: r.zst.len() as u64,
            sha256: zst_sha.into(),
            window_log: 20,
        }),
        deltas: vec![Delta {
            from_version_code: 5,
            from_sha256: sha(&r.old),
            url: "/a/delta/5.zst".into(),
            size: r.patch.len() as u64,
            sha256: patch_sha.into(),
            window_log: 21,
        }],
    }
}

fn go(
    server: &Server,
    r: &Release,
    t: &Transfer,
    installed: Option<(i64, PathBuf)>,
    dest: &Path,
) -> Result<Outcome, String> {
    let target = Target {
        store: &server.base,
        slug: "a",
        url: None,
        size: r.new.len() as u64,
        sha256: &sha(&r.new),
        transfer: Some(t),
        installed,
    };
    run(download(&client(), &target, dest, &Progress::default()))
}

#[test]
fn a_delta_is_used_when_the_installed_build_is_its_base() {
    let dir = scratch("delta");
    let r = release();
    let base = dir.join("base.apk");
    std::fs::write(&base, &r.old).unwrap();
    let server = Server::start(vec![
        ("/a/app.apk", r.new.clone()),
        ("/a/app.apk.zst", r.zst.clone()),
        ("/a/delta/5.zst", r.patch.clone()),
    ]);
    let t = listing(&r, &sha(&r.patch), &sha(&r.zst));
    let dest = dir.join("a.apk");
    let out = go(&server, &r, &t, Some((5, base.clone())), &dest).unwrap();
    assert_eq!(
        (out.route, out.wire_size, out.failed.len()),
        ("delta", r.patch.len() as u64, 0)
    );
    assert_eq!(std::fs::read(&dest).unwrap(), r.new);
    assert_eq!(server.statuses(), [("/a/delta/5.zst".to_string(), 200)]);
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    assert!(
        left.iter()
            .all(|n| !n.ends_with(".part") && !n.ends_with(".decoding")),
        "{left:?}"
    );

    // Another installed build: no delta, the zstd copy.
    let out = go(&server, &r, &t, Some((4, base.clone())), &dest).unwrap();
    assert_eq!(out.route, "zst");
    assert_eq!(std::fs::read(&dest).unwrap(), r.new);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn every_failed_copy_falls_back_to_the_plain_file() {
    let dir = scratch("fallback");
    let r = release();
    let base = dir.join("base.apk");
    std::fs::write(&base, &r.old).unwrap();
    let dest = dir.join("a.apk");

    // The delta's listed hash is wrong and the zst is missing on the server.
    let server = Server::start(vec![
        ("/a/app.apk", r.new.clone()),
        ("/a/delta/5.zst", r.patch.clone()),
    ]);
    let t = listing(&r, &sha(b"other"), &sha(&r.zst));
    let out = go(&server, &r, &t, Some((5, base.clone())), &dest).unwrap();
    assert_eq!(out.route, "full");
    assert_eq!(out.failed.len(), 2, "{:?}", out.failed);
    assert_eq!(std::fs::read(&dest).unwrap(), r.new);

    // A delta applied to a base other than its own never passes the check.
    let mut other = r.old.clone();
    other[100..300_000].iter_mut().for_each(|b| *b ^= 0x0f);
    let swapped = dir.join("swapped.apk");
    std::fs::write(&swapped, &other).unwrap();
    let part = dir.join("w.part");
    std::fs::write(&part, &r.patch).unwrap();
    assert!(
        decode_checked(
            &part,
            Some(&swapped),
            &dir.join("x"),
            r.new.len() as u64,
            &sha(&r.new),
            21
        )
        .is_err()
    );

    // The plain file itself failing is the error.
    let empty = Server::start(vec![]);
    let err = go(&empty, &r, &t, None, &dest).unwrap_err();
    assert!(err.contains("HTTP 404"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn stale_parts_of_the_slug_are_swept_and_others_kept() {
    let dir = scratch("sweep");
    for n in [
        "a.full-0123.part",
        "a.delta-5-ab.part",
        "a.apk.decoding",
        "a.apk.part",
        "a.apk",
        "ab.full-1.part",
        "a-b.zst-1.part",
        "a.notes",
    ] {
        std::fs::write(dir.join(n), b"x").unwrap();
    }
    sweep(&dir, "a", &[dir.join("a.delta-5-ab.part")]);
    let mut left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "a-b.zst-1.part",
            "a.apk",
            "a.delta-5-ab.part",
            "a.notes",
            "ab.full-1.part"
        ]
    );
    assert_eq!(
        names(&dir, "a", "zst", "0123456789abcdef0123"),
        dir.join("a.zst-0123456789abcdef.part")
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Live check against a store: `LIVE_SLUG`, `LIVE_BASE` (an earlier build's APK), `LIVE_CODE` (its versionCode), `AS_URL`, `AS_KEY`.
#[test]
#[ignore = "needs a live store"]
fn live_store_delta() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let (store, slug, base, code) = (
        var("AS_URL"),
        var("LIVE_SLUG"),
        PathBuf::from(var("LIVE_BASE")),
        var("LIVE_CODE"),
    );
    #[cfg(feature = "tls")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut headers = reqwest::header::HeaderMap::new();
    let mut key = reqwest::header::HeaderValue::from_str(&var("AS_KEY")).unwrap();
    key.set_sensitive(true);
    headers.insert("x-api-key", key);
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    let update: serde_json::Value = run(async {
        client
            .get(format!("{store}/{slug}/update.json"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    let transfer: Transfer = serde_json::from_value(update["transfer"].clone()).unwrap();
    let (size, sha256) = (
        update["size"].as_u64().unwrap(),
        update["sha256"].as_str().unwrap().to_string(),
    );
    let dir = base.parent().unwrap().join(format!("live-{slug}"));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join(format!("{slug}.apk"));
    let target = Target {
        store: &store,
        slug: &slug,
        url: None,
        size,
        sha256: &sha256,
        transfer: Some(&transfer),
        installed: Some((code.parse().unwrap(), base)),
    };
    let started = std::time::Instant::now();
    let out = run(download(&client, &target, &dest, &Progress::default())).unwrap();
    let got = sha256_file_cached(&dest).unwrap();
    println!(
        "route {} wire {} of {size} in {:.1} s, failed {:?}",
        out.route,
        out.wire_size,
        started.elapsed().as_secs_f64(),
        out.failed
    );
    assert_eq!((out.route, got.as_str()), ("delta", sha256.as_str()));
}

#[test]
fn a_beta_comes_from_its_own_path() {
    let dir = scratch("beta");
    let (stable, beta) = (b"stable".to_vec(), b"the beta".to_vec());
    let server = Server::start(vec![("/a/app.apk", stable), ("/a/beta/app.apk", beta.clone())]);
    let dest = dir.join("a.apk");
    let target = Target {
        store: &server.base,
        slug: "a",
        url: Some("/a/beta/app.apk"),
        size: beta.len() as u64,
        sha256: &sha(&beta),
        transfer: None,
        installed: None,
    };
    let out = run(download(&client(), &target, &dest, &Progress::default())).unwrap();
    assert_eq!((out.route, std::fs::read(&dest).unwrap()), ("full", beta));
    std::fs::remove_dir_all(&dir).ok();
}

/// Decodes a local delta for a memory reading: `LOCAL_WIRE`, `LOCAL_BASE`, `LOCAL_SIZE`, `LOCAL_SHA`, `LOCAL_WINDOW`.
#[test]
#[ignore = "needs local APKs"]
fn local_delta_decode() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let wire = PathBuf::from(var("LOCAL_WIRE"));
    let out = wire.with_extension("decoded");
    let started = std::time::Instant::now();
    decode_checked(
        &wire,
        Some(Path::new(&var("LOCAL_BASE"))),
        &out,
        var("LOCAL_SIZE").parse().unwrap(),
        &var("LOCAL_SHA"),
        var("LOCAL_WINDOW").parse().unwrap(),
    )
    .unwrap();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak: Vec<&str> = status
        .lines()
        .filter(|l| l.starts_with("VmHWM") || l.starts_with("RssAnon") || l.starts_with("RssFile"))
        .collect();
    println!(
        "decoded in {:.2} s, {peak:?}",
        started.elapsed().as_secs_f64()
    );
    std::fs::remove_file(&out).ok();
}
