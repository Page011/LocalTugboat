//! The update check, download and signature check against a local server on 127.0.0.1 (nothing leaves the PC),
//! through the real updater plugin on Tauri's mock runtime. The installer itself is never started.
//!
//! The key pairs are throwaway ones made for these tests (the private halves were discarded). `SIGNATURE` signs
//! `PAYLOAD` for version 0.4.0 under `PUBKEY`; it was made by `tauri signer sign --app-version 0.4.0`, the same
//! signer a release build uses.
//!
//! One test, `the_real_endpoint_answers`, goes to the internet and is ignored by default:
//! `cargo test -p tugboat-desktop --test updater_flow -- --ignored`.

#![cfg(all(windows, target_arch = "x86_64"))]

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use tauri::{
    async_runtime::block_on,
    test::{mock_builder, mock_context, noop_assets, MockRuntime},
    Listener as _,
};
use tugboat_core::Settings;
use tugboat_desktop_lib::{
    backend::{ev, Backend, Emitter, StartOptions},
    drop::NativeDrop,
    error::CmdError,
    keys::{KeyError, KeyStore},
    library::LibraryOptions,
    paths::Paths,
    tray::TrayState,
    updates::{decide, fetch, install, Checked, Decision, Failed, Failure, Inputs, Overrides, Stage, UpdateReady, Updates, Why, FOUND_KEY},
};

const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEQyM0ExMDlDM0RENjYyMjYKUldRbVl0WTluQkE2MHBHSWZiK0lwY3gzRVpkQVVPNzkyU3ZKMXBvV0dUY0QwSDFoQUVOV1V2S1oK";
const OTHER_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDk1RjZBNUFCRERCNjAxRDIKUldUU0FiYmRxNlgybFNnS3VldWU0NXhhRmxZQ1Rodjk3K1JQVytBdm1HcEVkN0ZRcW5CMXd4K2gK";
const PAYLOAD: &[u8] = b"Not a real installer: bytes for the updater signature test.";
const SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRbVl0WTluQkE2MHVvZGtISU5WQXQrS2QwbUZiSWwwRElGc0dWTVE4OTF6RHVUdm9JNTlRV3hnallFY2ZRWUVhT1BuVjlZUElpdVdFT29zWncxN2RZOEZyTXJWMGpHbmdVPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk1NDcwMDcwCWZpbGU6cGF5bG9hZC5iaW4JdmVyc2lvbjowLjQuMApDWUVjbVFHRHhtV3cvbUoxMVNNc1ArRmZic0JWcCs2dDQxcE1ZRVR3RWR1UEtYSFY0eE1UOEVoQ0hxcHRwc3A2YkVFU1NyMXhSaTFoVnArQTRsTnJEZz09Cg==";
/// The installer is published under a different name than the one the signature's comment records.
const INSTALLER_PATH: &str = "/LocalTugboat_0.4.0_x64-setup.exe";

type Routes = HashMap<String, (u16, Vec<u8>)>;

struct Server {
    port: u16,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

fn answer(mut s: TcpStream, routes: &Routes, hits: &Mutex<Vec<String>>) {
    let mut buf = [0u8; 4096];
    let mut seen = Vec::new();
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&seen).lines().next().unwrap_or("").to_string();
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    hits.lock().unwrap().push(path.clone());
    let (status, body) = routes.get(&path).cloned().unwrap_or((404, b"not found".to_vec()));
    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n", body.len());
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(&body);
}

/// Bind first (the manifest needs the port), then serve `routes(port)` until the test process ends.
fn serve(routes: impl FnOnce(u16) -> Routes) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let routes = Arc::new(routes(port));
    let hits = Arc::new(Mutex::new(Vec::new()));
    let h = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (routes, hits) = (routes.clone(), h.clone());
            thread::spawn(move || answer(stream, &routes, &hits));
        }
    });
    Server { port, hits }
}

