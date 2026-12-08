//! Persistent, owner-scoped tabs in an existing Chrome browser.
//!
//! A private Unix socket connects short-lived process adapters to persistent CDP
//! sessions. Each tab has its own connection and mutex: operations on different
//! tabs can overlap, while an owner cannot accidentally address another tab.

use crate::backend::{BrowserBackend, cdp::CdpBackend};
use crate::contracts::{AdapterRequest, AdapterResponse, CONTRACT_VERSION};
use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

const MAX_TABS: usize = 32;
const MAX_OWNER_BYTES: usize = 128;
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const SOCKET_INPUT_TIMEOUT: Duration = Duration::from_secs(30);
const SOCKET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(180);

type Tab = Arc<Mutex<Option<CdpBackend>>>;

#[derive(Clone, Copy, ValueEnum)]
pub enum ExitPolicy {
    Keep,
    Close,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Create {
        owner: String,
    },
    List {
        owner: String,
    },
    Adapter {
        owner: String,
        tab_id: String,
        request: AdapterRequest,
    },
    Close {
        owner: String,
        tab_id: String,
    },
    Stop {},
}

#[derive(Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    pub status: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Response {
    Created { tab_id: String },
    Tabs(Vec<TabInfo>),
    Adapter(AdapterResponse),
    Closed,
    Stopping,
    Error { code: String, message: String },
}

#[derive(Clone, Copy)]
struct Failure {
    code: &'static str,
    message: &'static str,
}

impl Failure {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
    fn response(self) -> Response {
        Response::Error {
            code: self.code.into(),
            message: self.message.into(),
        }
    }
    fn adapter(self) -> AdapterResponse {
        AdapterResponse::Error {
            code: self.code.into(),
            message: self.message.into(),
        }
    }
}

fn internal() -> Failure {
    Failure::new("BROKER_UNAVAILABLE", "Browser broker state is unavailable.")
}
fn unknown_tab() -> Failure {
    Failure::new("UNKNOWN_TAB", "This broker does not own that tab handle.")
}
fn uncertain() -> Failure {
    Failure::new(
        "TAB_UNCERTAIN",
        "The tab is unavailable; do not replay its last action automatically.",
    )
}

struct Slot {
    owner: String,
    tab: Option<Tab>,
}

struct Registry {
    epoch: u128,
    next_tab: u64,
    slots: BTreeMap<String, Slot>,
}

struct Broker {
    endpoint: String,
    capacity: usize,
    running: AtomicBool,
    admission: Mutex<()>,
    registry: Mutex<Registry>,
}

impl Broker {
    fn new(endpoint: String, capacity: usize) -> Result<Self> {
        if !(1..=MAX_TABS).contains(&capacity) {
            bail!("TAB_LIMIT: max-tabs must be between 1 and {MAX_TABS}")
        }
        let url = url::Url::parse(&endpoint).context("invalid browser endpoint")?;
        if !matches!(url.scheme(), "ws" | "wss") {
            bail!("INVALID_ENDPOINT: a browser WebSocket endpoint is required")
        }
        Ok(Self {
            endpoint,
            capacity,
            running: AtomicBool::new(true),
            admission: Mutex::new(()),
            registry: Mutex::new(Registry {
                epoch: rand::random(),
                next_tab: 1,
                slots: BTreeMap::new(),
            }),
        })
    }

