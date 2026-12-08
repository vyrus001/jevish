#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tungstenite::Message;

const TEST_IO_TIMEOUT: Duration = Duration::from_secs(5);

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn shared_browser_cli_exposes_owned_tab_operations() {
    let output = cli(&["browser", "--help"]);
    assert!(
        output.status.success(),
        "owned-tab browser commands must be available: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["serve", "create", "list", "adapter", "close", "stop"] {
        assert!(help.contains(command), "missing browser command: {command}");
    }
}

#[test]
fn shared_browser_can_read_chrome_metadata_without_a_private_url_argument() {
    let output = cli(&["browser", "serve", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--endpoint-file"), "{help}");
}

#[test]
fn shared_browser_server_requires_explicit_capacity_and_exit_policy() {
    let output = cli(&[
        "browser",
        "serve",
        "--endpoint",
        "ws://127.0.0.1:1/devtools/browser/fixture",
        "--socket",
        "/unused/browser.sock",
    ]);
    assert!(!output.status.success());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("--max-tabs"), "{diagnostic}");
    assert!(diagnostic.contains("--on-exit"), "{diagnostic}");
}

struct SnapshotGate {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

#[derive(Default)]
struct WireState {
    creates: AtomicUsize,
    effects: AtomicUsize,
    closes: AtomicUsize,
    reject_create: AtomicBool,
    close_after_navigation: AtomicBool,
    snapshot_gate: Mutex<Option<Arc<SnapshotGate>>>,
    handshake_gate: Mutex<Option<Arc<SnapshotGate>>>,
    create_reply_gate: Mutex<Option<Arc<SnapshotGate>>>,
}

struct FakeChrome {
    address: std::net::SocketAddr,
    state: Arc<WireState>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
}

impl FakeChrome {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let state = Arc::new(WireState::default());
        let shared = state.clone();
        let accept = thread::spawn(move || {
            let mut connections = Vec::new();
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let stream = stream.unwrap();
                let state = shared.clone();
                connections.push(thread::spawn(move || fake_connection(stream, state)));
            }
            for connection in connections {
                connection.join().unwrap();
            }
        });
        Self {
            address,
            state,
            stop,
            accept: Some(accept),
        }
    }

    fn endpoint(&self) -> String {
        format!("ws://{}/devtools/browser/fixture", self.address)
    }
}

impl Drop for FakeChrome {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        self.accept.take().unwrap().join().unwrap();
    }
}