fn manifest(version: &str, port: u16) -> Vec<u8> {
    json!({
        "version": version,
        "notes": "test",
        "pub_date": "2026-11-24T10:00:00Z",
        "platforms": { "windows-x86_64": { "signature": SIGNATURE, "url": format!("http://127.0.0.1:{port}{INSTALLER_PATH}") } }
    })
    .to_string()
    .into_bytes()
}

/// A normal release: `latest.json` announcing `version`, and the installer.
fn release(version: &'static str, installer: Vec<u8>) -> Server {
    serve(move |port| {
        let mut r = Routes::new();
        r.insert("/latest.json".into(), (200, manifest(version, port)));
        r.insert(INSTALLER_PATH.into(), (200, installer));
        r
    })
}

/// A mock app running this version with the updater plugin configured like `tauri.conf.json`.
fn app(current: &str, endpoint: Option<&str>) -> tauri::App<MockRuntime> {
    let mut ctx = mock_context(noop_assets());
    ctx.package_info_mut().version = current.parse().expect("test version");
    ctx.config_mut().plugins.0.insert(
        "updater".into(),
        json!({
            "pubkey": PUBKEY,
            "endpoints": endpoint.map(|e| vec![e.to_string()]).unwrap_or_default(),
            "requireSignedVersion": true,
            "dangerousInsecureTransportProtocol": true,
            "windows": { "installMode": "passive" }
        }),
    );
    mock_builder().plugin(tauri_plugin_updater::Builder::new().build()).build(ctx).expect("mock app")
}

fn ov(s: &Server) -> Overrides {
    Overrides { url: Some(s.url("/latest.json")), pubkey: None }
}

fn run(app: &tauri::App<MockRuntime>, o: &Overrides) -> Result<Checked, Failed> {
    block_on(fetch(app.handle(), o, None))
}

struct Key;

impl KeyStore for Key {
    fn load(&self) -> Result<Option<[u8; 32]>, KeyError> {
        Ok(Some([7; 32]))
    }
    fn save(&self, _key: &[u8; 32]) -> Result<(), KeyError> {
        Ok(())
    }
}

/// While a test holds the lock, a drop copy waits just before its end and the library thread at its next news.
#[derive(Default)]
struct Gate(Mutex<()>);

impl Emitter for Gate {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        let copied = event == ev::DROP_RESULT && payload["copied"] != serde_json::json!([]);
        if copied || event == ev::LIBRARY {
            drop(self.0.lock());
        }
    }
    fn tray(&self, _state: TrayState, _tooltip: &str) {}
}

/// A backend on a throwaway profile, on 127.0.0.1 only.
fn backend(dir: &Path, gate: Arc<Gate>) -> Arc<Backend> {
    let opts = StartOptions {
        paths: Paths { data_dir: dir.join("pc"), bin_dir: dir.join("pc").join("Bin"), default_library: dir.join("library"), key_user: "test".into() },
        bind_env: Some("127.0.0.1".into()),
        app_version: "0.3.0".into(),
        device_name: "PC".into(),
        library: LibraryOptions::default(),
        mdns: false,
        check_firewall: false,
    };
    block_on(Backend::start(opts, &Key, gate)).expect("backend starts")
}