    fn admit(&self) -> std::result::Result<std::sync::MutexGuard<'_, ()>, Failure> {
        let guard = self.admission.lock().map_err(|_| internal())?;
        if !self.running.load(Ordering::SeqCst) {
            return Err(stopping());
        }
        Ok(guard)
    }

    fn reserve(&self, owner: String) -> std::result::Result<String, Failure> {
        validate_owner(&owner)?;
        let _admission = self.admit()?;
        let mut registry = self.registry.lock().map_err(|_| internal())?;
        if registry.slots.len() >= self.capacity {
            return Err(Failure::new(
                "TAB_LIMIT",
                "Tab capacity includes pending and uncertain creations.",
            ));
        }
        let id = format!("{:032x}:{}", registry.epoch, registry.next_tab);
        registry.next_tab = registry.next_tab.checked_add(1).ok_or_else(internal)?;
        // Reserve before any browser effect. A failed/uncertain create must not
        // free capacity and permit an unbounded sequence of orphaned tabs.
        registry.slots.insert(id.clone(), Slot { owner, tab: None });
        Ok(id)
    }

    fn create(&self, owner: String) -> std::result::Result<Response, Failure> {
        let id = self.reserve(owner)?;
        let mut launched = false;
        let opened = CdpBackend::open_tab(&self.endpoint, || {
            let permit = self
                .admit()
                .map_err(|failure| anyhow::anyhow!("{}: {}", failure.code, failure.message))?;
            launched = true;
            Ok(permit)
        });
        let tab = match opened {
            Ok(tab) => tab,
            Err(_) if !launched => {
                // A handshake/admission failure precedes the first create send.
                // Unlike a lost create reply, this is evidence of no tab effect.
                self.registry
                    .lock()
                    .map_err(|_| internal())?
                    .slots
                    .remove(&id);
                return Err(if self.running.load(Ordering::SeqCst) {
                    Failure::new(
                        "CREATE_NOT_STARTED",
                        "The connection failed before tab creation was dispatched.",
                    )
                } else {
                    stopping()
                });
            }
            Err(_) => {
                return Err(Failure::new(
                    "CREATE_UNCERTAIN",
                    "Creation did not confirm; capacity remains reserved. Do not retry automatically.",
                ));
            }
        };
        let mut registry = self.registry.lock().map_err(|_| internal())?;
        registry.slots.get_mut(&id).ok_or_else(internal)?.tab =
            Some(Arc::new(Mutex::new(Some(tab))));
        Ok(Response::Created { tab_id: id })
    }

    fn tab(&self, owner: &str, id: &str) -> std::result::Result<Tab, Failure> {
        validate_owner(owner)?;
        let registry = self.registry.lock().map_err(|_| internal())?;
        let slot = registry.slots.get(id).ok_or_else(unknown_tab)?;
        if slot.owner != owner {
            return Err(Failure::new(
                "OWNER_MISMATCH",
                "The requested owner does not own this tab.",
            ));
        }
        slot.tab.clone().ok_or_else(uncertain)
    }

    fn list(&self, owner: &str) -> std::result::Result<Response, Failure> {
        validate_owner(owner)?;
        let registry = self.registry.lock().map_err(|_| internal())?;
        let tabs = registry
            .slots
            .iter()
            .filter(|(_, slot)| slot.owner == owner)
            .map(|(id, slot)| {
                // Never wait on a tab while holding the registry: close takes these
                // locks in the opposite order, and unrelated tabs must keep moving.
                let status = match &slot.tab {
                    None => "uncertain",
                    Some(tab) => match tab.try_lock() {
                        Ok(guard) if guard.is_some() => "ready",
                        Ok(_) => "uncertain",
                        Err(std::sync::TryLockError::WouldBlock) => "busy",
                        Err(_) => "uncertain",
                    },
                };
                TabInfo {
                    tab_id: id.clone(),
                    status: status.into(),
                }
            })
            .collect();
        Ok(Response::Tabs(tabs))
    }

    fn adapter(&self, owner: &str, id: &str, request: AdapterRequest) -> AdapterResponse {
        match self.adapter_result(owner, id, request) {
            Ok(response) => response,
            Err(failure) => failure.adapter(),
        }
    }

    fn operate<T>(
        &self,
        tab: &Tab,
        effect: impl FnOnce(&mut Option<CdpBackend>) -> std::result::Result<T, Failure>,
    ) -> std::result::Result<T, Failure> {
        let mut guard = tab.lock().map_err(|_| internal())?;
        // A request can pass handle-level admission, then wait behind another
        // operation while stop closes admission. Admit it under the tab lock,
        // synchronized with stop, then let already-started work settle.
        drop(self.admit()?);
        effect(&mut guard)
    }

    fn adapter_result(
        &self,
        owner: &str,
        id: &str,
        request: AdapterRequest,
    ) -> std::result::Result<AdapterResponse, Failure> {
        let tab = self.tab(owner, id)?;
        self.operate(&tab, |guard| {
            let backend = guard.as_mut().ok_or_else(uncertain)?;
            let result = match request {
                AdapterRequest::Snapshot => backend.snapshot().map(AdapterResponse::Snapshot),
                AdapterRequest::Execute { plan } => {
                    if plan.contract != CONTRACT_VERSION {
                        return Err(Failure::new(
                            "INVALID_PLAN",
                            "The action plan contract is not supported.",
                        ));
                    }
                    backend.execute(&plan).map(AdapterResponse::Executed)
                }
            };
            match result {
                Ok(response) => {
                    // A lost navigation reply is a valid outcome, not permission
                    // to keep sending actions on an uncertain persistent session.
                    if matches!(&response, AdapterResponse::Executed(result) if result.status == "navigation_indeterminate") {
                        *guard = None;
                    }
                    Ok(response)
                }
                Err(error) => {
                    // These rejections precede action dispatch. Every other failure
                    // quarantines this exact session rather than replaying a write.
                    let text = error.to_string();
                    let known = ["STALE_DOCUMENT", "STALE_TARGET", "FRESHNESS_DISAGREE"]
                        .into_iter()
                        .find(|code| text.starts_with(&format!("{code}:")));
                    if let Some(code) = known {
                        Err(Failure::new(
                            code,
                            "The planned document or target changed; take a new snapshot.",
                        ))
                    } else {
                        *guard = None;
                        Err(uncertain())
                    }
                }
            }
        })
    }

    fn close(&self, owner: &str, id: &str) -> std::result::Result<Response, Failure> {
        let tab = self.tab(owner, id)?;
        self.operate(&tab, |guard| {
            let backend = guard.as_mut().ok_or_else(uncertain)?;
            let closed = backend.close_tab();
            *guard = None;
            if closed.is_err() {
                return Err(uncertain());
            }
            self.registry
                .lock()
                .map_err(|_| internal())?
                .slots
                .remove(id);
            Ok(Response::Closed)
        })
    }

    fn stop(&self) -> std::result::Result<Response, Failure> {
        let _admission = self.admit()?;
        self.running.store(false, Ordering::SeqCst);
        Ok(Response::Stopping)
    }

    fn handle(&self, request: Request) -> Response {
        if !self.running.load(Ordering::SeqCst) {
            return stopping().response();
        }
        let result = match request {
            Request::Create { owner } => self.create(owner),
            Request::List { owner } => self.list(&owner),
            Request::Adapter {
                owner,
                tab_id,
                request,
            } => Ok(Response::Adapter(self.adapter(&owner, &tab_id, request))),
            Request::Close { owner, tab_id } => self.close(&owner, &tab_id),
            Request::Stop {} => self.stop(),
        };
        result.unwrap_or_else(Failure::response)
    }

    fn finish(&self, policy: ExitPolicy) -> Result<()> {
        if matches!(policy, ExitPolicy::Keep) {
            return Ok(());
        }
        let registry = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("broker state unavailable"))?;
        let mut failures = 0;
        for slot in registry.slots.values() {
            let Some(tab) = &slot.tab else {
                failures += 1;
                continue;
            };
            let mut guard = tab
                .lock()
                .map_err(|_| anyhow::anyhow!("tab state unavailable"))?;
            match guard.take() {
                Some(mut backend) => {
                    if backend.close_tab().is_err() {
                        failures += 1;
                    }
                }
                None => failures += 1,
            }
        }
        if failures != 0 {
            bail!("CLOSE_UNCONFIRMED: {failures} owned tabs could not be confirmed closed")
        }
        Ok(())
    }
}