fn fake_connection(stream: TcpStream, state: Arc<WireState>) {
    stream.set_read_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
    let gate = state.handshake_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        gate.release
            .lock()
            .unwrap()
            .recv_timeout(TEST_IO_TIMEOUT)
            .unwrap();
    }
    let Ok(mut socket) = tungstenite::accept(stream) else {
        return;
    };
    let mut target = String::new();
    while let Ok(message) = socket.read() {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        let method = request["method"].as_str().unwrap();
        let mut response = json!({"id": request["id"], "result": {}});
        if let Some(session) = request.get("sessionId") {
            response["sessionId"] = session.clone();
        }
        match method {
            "Target.createTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["url"], "about:blank");
                assert_eq!(request["params"]["background"], true);
                let number = state.creates.fetch_add(1, Ordering::SeqCst);
                if state.reject_create.load(Ordering::SeqCst) {
                    response = json!({"id": request["id"], "error": {"code": -1, "message": "fixture rejection"}});
                } else {
                    target = format!("target-{number}");
                    response["result"] = json!({"targetId": target});
                }
                let gate = state.create_reply_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.entered.send(()).unwrap();
                    gate.release.lock().unwrap().recv().unwrap();
                }
            }
            "Target.attachToTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["targetId"], target);
                assert_eq!(request["params"]["flatten"], true);
                response["result"] = json!({"sessionId": format!("session-{target}")});
            }
            "Target.closeTarget" => {
                assert!(request.get("sessionId").is_none());
                assert_eq!(request["params"]["targetId"], target);
                state.closes.fetch_add(1, Ordering::SeqCst);
                response["result"] = json!({"success": true});
            }
            _ => {
                assert_eq!(
                    request["sessionId"],
                    format!("session-{target}"),
                    "wrong scope for {method}"
                );
                match method {
                    "Page.getFrameTree" => {
                        response["result"] = json!({"frameTree": {"frame": {"id": target, "loaderId": "revision-1", "url": "about:blank"}}})
                    }
                    "Runtime.evaluate" => {
                        response["result"] = json!({"result": {"value": "Fixture"}})
                    }
                    "Accessibility.getFullAXTree" => {
                        let gate = state.snapshot_gate.lock().unwrap().clone();
                        if let Some(gate) = gate {
                            gate.entered.send(()).unwrap();
                            gate.release
                                .lock()
                                .unwrap()
                                .recv_timeout(TEST_IO_TIMEOUT)
                                .unwrap();
                        }
                        response["result"] = json!({"nodes": []});
                    }
                    "Input.dispatchKeyEvent" | "Page.navigate" => {
                        state.effects.fetch_add(1, Ordering::SeqCst);
                        if method == "Page.navigate"
                            && state.close_after_navigation.load(Ordering::SeqCst)
                        {
                            let _ = socket.close(None);
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
        if socket
            .send(Message::Text(response.to_string().into()))
            .is_err()
        {
            break;
        }
    }
}

struct Broker {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Broker {
    fn start(chrome: &FakeChrome, capacity: usize, on_exit: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("browser.sock");
        let mut child = Command::new(env!("CARGO_BIN_EXE_jevish"))
            .args([
                "browser",
                "serve",
                "--endpoint",
                &chrome.endpoint(),
                "--socket",
            ])
            .arg(&socket)
            .args(["--max-tabs", &capacity.to_string(), "--on-exit", on_exit])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        let n = BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        if n == 0 {
            let output = child.wait_with_output().unwrap();
            panic!(
                "shared browser server did not start: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            serde_json::from_str::<Value>(&ready).unwrap()["kind"],
            "ready"
        );
        Self {
            child,
            socket,
            _dir: dir,
        }
    }

    fn command(&self, command: &str, owner: &str, tab: Option<&str>) -> std::process::Output {
        let mut args = vec![
            "browser",
            command,
            "--socket",
            self.socket.to_str().unwrap(),
            "--owner",
            owner,
        ];
        if let Some(tab) = tab {
            args.extend(["--tab-id", tab]);
        }
        cli(&args)
    }

    fn create(&self, owner: &str) -> String {
        let output = self.command("create", owner, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["tab_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn adapter(&self, owner: &str, tab: &str, request: Value) -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_jevish"))
            .args([
                "browser",
                "adapter",
                "--socket",
                self.socket.to_str().unwrap(),
                "--owner",
                owner,
                "--tab-id",
                tab,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn shared_browser_owner_capacity_and_foreign_plan_guards_prevent_effects() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 2, "keep");
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let denied = broker.command("create", "slack", None);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("TAB_LIMIT"));
    assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 2);
    let foreign = broker.adapter("microsoft", &a, json!({"kind": "snapshot"}));
    assert_eq!(foreign["kind"], "error");
    assert_eq!(foreign["data"]["code"], "OWNER_MISMATCH");
    let snapshot = broker.adapter("google", &a, json!({"kind": "snapshot"}));
    assert_eq!(snapshot["kind"], "snapshot");
    let plan = json!({"contract":"jevish.browser/v1", "snapshot_id":snapshot["data"]["snapshot_id"], "document":snapshot["data"]["document"], "operation":"press", "target":null, "value":"Enter", "confidence":1.0, "margin":1.0});
    let rejected = broker.adapter("microsoft", &b, json!({"kind":"execute", "plan":plan}));
    assert_eq!(rejected["kind"], "error");
    assert_eq!(rejected["data"]["code"], "STALE_DOCUMENT");
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 0);
    assert!(
        !broker
            .command("close", "microsoft", Some(&a))
            .status
            .success()
    );
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
    assert!(broker.command("close", "google", Some(&a)).status.success());
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        broker.adapter("google", &a, json!({"kind":"snapshot"}))["data"]["code"],
        "UNKNOWN_TAB"
    );
    assert!(broker.command("create", "slack", None).status.success());
}

#[test]
fn shared_browser_independent_tabs_overlap_without_a_global_operation_lock() {
    let chrome = FakeChrome::new();
    let broker = Arc::new(Broker::start(&chrome, 2, "keep"));
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let (entered, arrivals) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *chrome.state.snapshot_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
        entered,
        release: Mutex::new(released),
    }));
    let first = broker.clone();
    let first = thread::spawn(move || first.adapter("google", &a, json!({"kind":"snapshot"})));
    let second = broker.clone();
    let second = thread::spawn(move || second.adapter("microsoft", &b, json!({"kind":"snapshot"})));
    let first_arrived = arrivals.recv_timeout(TEST_IO_TIMEOUT);
    let second_arrived = arrivals.recv_timeout(TEST_IO_TIMEOUT);
    release.send(()).unwrap();
    release.send(()).unwrap();
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    assert!(
        first_arrived.is_ok() && second_arrived.is_ok(),
        "both tabs must reach the barrier before either receives a response"
    );
    assert_eq!(first["kind"], "snapshot");
    assert_eq!(second["kind"], "snapshot");
    assert_ne!(
        first["data"]["document"]["context_id"],
        second["data"]["document"]["context_id"]
    );
}