fn check(app: &tauri::App<MockRuntime>, up: &Updates, o: &Overrides) {
    block_on(up.run_check(app.handle(), o, Why::Daily));
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A port that was just free and has no listener: the connection is refused.
fn nothing_listening() -> Overrides {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    Overrides { url: Some(format!("http://127.0.0.1:{port}/latest.json")), pubkey: None }
}

#[test]
fn a_newer_signed_release_is_downloaded_and_verified() {
    let s = release("0.4.0", PAYLOAD.to_vec());
    match run(&app("0.3.0", None), &ov(&s)) {
        Ok(Checked::Ready(p)) => assert_eq!(p.version, "0.4.0"),
        other => panic!("expected a verified update, got {other:?}"),
    }
    assert_eq!(s.hits(), ["/latest.json", INSTALLER_PATH]);
}

/// Minisign signs the file's bytes. The name in the signature's trusted comment (`payload.bin`) is only text, so
/// the installer can be renamed after signing (the release workflow renames it) without breaking the signature.
#[test]
fn renaming_the_installer_after_signing_does_not_break_the_signature() {
    let sig = String::from_utf8(base64_decode(SIGNATURE)).unwrap();
    assert!(sig.contains("file:payload.bin"), "the signed comment names another file than the one published");
    assert!(!INSTALLER_PATH.contains("payload.bin"));
    let s = release("0.4.0", PAYLOAD.to_vec());
    assert!(matches!(run(&app("0.3.0", None), &ov(&s)), Ok(Checked::Ready(_))));
}

fn base64_decode(s: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| *c != b'=') {
        acc = (acc << 6) | ALPHABET.iter().position(|a| *a == c).expect("base64") as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[test]
fn the_same_or_an_older_version_is_never_downloaded() {
    for offered in ["0.3.0", "0.2.9", "0.1.0"] {
        let s = release(offered, PAYLOAD.to_vec());
        let r = run(&app("0.3.0", None), &ov(&s));
        assert!(matches!(r, Ok(Checked::NoUpdate)), "offered {offered}: {r:?}");
        assert_eq!(s.hits(), ["/latest.json"], "offered {offered}: the installer was requested");
    }
}

#[test]
fn a_changed_download_is_rejected() {
    let mut bad = PAYLOAD.to_vec();
    bad[0] ^= 1;
    let s = release("0.4.0", bad);
    let e = run(&app("0.3.0", None), &ov(&s)).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Download, kind: Failure::Rejected });
}

#[test]
fn a_signature_from_another_key_is_rejected() {
    let s = release("0.4.0", PAYLOAD.to_vec());
    let o = Overrides { pubkey: Some(OTHER_PUBKEY.into()), ..ov(&s) };
    let e = run(&app("0.3.0", None), &o).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Download, kind: Failure::Rejected });
}

/// The manifest is not signed: it must not be able to pair a newer version number with an older signed file.
#[test]
fn a_manifest_that_announces_another_version_than_the_signed_one_is_rejected() {
    let s = release("0.5.0", PAYLOAD.to_vec());
    let e = run(&app("0.3.0", None), &ov(&s)).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Download, kind: Failure::Rejected });
}

#[test]
fn a_404_for_the_manifest_means_nothing_is_published_yet() {
    let s = serve(|_| Routes::new());
    let e = run(&app("0.3.0", None), &ov(&s)).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Check, kind: Failure::NoRelease });
    assert_eq!(s.hits(), ["/latest.json"], "one request, no retry loop");
}

#[test]
fn a_download_that_fails_is_a_server_failure() {
    let s = serve(|port| {
        let mut r = Routes::new();
        r.insert("/latest.json".into(), (200, manifest("0.4.0", port)));
        r.insert(INSTALLER_PATH.into(), (500, b"oops".to_vec()));
        r
    });
    let e = run(&app("0.3.0", None), &ov(&s)).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Download, kind: Failure::Server });
}

#[test]
fn nothing_listening_is_offline() {
    let e = run(&app("0.3.0", None), &nothing_listening()).unwrap_err();
    assert_eq!(e, Failed { stage: Stage::Check, kind: Failure::Offline });
}

#[test]
fn a_malformed_manifest_is_a_failure_not_an_update() {
    let s = serve(|_| {
        let mut r = Routes::new();
        r.insert("/latest.json".into(), (200, b"{\"version\": \"not a version\"}".to_vec()));
        r
    });
    assert!(run(&app("0.3.0", None), &ov(&s)).is_err());
}