fn stopping() -> Failure {
    Failure::new("SERVER_STOPPING", "The broker is no longer accepting work.")
}

fn validate_owner(owner: &str) -> std::result::Result<(), Failure> {
    if owner.trim().is_empty()
        || owner.len() > MAX_OWNER_BYTES
        || owner.chars().any(char::is_control)
    {
        return Err(Failure::new(
            "INVALID_OWNER",
            "A nonempty bounded owner identifier is required.",
        ));
    }
    Ok(())
}

fn private_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("socket needs a private parent directory")?;
    let metadata = fs::metadata(parent).context("socket directory is unavailable")?;
    // The containing directory closes the bind-to-chmod race. Do not weaken
    // this to socket mode alone: another OS user could connect during creation.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        bail!("PRIVATE_SOCKET_DIRECTORY: use a directory owned by you with mode 0700")
    }
    Ok(())
}

struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn read_frame<T: serde::de::DeserializeOwned>(input: impl Read, limit: u64) -> Result<T> {
    let mut bytes = Vec::new();
    BufReader::new(input.take(limit + 1)).read_until(b'\n', &mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("FRAME_TOO_LARGE")
    }
    serde_json::from_slice(&bytes).context("invalid protocol frame")
}

fn serve_connection(mut stream: UnixStream, broker: &Broker, socket: &Path) {
    let _ = stream.set_read_timeout(Some(SOCKET_INPUT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_INPUT_TIMEOUT));
    let response = match read_frame::<Request>(&mut stream, MAX_REQUEST_BYTES) {
        Ok(request) => broker.handle(request),
        Err(_) => {
            Failure::new("INVALID_REQUEST", "Expected one bounded browser request.").response()
        }
    };
    let _ = serde_json::to_writer(&mut stream, &response);
    let _ = stream.write_all(b"\n");
    if !broker.running.load(Ordering::SeqCst) {
        // Wake only this listener so stop can drain workers without polling.
        let _ = UnixStream::connect(socket);
    }
}