#[test]
fn shared_browser_uncertain_creation_keeps_capacity_and_is_not_replayed() {
    let chrome = FakeChrome::new();
    chrome.state.reject_create.store(true, Ordering::SeqCst);
    let broker = Broker::start(&chrome, 1, "keep");
    assert!(!broker.command("create", "google", None).status.success());
    assert!(!broker.command("create", "google", None).status.success());
    assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 1);
    let list = broker.command("list", "google", None);
    assert!(list.status.success());
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list[0]["status"], "uncertain");
}

#[test]
fn shared_browser_server_refuses_a_non_private_socket_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = dir.path().join("browser.sock");
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args([
            "browser",
            "serve",
            "--endpoint",
            "ws://127.0.0.1:1",
            "--socket",
        ])
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("PRIVATE_SOCKET_DIRECTORY"));
    assert!(!socket.exists());
}

fn stop(broker: &mut Broker) {
    let output = cli(&[
        "browser",
        "stop",
        "--socket",
        broker.socket.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(broker.child.wait().unwrap().success());
}

#[test]
fn shared_browser_stop_settles_active_requests_before_explicit_close_policy() {
    let chrome = FakeChrome::new();
    let broker = Arc::new(Broker::start(&chrome, 2, "close"));
    let tab = broker.create("google");
    let (entered, arrival) = mpsc::channel();
    let (release, released) = mpsc::channel();
    *chrome.state.snapshot_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
        entered,
        release: Mutex::new(released),
    }));
    let worker = broker.clone();
    let task = thread::spawn(move || worker.adapter("google", &tab, json!({"kind":"snapshot"})));
    arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
    let stopping = cli(&[
        "browser",
        "stop",
        "--socket",
        broker.socket.to_str().unwrap(),
    ]);
    assert!(stopping.status.success());
    assert_eq!(
        chrome.state.closes.load(Ordering::SeqCst),
        0,
        "an active request still owns the tab"
    );
    release.send(()).unwrap();
    assert_eq!(task.join().unwrap()["kind"], "snapshot");
    let mut broker = Arc::try_unwrap(broker).ok().unwrap();
    assert!(broker.child.wait().unwrap().success());
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 1);
    assert!(!broker.socket.exists());
}

#[test]
fn shared_browser_keep_policy_and_new_run_handles_do_not_retarget_old_requests() {
    let chrome = FakeChrome::new();
    let mut first = Broker::start(&chrome, 1, "keep");
    let old = first.create("google");
    stop(&mut first);
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
    assert!(!first.socket.exists());
    let mut next = Broker::start(&chrome, 1, "keep");
    let current = next.create("google");
    assert_ne!(old, current);
    let rejected = next.adapter("google", &old, json!({"kind":"snapshot"}));
    assert_eq!(rejected["data"]["code"], "UNKNOWN_TAB");
    assert_eq!(
        next.adapter("google", &current, json!({"kind":"snapshot"}))["kind"],
        "snapshot"
    );
    stop(&mut next);
    assert_eq!(chrome.state.closes.load(Ordering::SeqCst), 0);
}

#[test]
fn shared_browser_rejects_malformed_requests_and_bad_contract_before_effects() {
    use std::os::unix::net::UnixStream;
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 1, "keep");
    assert_eq!(
        std::fs::metadata(&broker.socket)
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    let mut stream = UnixStream::connect(&broker.socket).unwrap();
    stream.set_read_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
    stream
        .write_all(b"{\"command\":\"stop\",\"unexpected\":true}\n")
        .unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["kind"], "error", "{response}");
    assert_eq!(response["data"]["code"], "INVALID_REQUEST");
    let tab = broker.create("google");
    let invalid = json!({"kind":"execute","plan":{"contract":"other/v9","snapshot_id":"old","document":{"url":"about:blank","title":"Fixture","context_id":"target-0","revision":"revision-1"},"operation":"press","target":null,"value":"Enter","confidence":1.0,"margin":1.0}});
    assert_eq!(
        broker.adapter("google", &tab, invalid)["data"]["code"],
        "INVALID_PLAN"
    );
    assert_eq!(chrome.state.effects.load(Ordering::SeqCst), 0);
    assert_eq!(
        broker.adapter("google", &tab, json!({"kind":"snapshot"}))["kind"],
        "snapshot"
    );
}

#[test]
fn shared_browser_existing_socket_path_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("browser.sock");
    std::fs::write(&socket, "unrelated existing file").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args([
            "browser",
            "serve",
            "--endpoint",
            "ws://127.0.0.1:1",
            "--socket",
        ])
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        std::fs::read_to_string(socket).unwrap(),
        "unrelated existing file"
    );
}