#[test]
fn only_a_version_other_than_the_waiting_one_is_downloaded() {
    let s = release("0.4.0", PAYLOAD.to_vec());
    let a = app("0.3.0", None);
    let r = block_on(fetch(a.handle(), &ov(&s), Some("0.4.0")));
    assert!(matches!(r, Ok(Checked::Waiting)), "{r:?}");
    assert_eq!(s.hits(), ["/latest.json"]);
    let r = block_on(fetch(a.handle(), &ov(&s), Some("0.3.5")));
    assert!(matches!(&r, Ok(Checked::Ready(p)) if p.version == "0.4.0"), "{r:?}");
}

/// Later checks keep a waiting update, whatever goes wrong, until the server says that nothing newer is published.
#[test]
fn a_waiting_update_stays_through_failed_checks_and_goes_when_it_is_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let be = backend(dir.path(), Arc::default());
    let up = Updates::new(be.clone(), "0.3.0");
    let a = app("0.3.0", None);
    let told = Arc::new(Mutex::new(Vec::new()));
    let t = told.clone();
    a.listen_any(ev::UPDATE_READY, move |e| t.lock().unwrap().push(e.payload().to_string()));
    let waiting = Some(UpdateReady { version: "0.4.0".into() });
    let found = || be.core.get_value(FOUND_KEY).unwrap().unwrap_or_default();

    let s = release("0.4.0", PAYLOAD.to_vec());
    check(&a, &up, &ov(&s));
    check(&a, &up, &ov(&s));
    assert_eq!(up.ready(), waiting);
    assert_eq!(s.hits(), ["/latest.json", INSTALLER_PATH, "/latest.json"], "downloaded once");
    let due = Inputs { warmup_over: true, last_check: None, ..up.inputs(true, true) };
    assert_eq!(decide(&due), Decision::Check(Why::Daily), "a waiting update does not stop the daily check");

    check(&a, &up, &ov(&serve(|_| Routes::new())));
    assert!(!up.inputs(true, true).offline);
    check(&a, &up, &nothing_listening());
    assert!(up.inputs(true, true).offline, "the next check comes in an hour");
    assert_eq!((up.ready(), found().as_str()), (waiting, "0.4.0"), "a failed check says nothing about the update");

    check(&a, &up, &ov(&release("0.3.0", PAYLOAD.to_vec())));
    assert!(!up.inputs(true, true).offline);
    assert_eq!((up.ready(), found().as_str()), (None, ""));
    assert_eq!(*told.lock().unwrap(), [r#"{"version":"0.4.0"}"#, "null"], "the banner came once and went");
    block_on(be.shutdown());
}

/// The payload is no installer, so the plugin refuses it before it would run its before-exit hook.
#[test]
fn an_install_refuses_during_a_copy_and_stops_sync_before_the_plugin_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Gate::default());
    let be = backend(dir.path(), gate.clone());
    let up = Arc::new(Updates::new(be.clone(), "0.3.0"));
    let a = app("0.3.0", None);
    check(&a, &up, &ov(&release("0.4.0", PAYLOAD.to_vec())));
    let go = || install(a.handle(), &up);
    let copying = Err(CmdError::new("update", "COPY RUNNING - install when it is finished"));
    let not_started = Err(CmdError::new("update", "UPDATE NOT INSTALLED - the installer did not start"));

    // A drop that is being copied, then a library move.
    let file = dir.path().join("a.txt");
    std::fs::write(&file, b"a").unwrap();
    let held = gate.0.lock().unwrap();
    let b = be.clone();
    let copy = thread::spawn(move || b.drop_files(NativeDrop::from_native(&[file]), None));
    until("the copy runs", || be.hold_copies().is_none());
    assert_eq!(go(), copying);
    drop(held);
    assert_eq!(copy.join().unwrap().copied, ["a.txt"]);
    be.place.set_switching(true);
    assert_eq!(go(), copying);
    be.place.set_switching(false);

    // Sync comes back on the port saved meanwhile: it was stopped before the plugin was called, and started again.
    let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    be.core.save_settings(&Settings { udp_port: port, ..be.settings().unwrap() }).unwrap();
    assert_eq!(go(), not_started);
    let info = be.app_info();
    assert_eq!((info.bind, info.network_error), (format!("127.0.0.1:{port}"), None));

    // An install that still waits for the library thread (it has news to tell: its folder is gone) keeps its update,
    // and a second click changes nothing.
    let held = gate.0.lock().unwrap();
    std::fs::rename(dir.path().join("library"), dir.path().join("away")).unwrap();
    be.library_rescan();
    let (h, u) = (a.handle().clone(), up.clone());
    let first = thread::spawn(move || install(&h, &u));
    until("the install runs", || be.hold_copies().is_none());
    until("a second click is ignored", || go() == Ok(true));
    let none = release("0.3.0", PAYLOAD.to_vec());
    check(&a, &up, &ov(&none));
    assert!(up.ready().is_some(), "not taken away from a running install");
    // Files dropped now would be lost when the installer ends the app: the drop is answered at once, not left waiting.
    let (b, file) = (be.clone(), dir.path().join("a.txt"));
    let late = thread::spawn(move || b.drop_files(NativeDrop::from_native(&[file]), None));
    until("the late drop is answered", || late.is_finished());
    let late = late.join().unwrap();
    assert_eq!((late.copied.len(), late.failed.len()), (0, 1));
    assert!(late.failed[0].reason.starts_with("NOT COPIED"), "{late:?}");
    drop(held);
    assert_eq!(first.join().unwrap(), not_started);
    check(&a, &up, &ov(&none));
    assert_eq!(up.ready(), None);
    assert_eq!(go(), Err(CmdError::new("update", "NO UPDATE READY")));
    block_on(be.shutdown());
}