/// Read Chrome's loopback browser endpoint without echoing private metadata on error.
pub fn chrome_endpoint(path: &Path) -> Result<String> {
    const MAX_METADATA_BYTES: u64 = 4096;
    let file = fs::File::open(path)
        .context("CHROME_METADATA_UNAVAILABLE: enable remote debugging in Chrome")?;
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_BYTES + 1).read_to_end(&mut bytes)?;
    let invalid =
        || anyhow::anyhow!("INVALID_CHROME_METADATA: expected a port and browser WebSocket path");
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return Err(invalid());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let lines: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 2 {
        return Err(invalid());
    }
    let port: u16 = lines[0].parse().map_err(|_| invalid())?;
    let path = lines[1];
    if port == 0 || !path.starts_with("/devtools/browser/") || path.chars().any(char::is_whitespace)
    {
        return Err(invalid());
    }
    let endpoint = format!("ws://127.0.0.1:{port}{path}");
    let parsed = url::Url::parse(&endpoint).map_err(|_| invalid())?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(invalid());
    }
    Ok(endpoint)
}

/// Run a local broker until an explicit stop request. Policy applies after workers settle.
pub fn serve(endpoint: String, socket: &Path, max_tabs: usize, on_exit: ExitPolicy) -> Result<()> {
    private_parent(socket)?;
    let broker = Arc::new(Broker::new(endpoint, max_tabs)?);
    let listener =
        UnixListener::bind(socket).context("refusing existing or unavailable socket path")?;
    let metadata = fs::symlink_metadata(socket)?;
    let _guard = SocketGuard {
        path: socket.into(),
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let (send, receive) = mpsc::sync_channel::<UnixStream>(max_tabs);
    let receive = Arc::new(Mutex::new(receive));
    let mut workers = Vec::new();
    for _ in 0..max_tabs {
        let receive = receive.clone();
        let broker = broker.clone();
        let socket = socket.to_owned();
        workers.push(thread::spawn(move || {
            loop {
                let stream = match receive.lock() {
                    Ok(receiver) => receiver.recv(),
                    Err(_) => break,
                };
                let Ok(stream) = stream else { break };
                serve_connection(stream, &broker, &socket);
            }
        }));
    }
    println!("{{\"kind\":\"ready\"}}");
    std::io::stdout().flush()?;
    let mut accept_error = None;
    for stream in listener.incoming() {
        if !broker.running.load(Ordering::SeqCst) {
            break;
        }
        match stream {
            Ok(stream) => {
                if send.send(stream).is_err() {
                    break;
                }
            }
            Err(error) => {
                accept_error = Some(error);
                break;
            }
        }
    }
    broker.running.store(false, Ordering::SeqCst);
    drop(send);
    let mut panicked = false;
    for worker in workers {
        panicked |= worker.join().is_err();
    }
    let cleanup = broker.finish(on_exit);
    if accept_error.is_some() || panicked {
        cleanup.context("worker/listener failure and owned-tab cleanup failure")?;
        bail!("BROKER_UNAVAILABLE: listener or worker stopped unexpectedly")
    }
    cleanup
}

/// Send one private local request; never retry a mutation after a lost reply.
pub fn request(socket: &Path, request: &Request) -> Result<Response> {
    private_parent(socket)?;
    let metadata = fs::symlink_metadata(socket).context("browser socket is unavailable")?;
    let uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_socket() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        bail!("PRIVATE_SOCKET: refusing an untrusted socket")
    }
    let mut stream = UnixStream::connect(socket).context("browser broker is unavailable")?;
    stream.set_read_timeout(Some(SOCKET_RESPONSE_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_INPUT_TIMEOUT))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    read_frame(&mut stream, MAX_RESPONSE_BYTES)
}