#[test]
fn shared_browser_invalid_metadata_does_not_echo_file_contents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = dir.path().join("DevToolsActivePort");
    let socket = dir.path().join("browser.sock");
    std::fs::write(&file, "not-a-port\nprivate-test-marker\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jevish"))
        .args(["browser", "serve", "--endpoint-file"])
        .arg(file)
        .arg("--socket")
        .arg(&socket)
        .args(["--max-tabs", "1", "--on-exit", "keep"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("INVALID_CHROME_METADATA"));
    assert!(!diagnostic.contains("private-test-marker"));
    assert!(!socket.exists());
}

#[test]
fn shared_browser_indeterminate_navigation_quarantines_only_its_handle() {
    let chrome = FakeChrome::new();
    let broker = Broker::start(&chrome, 2, "keep");
    let a = broker.create("google");
    let b = broker.create("microsoft");
    let first = broker.adapter("google", &a, json!({"kind":"snapshot"}));
    let plan = json!({"contract":"jevish.browser/v1","snapshot_id":first["data"]["snapshot_id"],"document":first["data"]["document"],"operation":"open","target":null,"value":"https://example.test/","confidence":1.0,"margin":1.0});
    chrome
        .state
        .close_after_navigation
        .store(true, Ordering::SeqCst);
    let outcome = broker.adapter("google", &a, json!({"kind":"execute","plan":plan.clone()}));
    assert_eq!(outcome["kind"], "executed");
    assert_eq!(outcome["data"]["status"], "navigation_indeterminate");
    let listed = broker.command("list", "google", None);
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        listed[0]["status"], "uncertain",
        "an unconfirmed navigation must not leave a ready handle"
    );
    let rejected = broker.adapter("google", &a, json!({"kind":"execute","plan":plan}));
    assert_eq!(rejected["data"]["code"], "TAB_UNCERTAIN");
    assert_eq!(
        chrome.state.effects.load(Ordering::SeqCst),
        1,
        "uncertain navigation cannot dispatch again"
    );
    let other = broker.adapter("microsoft", &b, json!({"kind":"snapshot"}));
    assert_eq!(
        other["kind"], "snapshot",
        "an independent tab must remain usable"
    );
}

#[test]
fn shared_browser_stop_fences_creation_waiting_in_the_handshake() {
    for policy in ["keep", "close"] {
        let chrome = FakeChrome::new();
        let broker = Arc::new(Broker::start(&chrome, 2, policy));
        let (entered, arrival) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *chrome.state.handshake_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
            entered,
            release: Mutex::new(released),
        }));
        let worker = broker.clone();
        let create = thread::spawn(move || worker.command("create", "google", None));
        arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
        let output = cli(&[
            "browser",
            "stop",
            "--socket",
            broker.socket.to_str().unwrap(),
        ]);
        assert!(output.status.success());
        release.send(()).unwrap();
        let created = create.join().unwrap();
        let mut broker = Arc::try_unwrap(broker).ok().unwrap();
        let status = broker.child.wait().unwrap();
        assert_eq!(
            chrome.state.creates.load(Ordering::SeqCst),
            0,
            "a not-yet-launched reservation cannot create after stop"
        );
        assert!(!created.status.success());
        assert!(String::from_utf8_lossy(&created.stderr).contains("SERVER_STOPPING"));
        assert!(status.success(), "no browser target existed to clean up");
    }
}

#[test]
fn shared_browser_stop_does_not_wait_for_an_already_dispatched_create_reply() {
    for policy in ["keep", "close"] {
        let chrome = FakeChrome::new();
        let broker = Arc::new(Broker::start(&chrome, 2, policy));
        let (entered, arrival) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *chrome.state.create_reply_gate.lock().unwrap() = Some(Arc::new(SnapshotGate {
            entered,
            release: Mutex::new(released),
        }));
        let worker = broker.clone();
        let create = thread::spawn(move || worker.command("create", "google", None));
        arrival.recv_timeout(TEST_IO_TIMEOUT).unwrap();
        assert_eq!(chrome.state.creates.load(Ordering::SeqCst), 1);
        let (acknowledged, acknowledgment) = mpsc::channel();
        let worker = broker.clone();
        let stopping = thread::spawn(move || {
            let output = cli(&[
                "browser",
                "stop",
                "--socket",
                worker.socket.to_str().unwrap(),
            ]);
            acknowledged.send(output.status.success()).unwrap();
        });
        let before_reply = acknowledgment.recv_timeout(TEST_IO_TIMEOUT);
        release.send(()).unwrap();
        let output = create.join().unwrap();
        stopping.join().unwrap();
        let mut broker = Arc::try_unwrap(broker).ok().unwrap();
        let status = broker.child.wait().unwrap();
        assert_eq!(
            before_reply.ok(),
            Some(true),
            "admission must not be held across the create response wait"
        );
        assert!(
            output.status.success(),
            "already-launched creation may settle"
        );
        assert!(status.success());
        assert_eq!(
            chrome.state.closes.load(Ordering::SeqCst),
            usize::from(policy == "close")
        );
    }
}