#[test]
fn nothing_is_copied_or_moved_once_an_install_has_begun() {
    let dir = tempfile::tempdir().unwrap();
    let be = backend(dir.path(), Arc::new(Gate::default()));
    let (file, new) = (dir.path().join("a.txt"), dir.path().join("new library"));
    std::fs::write(&file, b"a").unwrap();
    let to = new.to_str().unwrap();

    let held = be.hold_copies().unwrap();
    for refused in [be.library_choose(to, false), be.library_locate(to)] {
        assert_eq!(refused.unwrap_err().kind, "busy");
    }
    assert!(!new.exists());
    // A drop that was let in just before sync stops is answered, not left waiting for a process that ends.
    let b = be.clone();
    let late = thread::spawn(move || b.drop_files(NativeDrop::from_native(&[file]), None));
    thread::sleep(Duration::from_millis(200));
    assert!(!late.is_finished(), "it waits its turn");
    block_on(be.quiesce());
    until("the waiting drop is answered", || late.is_finished());
    assert!(late.join().unwrap().failed[0].reason.starts_with("NOT COPIED"));

    // The installer did not start: the library can move again.
    drop(held);
    block_on(be.resume());
    be.library_choose(to, false).unwrap();
    assert!(new.exists());
    block_on(be.shutdown());
}

/// Real HTTPS to GitHub, endpoint from the plugin config (no override). Until a release carries `latest.json` the
/// answer is a 404, which is "no update information", not a failure. Run on a normal PC and behind a company proxy
/// that re-signs HTTPS: the Windows certificate store decides, not a bundled list of roots.
#[test]
#[ignore = "needs the internet"]
fn the_real_endpoint_answers() {
    let endpoint = "https://github.com/Page011/LocalTugboat/releases/latest/download/latest.json";
    let r = run(&app("0.0.1", Some(endpoint)), &Overrides::default());
    println!("real endpoint: {r:?}");
    match r {
        Err(Failed { kind: Failure::NoRelease, .. }) | Ok(_) => {}
        Err(e) => panic!("the real endpoint did not answer cleanly: {e}"),
    }
}