/// Existing process-adapter protocol, with no endpoint, credential or page dump in errors.
pub fn adapter(socket: &Path, owner: String, tab_id: String) -> AdapterResponse {
    let request_body = match read_frame(std::io::stdin().lock(), MAX_REQUEST_BYTES) {
        Ok(request) => request,
        Err(_) => {
            return Failure::new("INVALID_REQUEST", "Expected one bounded adapter request.")
                .adapter();
        }
    };
    match request(
        socket,
        &Request::Adapter {
            owner,
            tab_id,
            request: request_body,
        },
    ) {
        Ok(Response::Adapter(response)) => response,
        Ok(Response::Error { code, message }) => AdapterResponse::Error { code, message },
        _ => Failure::new(
            "BROKER_UNAVAILABLE",
            "No browser result was confirmed; do not retry automatically.",
        )
        .adapter(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn queued_tab_effects_are_fenced_after_stop() {
        let broker = Arc::new(Broker::new("ws://127.0.0.1:1".into(), 3).unwrap());
        let tab: Tab = Arc::new(Mutex::new(None));
        let effects = Arc::new(AtomicUsize::new(0));
        let held = tab.lock().unwrap();
        let (entered, passed_outer_check) = mpsc::channel();
        let worker = broker.clone();
        let waiting_tab = tab.clone();
        let writes = effects.clone();
        let task = thread::spawn(move || {
            assert!(worker.running.load(Ordering::SeqCst));
            entered.send(()).unwrap();
            worker.operate(&waiting_tab, |_| {
                writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        });
        passed_outer_check
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        broker.running.store(false, Ordering::SeqCst);
        drop(held);
        let outcome = task.join().unwrap();
        assert_eq!(
            outcome.err().map(|error| error.code),
            Some("SERVER_STOPPING")
        );
        assert_eq!(
            effects.load(Ordering::SeqCst),
            0,
            "a queued effect must not dispatch after stop"
        );

        let active = Broker::new("ws://127.0.0.1:1".into(), 3).unwrap();
        assert!(
            active
                .operate(&tab, |_| {
                    effects.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .is_ok()
        );
        assert_eq!(
            effects.load(Ordering::SeqCst),
            1,
            "pre-stop control must remain usable"
        );
    }

    #[test]
    fn socket_cleanup_preserves_a_replacement_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let guard = SocketGuard {
            path: path.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        fs::rename(&path, dir.path().join("original.sock")).unwrap();
        fs::write(&path, "replacement must survive").unwrap();
        drop(guard);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "replacement must survive"
        );
        drop(listener);

        let own_path = dir.path().join("owned.sock");
        let listener = UnixListener::bind(&own_path).unwrap();
        let metadata = fs::symlink_metadata(&own_path).unwrap();
        drop(SocketGuard {
            path: own_path.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
        });
        assert!(
            !own_path.exists(),
            "unchanged owned socket should be removed"
        );
        drop(listener);
    }
}
