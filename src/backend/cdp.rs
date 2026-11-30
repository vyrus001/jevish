use super::{BrowserBackend, StageTiming};
use crate::contracts::{
    ActionPlan, CONTRACT_VERSION, DocumentIdentity, ExecutionResult, Operation, RawNode,
    RawSnapshot,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket, connect, stream::MaybeTlsStream};
use url::Url;

const ACTION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const CDP_COMMAND_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const ACCESSIBILITY_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(120);
const NAVIGATION_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const NAVIGATION_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum NavigationCall {
    Completed { value: Value, navigated: bool },
    Indeterminate,
}

const PREPARE_FILL: &str = r#"function(){
this.focus();
if(typeof this.select==='function')this.select();
const prototype=this instanceof HTMLTextAreaElement?HTMLTextAreaElement.prototype:this instanceof HTMLInputElement?HTMLInputElement.prototype:Object.getPrototypeOf(this);
const descriptor=Object.getOwnPropertyDescriptor(prototype,'value');
if(!descriptor||!descriptor.set)throw new Error('target has no native value setter');
descriptor.set.call(this,'');
this.dispatchEvent(new InputEvent('input',{bubbles:true,composed:true,inputType:'deleteContentBackward',data:null}));
return this.value;
}"#;

const PREPARE_TYPE: &str = r#"function(){
this.focus();
if(typeof this.setSelectionRange==='function'){const end=(this.value||'').length;this.setSelectionRange(end,end);}
return this.value||'';
}"#;

const SET_TEXT_VALUE: &str = r#"function(v,inputType,data){
this.focus();
const prototype=this instanceof HTMLTextAreaElement?HTMLTextAreaElement.prototype:this instanceof HTMLInputElement?HTMLInputElement.prototype:Object.getPrototypeOf(this);
const descriptor=Object.getOwnPropertyDescriptor(prototype,'value');
if(!descriptor||!descriptor.set)throw new Error('target has no native value setter');
descriptor.set.call(this,v);
this.dispatchEvent(new InputEvent('input',{bubbles:true,composed:true,inputType:inputType,data:data}));
return this.value;
}"#;

const COMMIT_TEXT: &str = r#"async function(expected){
this.dispatchEvent(new Event('change',{bubbles:true}));
this.blur();
let stable=true;
for(const delay of [0,16,50,100,250]){
  await new Promise(resolve=>setTimeout(resolve,delay));
  if(this.value!==expected)stable=false;
}
return {value:this.value,stable:stable};
}"#;

const SET_SELECT_VALUE: &str = r#"async function(v){
this.focus();
const descriptor=Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype,'value');
descriptor.set.call(this,v);
this.dispatchEvent(new Event('input',{bubbles:true,composed:true}));
this.dispatchEvent(new Event('change',{bubbles:true}));
this.blur();
let stable=true;
for(const delay of [0,16,50,100,250]){
  await new Promise(resolve=>setTimeout(resolve,delay));
  if(this.value!==v)stable=false;
}
return {value:this.value,stable:stable};
}"#;

fn verified_value(operation: Operation, expected: &str, output: Value) -> Result<Value> {
    let actual = output["value"]
        .as_str()
        .context("browser action returned no field value")?;
    let stable = output["stable"]
        .as_bool()
        .context("browser action returned no stability result")?;
    if !stable || actual != expected {
        bail!("ACTION_NOT_APPLIED: {operation:?} field value did not persist after stabilization")
    }
    Ok(json!({"verified": true}))
}

/// How execute re-verifies the planned target's semantic fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Freshness {
    /// Recompute the fingerprint from a partial accessibility tree around the
    /// target; on any mismatch, missing data or error, fall back to `Full`.
    #[default]
    Targeted,
    /// Always recapture and re-extract the full accessibility tree (upstream).
    Full,
    /// Diagnostic: run both checks; fail with FRESHNESS_DISAGREE if the targeted
    /// check accepted but the full recapture did not. The full verdict decides.
    Audit,
}

/// Outcome of comparing a target against a freshly extracted element set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetCheck {
    Same,
    Missing,
    Changed,
}

pub fn check_target(
    elements: &[crate::contracts::Element],
    backend_node_id: i64,
    fingerprint: &str,
) -> TargetCheck {
    match elements
        .iter()
        .find(|element| element.backend_node_id == Some(backend_node_id))
    {
        None => TargetCheck::Missing,
        Some(element) if element.fingerprint == fingerprint => TargetCheck::Same,
        Some(_) => TargetCheck::Changed,
    }
}

/// Document freshness: URL, browsing-context ID and loader revision must all match.
pub fn check_document(current: &DocumentIdentity, planned: &DocumentIdentity) -> Result<()> {
    if current.context_id != planned.context_id
        || current.revision != planned.revision
        || current.url != planned.url
    {
        bail!("STALE_DOCUMENT: page identity changed after planning")
    }
    Ok(())
}

/// Visibility and enabled state observed on the live DOM node.
pub fn check_interactable(identity: &Value) -> Result<()> {
    if identity["visible"] != true || identity["enabled"] != true {
        bail!("STALE_TARGET: target is hidden or disabled")
    }
    Ok(())
}

/// Fingerprint freshness. The targeted check may only *accept*; anything other
/// than an exact match (including an error) defers to the full recapture, whose
/// verdict is authoritative, exactly as upstream.
pub fn verify_fingerprint(
    targeted: Option<Result<TargetCheck>>,
    full: impl FnOnce() -> Result<TargetCheck>,
) -> Result<&'static str> {
    if let Some(Ok(TargetCheck::Same)) = targeted {
        return Ok("targeted");
    }
    match full()? {
        TargetCheck::Same => Ok("full"),
        TargetCheck::Missing => bail!("STALE_TARGET: target disappeared"),
        TargetCheck::Changed => bail!("STALE_TARGET: target identity changed"),
    }
}

pub struct CdpBackend {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    freshness: Freshness,
    timings: Vec<StageTiming>,
}

impl CdpBackend {
    fn response_timeout(method: &str) -> Duration {
        if method == "Accessibility.getFullAXTree" {
            ACCESSIBILITY_SNAPSHOT_TIMEOUT
        } else {
            CDP_COMMAND_RESPONSE_TIMEOUT
        }
    }

    pub fn connect(endpoint: &str) -> Result<Self> {
        let url = Url::parse(endpoint).context("CDP endpoint must be a ws:// or wss:// URL")?;
        let (socket, _) = connect(url.as_str()).context("failed to connect to CDP endpoint")?;
        let mut backend = Self {
            socket,
            next_id: 1,
            freshness: Freshness::default(),
            timings: Vec::new(),
        };
        backend.call("Accessibility.enable", json!({}))?;
        backend.call("Page.enable", json!({}))?;
        backend.call("Runtime.enable", json!({}))?;
        Ok(backend)
    }

    pub fn with_freshness(mut self, freshness: Freshness) -> Self {
        self.freshness = freshness;
        self
    }

    fn mark(&mut self, stage: &str, started: Instant) {
        self.timings.push(StageTiming {
            stage: stage.into(),
            ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }

    fn parse_nodes(result: &Value) -> Result<Vec<RawNode>> {
        Ok(result["nodes"]
            .as_array()
            .context("CDP returned no accessibility nodes")?
            .iter()
            .map(|node| {
                let properties = node["properties"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                item["name"]
                                    .as_str()
                                    .map(|name| (name.to_owned(), item["value"].clone()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                RawNode {
                    node_id: node["nodeId"].as_str().unwrap_or_default().into(),
                    parent_id: node
                        .get("parentId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    backend_node_id: node.get("backendDOMNodeId").and_then(Value::as_i64),
                    ignored: node["ignored"].as_bool().unwrap_or(false),
                    role: Self::scalar(node.get("role")),
                    name: Self::scalar(node.get("name")),
                    description: Self::scalar(node.get("description")),
                    value: Self::scalar(node.get("value")),
                    properties,
                }
            })
            .collect())
    }

    /// Recompute the target's fingerprint from the partial accessibility tree
    /// (node, ancestors, siblings, children) using the same extraction code.
    fn targeted_check(
        &mut self,
        document: &DocumentIdentity,
        backend_node_id: i64,
        fingerprint: &str,
    ) -> Result<TargetCheck> {
        let result = self.call(
            "Accessibility.getPartialAXTree",
            json!({"backendNodeId": backend_node_id, "fetchRelatives": true}),
        )?;
        let raw = RawSnapshot {
            contract: CONTRACT_VERSION.into(),
            backend: "cdp-partial".into(),
            snapshot_id: String::new(),
            document: document.clone(),
            captured_at_ms: 0,
            nodes: Self::parse_nodes(&result)?,
        };
        let elements = crate::extraction::extract(&raw).elements;
        Ok(check_target(&elements, backend_node_id, fingerprint))
    }

    /// Send one command (optionally on a flattened target session) without waiting.
    fn send_raw(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(message.to_string().into()))?;
        Ok(id)
    }

    /// Collect responses for `ids` until all arrive or `deadline` passes. Missing IDs
    /// are absent from the map; their late responses are skipped by later reads.
    fn collect(&mut self, ids: &[u64], deadline: Instant) -> HashMap<u64, Value> {
        let mut out = HashMap::new();
        while out.len() < ids.len() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if self
                .set_read_timeout(Some((deadline - now).max(Duration::from_millis(1))))
                .is_err()
            {
                break;
            }
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(_) => break,
            };
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if let Some(id) = value.get("id").and_then(Value::as_u64)
                && ids.contains(&id)
            {
                out.insert(id, value);
            }
        }
        let _ = self.set_read_timeout(None);
        out
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.socket.send(Message::Text(
            json!({"id": id, "method": method, "params": params})
                .to_string()
                .into(),
        ))?;
        let deadline = Instant::now() + Self::response_timeout(method);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.set_read_timeout(None)?;
                bail!("CDP_RESPONSE_TIMEOUT: {method} did not receive a response")
            }
            self.set_read_timeout(Some(remaining))?;
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    self.set_read_timeout(None)?;
                    bail!("CDP_RESPONSE_TIMEOUT: {method} did not receive a response")
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    bail!("CDP_CONNECTION_CLOSED: {method} lost its page target")
                }
                Err(error) => return Err(error.into()),
            };
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text)?;
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                self.set_read_timeout(None)?;
                bail!("CDP {method} failed: {error}")
            }
            self.set_read_timeout(None)?;
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<()> {
        let result = match self.socket.get_mut() {
            MaybeTlsStream::Plain(stream) => stream.set_read_timeout(timeout),
            MaybeTlsStream::NativeTls(stream) => stream.get_ref().set_read_timeout(timeout),
            _ => Ok(()),
        };
        result.context("failed to configure CDP response timeout")
    }

    fn navigation_event(value: &Value, expected_frame_id: &str) -> Option<bool> {
        let method = value.get("method").and_then(Value::as_str)?;
        let frame_id = match method {
            "Page.frameNavigated" => value.pointer("/params/frame/id").and_then(Value::as_str),
            "Page.frameStartedLoading" | "Page.frameStoppedLoading" => {
                value.pointer("/params/frameId").and_then(Value::as_str)
            }
            _ => return None,
        };
        (frame_id == Some(expected_frame_id)).then_some(method == "Page.frameStoppedLoading")
    }

    fn call_navigation_aware(
        &mut self,
        method: &str,
        params: Value,
        expected_frame_id: &str,
    ) -> Result<NavigationCall> {
        let id = self.next_id;
        self.next_id += 1;
        self.socket.send(Message::Text(
            json!({"id": id, "method": method, "params": params})
                .to_string()
                .into(),
        ))?;

        let mut response = None;
        let mut navigation_started = false;
        let mut deadline = Instant::now() + ACTION_RESPONSE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.set_read_timeout(None)?;
                return Ok(if let Some(value) = response {
                    NavigationCall::Completed {
                        value,
                        navigated: navigation_started,
                    }
                } else {
                    NavigationCall::Indeterminate
                });
            }
            self.set_read_timeout(Some(remaining))?;
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    self.set_read_timeout(None)?;
                    return Ok(if let Some(value) = response {
                        NavigationCall::Completed {
                            value,
                            navigated: navigation_started,
                        }
                    } else {
                        NavigationCall::Indeterminate
                    });
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Ok(NavigationCall::Indeterminate);
                }
                Err(error) => return Err(error.into()),
            };
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text)?;
            if let Some(completed) = Self::navigation_event(&value, expected_frame_id) {
                navigation_started = true;
                if completed {
                    self.set_read_timeout(None)?;
                    return Ok(NavigationCall::Completed {
                        value: response.unwrap_or(Value::Bool(true)),
                        navigated: true,
                    });
                }
                deadline = Instant::now() + NAVIGATION_SETTLE_TIMEOUT;
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                self.set_read_timeout(None)?;
                bail!("CDP {method} failed: {error}")
            }
            response = Some(value.get("result").cloned().unwrap_or(Value::Null));
            if !navigation_started {
                deadline = Instant::now() + NAVIGATION_PROBE_TIMEOUT;
            }
        }
    }

    fn scalar(value: Option<&Value>) -> String {
        value
            .and_then(|item| item.get("value"))
            .and_then(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Bool(flag) => Some(flag.to_string()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn document(&mut self) -> Result<DocumentIdentity> {
        let tree = self.call("Page.getFrameTree", json!({}))?;
        let frame = &tree["frameTree"]["frame"];
        let url = frame["url"].as_str().unwrap_or_default().to_owned();
        let context_id = frame["id"].as_str().unwrap_or_default().to_owned();
        let revision = frame
            .get("loaderId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = self.call(
            "Runtime.evaluate",
            json!({"expression":"document.title","returnByValue":true}),
        )?["result"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Ok(DocumentIdentity {
            url,
            title,
            context_id,
            revision,
        })
    }

    fn resolve_object(&mut self, backend_node_id: i64) -> Result<String> {
        let result = self.call("DOM.resolveNode", json!({"backendNodeId": backend_node_id}))?;
        result["object"]["objectId"]
            .as_str()
            .map(str::to_owned)
            .context("target has no runtime object")
    }

    fn call_on(&mut self, object_id: &str, function: &str, args: Vec<Value>) -> Result<Value> {
        let arguments: Vec<Value> = args
            .into_iter()
            .map(|value| json!({"value": value}))
            .collect();
        let result = self.call("Runtime.callFunctionOn", json!({"objectId": object_id, "functionDeclaration": function, "arguments": arguments, "returnByValue": true, "awaitPromise": true}))?;
        if let Some(exception) = result.get("exceptionDetails") {
            bail!("browser action failed: {exception}")
        }
        Ok(result["result"]["value"].clone())
    }

    fn call_on_navigation_aware(
        &mut self,
        object_id: &str,
        function: &str,
        expected_frame_id: &str,
    ) -> Result<NavigationCall> {
        let outcome = self.call_navigation_aware(
            "Runtime.callFunctionOn",
            json!({"objectId": object_id, "functionDeclaration": function, "arguments": [], "returnByValue": true, "awaitPromise": true}),
            expected_frame_id,
        )?;
        if let NavigationCall::Completed { value, navigated } = outcome {
            if let Some(exception) = value.get("exceptionDetails") {
                bail!("browser action failed: {exception}")
            }
            return Ok(NavigationCall::Completed {
                value: value["result"]["value"].clone(),
                navigated,
            });
        }
        Ok(outcome)
    }

    fn fill(&mut self, object: &str, value: &str) -> Result<Value> {
        self.call_on(object, PREPARE_FILL, vec![])?;
        self.call_on(
            object,
            SET_TEXT_VALUE,
            vec![json!(value), json!("insertText"), json!(value)],
        )?;
        let output = self.call_on(object, COMMIT_TEXT, vec![json!(value)])?;
        verified_value(Operation::Fill, value, output)
    }

    fn type_text(&mut self, object: &str, value: &str) -> Result<Value> {
        let initial = self.call_on(object, PREPARE_TYPE, vec![])?;
        let initial = initial
            .as_str()
            .context("browser action returned no initial field value")?;
        let expected = format!("{initial}{value}");
        self.call_on(
            object,
            SET_TEXT_VALUE,
            vec![json!(expected), json!("insertText"), json!(value)],
        )?;
        let output = self.call_on(object, COMMIT_TEXT, vec![json!(expected)])?;
        verified_value(Operation::Type, &expected, output)
    }

    fn select(&mut self, object: &str, value: &str) -> Result<Value> {
        let output = self.call_on(object, SET_SELECT_VALUE, vec![json!(value)])?;
        verified_value(Operation::Select, value, output)
    }
}

/// Page facts read from a background tab. Untrusted; bounded sizes.
const EXPLORE_SUMMARY: &str = r#"(()=>{const c=(s,n)=>(s||'').replace(/\s+/g,' ').trim().slice(0,n);
const q=s=>[...document.querySelectorAll(s)].slice(0,8).map(e=>c(e.innerText||e.textContent,200)).filter(Boolean);
const m=document.querySelector('meta[name="description"],meta[property="og:description"]');
const main=document.querySelector('main,[role=main],article,#content')||document.body;
const body=document.body?c(document.body.innerText,2000):'';
return {rs:document.readyState,url:location.href,title:c(document.title,300),h1:q('h1'),h2:q('h2'),
meta:m?c(m.getAttribute('content'),500):'',text:main?c(main.innerText,1500):'',
blocked:/not able to serve your requests this quickly|too many requests|rate limit|verify you are human|checking your browser|unusual traffic|captcha/i.test(body)}})()"#;

impl BrowserBackend for CdpBackend {
    fn explore_pages(
        &mut self,
        urls: &[String],
        page_timeout_ms: u64,
    ) -> Result<Vec<crate::explore::PageSummary>> {
        use crate::explore::PageSummary;
        if !matches!(self.socket.get_ref(), MaybeTlsStream::Plain(_)) {
            // Read deadlines are only enforceable on a plain loopback socket.
            bail!("EXPLORE_UNSUPPORTED: exploration requires a plain ws:// CDP endpoint")
        }
        let started = Instant::now();
        let deadline = started + Duration::from_millis(page_timeout_ms);
        let hard_deadline = deadline + Duration::from_millis(1500);
        let mut pages: Vec<PageSummary> = urls
            .iter()
            .map(|url| PageSummary {
                requested: url.clone(),
                status: "error".into(),
                ..Default::default()
            })
            .collect();
        // 1. Open blank background tabs and attach flattened sessions.
        let create: Vec<u64> = urls
            .iter()
            .map(|_| {
                self.send_raw(
                    None,
                    "Target.createTarget",
                    json!({"url": "about:blank", "background": true}),
                )
            })
            .collect::<Result<_>>()?;
        let created = self.collect(&create, hard_deadline);
        let targets: Vec<Option<String>> = create
            .iter()
            .map(|id| {
                created.get(id)?["result"]["targetId"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        let attach: Vec<(usize, u64)> = targets
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let t = t.as_ref()?;
                self.send_raw(
                    None,
                    "Target.attachToTarget",
                    json!({"targetId": t, "flatten": true}),
                )
                .ok()
                .map(|id| (i, id))
            })
            .collect();
        let ids: Vec<u64> = attach.iter().map(|(_, id)| *id).collect();
        let attached = self.collect(&ids, hard_deadline);
        let mut sessions: Vec<Option<String>> = vec![None; urls.len()];
        for (i, id) in &attach {
            sessions[*i] = attached
                .get(id)
                .and_then(|v| v["result"]["sessionId"].as_str())
                .map(str::to_owned);
        }
        // 2. Deny downloads in these tabs, then navigate them all at once.
        let mut nav = Vec::new();
        for (i, session) in sessions.iter().enumerate() {
            if let Some(s) = session {
                let _ = self.send_raw(
                    Some(s),
                    "Page.setDownloadBehavior",
                    json!({"behavior": "deny"}),
                );
                nav.push((
                    i,
                    self.send_raw(Some(s), "Page.navigate", json!({"url": urls[i]}))?,
                ));
            }
        }
        let ids: Vec<u64> = nav.iter().map(|(_, id)| *id).collect();
        let navigated = self.collect(&ids, deadline);
        let mut pending: Vec<usize> = Vec::new();
        for (i, id) in &nav {
            match navigated.get(id) {
                Some(v) if v.get("error").is_none() && v["result"].get("errorText").is_none() => {
                    pending.push(*i)
                }
                Some(_) => pages[*i].status = "error".into(),
                None => pages[*i].status = "timeout".into(),
            }
        }
        // 3. Poll each page until its document is parsed, then read the summary.
        let mut last: HashMap<usize, Value> = HashMap::new();
        while !pending.is_empty() && Instant::now() < deadline {
            let polls: Vec<(usize, u64)> = pending
                .iter()
                .filter_map(|i| {
                    let s = sessions[*i].clone()?;
                    self.send_raw(
                        Some(&s),
                        "Runtime.evaluate",
                        json!({"expression": EXPLORE_SUMMARY, "returnByValue": true}),
                    )
                    .ok()
                    .map(|id| (*i, id))
                })
                .collect();
            let ids: Vec<u64> = polls.iter().map(|(_, id)| *id).collect();
            let replies = self.collect(&ids, deadline);
            for (i, id) in polls {
                let Some(value) = replies.get(&id) else {
                    continue;
                };
                let v = &value["result"]["result"]["value"];
                if v.is_object() {
                    last.insert(i, v.clone());
                }
                let rs = v["rs"].as_str().unwrap_or("loading");
                let url = v["url"].as_str().unwrap_or("about:blank");
                let has_text = v["text"].as_str().is_some_and(|t| t.len() >= 200);
                if url != "about:blank" && (rs == "complete" || (rs == "interactive" && has_text)) {
                    pending.retain(|p| *p != i);
                    pages[i].status = if v["blocked"] == true {
                        "blocked"
                    } else {
                        "ok"
                    }
                    .into();
                    pages[i].ms = started.elapsed().as_secs_f64() * 1000.0;
                }
            }
            if !pending.is_empty() {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        for i in pending {
            // Timed out: keep what was readable as evidence, but never score it.
            pages[i].status = "timeout".into();
        }
        for (i, v) in last {
            let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
            let list = |k: &str| {
                v[k].as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let page = &mut pages[i];
            page.url = text("url");
            page.title = text("title");
            page.h1 = list("h1");
            page.h2 = list("h2");
            page.meta = text("meta");
            page.text = text("text");
        }
        // 4. Close every background tab we opened, even after timeouts.
        let close: Vec<u64> = targets
            .iter()
            .flatten()
            .filter_map(|t| {
                self.send_raw(None, "Target.closeTarget", json!({"targetId": t}))
                    .ok()
            })
            .collect();
        let closed = self.collect(&close, Instant::now() + Duration::from_millis(1000));
        self.mark("explore.fetch", started);
        if closed.len() < close.len() {
            self.timings.push(StageTiming {
                stage: format!("explore.close_unconfirmed={}", close.len() - closed.len()),
                ms: 0.0,
            });
        }
        Ok(pages)
    }

    fn snapshot(&mut self) -> Result<RawSnapshot> {
        let document = self.document()?;
        let result = self.call("Accessibility.getFullAXTree", json!({}))?;
        let nodes = Self::parse_nodes(&result)?;
        let captured_at_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let mut digest = Sha256::new();
        digest.update(serde_json::to_vec(&(&document, &nodes))?);
        let snapshot_id = format!("{:x}", digest.finalize())[..16].to_owned();
        Ok(RawSnapshot {
            contract: CONTRACT_VERSION.into(),
            backend: "cdp".into(),
            snapshot_id,
            document,
            captured_at_ms,
            nodes,
        })
    }

    fn take_timings(&mut self) -> Vec<StageTiming> {
        std::mem::take(&mut self.timings)
    }

    fn execute(&mut self, plan: &ActionPlan) -> Result<ExecutionResult> {
        let started = Instant::now();
        let current = self.document()?;
        self.mark("execute.document_check", started);
        check_document(&current, &plan.document)?;
        let mut status = "executed";
        let mut navigation_dispatched = false;
        let mut result = match plan.operation {
            Operation::Open => {
                navigation_dispatched = true;
                match self.call_navigation_aware(
                    "Page.navigate",
                    json!({"url": plan.value.as_deref().context("open requires URL")?}),
                    &plan.document.context_id,
                )? {
                    NavigationCall::Completed { navigated, .. } => {
                        if navigated {
                            status = "navigation_completed";
                        }
                        Some(json!({
                            "dispatch": "established",
                            "navigation": if navigated { "completed" } else { "not_observed" }
                        }))
                    }
                    NavigationCall::Indeterminate => {
                        status = "navigation_indeterminate";
                        Some(json!({"dispatch": "established", "navigation": "indeterminate"}))
                    }
                }
            }
            Operation::Press => {
                let key = plan.value.as_deref().context("press requires key")?;
                self.call(
                    "Input.dispatchKeyEvent",
                    json!({"type":"keyDown","key":key}),
                )?;
                self.call("Input.dispatchKeyEvent", json!({"type":"keyUp","key":key}))?;
                None
            }
            Operation::Scroll => {
                let direction = plan.value.as_deref().context("scroll requires direction")?;
                let expression = match direction {
                    "up" => "scrollBy(0,-window.innerHeight*.8)",
                    "down" => "scrollBy(0,window.innerHeight*.8)",
                    "left" => "scrollBy(-window.innerWidth*.8,0)",
                    "right" => "scrollBy(window.innerWidth*.8,0)",
                    "top" => "scrollTo(0,0)",
                    "bottom" => "scrollTo(0,document.body.scrollHeight)",
                    _ => bail!("unsupported scroll direction"),
                };
                self.call("Runtime.evaluate", json!({"expression":expression}))?;
                None
            }
            operation => {
                let target = plan.target.as_ref().context("operation requires target")?;
                let backend_node_id = target
                    .backend_node_id
                    .context("target is not backed by a DOM node")?;
                let started = Instant::now();
                let object = self.resolve_object(backend_node_id)?;
                let identity = self.call_on(&object, "function(){return {role:this.getAttribute('role')||this.tagName.toLowerCase(),name:this.getAttribute('aria-label')||this.innerText||this.value||'',visible:!!(this.offsetWidth||this.offsetHeight||this.getClientRects().length),enabled:!this.disabled}}", vec![])?;
                self.mark("execute.resolve_and_interactable", started);
                check_interactable(&identity)?;
                let observed_name = identity["name"].as_str().unwrap_or_default().trim();
                if !observed_name.is_empty() && !target.fingerprint.is_empty() {
                    let started = Instant::now();
                    let targeted = (self.freshness != Freshness::Full).then(|| {
                        self.targeted_check(&current, backend_node_id, &target.fingerprint)
                    });
                    self.mark("execute.freshness_targeted", started);
                    if self.freshness == Freshness::Audit {
                        let started = Instant::now();
                        let fresh = crate::extraction::extract(&self.snapshot()?);
                        let full =
                            check_target(&fresh.elements, backend_node_id, &target.fingerprint);
                        self.mark("execute.freshness_full", started);
                        let accepted = matches!(targeted, Some(Ok(TargetCheck::Same)));
                        self.timings.push(StageTiming {
                            stage: format!("audit.targeted_accepted={accepted},full={full:?}"),
                            ms: 0.0,
                        });
                        if accepted && full != TargetCheck::Same {
                            bail!(
                                "FRESHNESS_DISAGREE: targeted check accepted a target the full recapture rejected"
                            )
                        }
                        verify_fingerprint(None, || Ok(full))?;
                    } else {
                        let started = Instant::now();
                        let path = verify_fingerprint(targeted, || {
                            let fresh = crate::extraction::extract(&self.snapshot()?);
                            Ok(check_target(
                                &fresh.elements,
                                backend_node_id,
                                &target.fingerprint,
                            ))
                        })?;
                        if path == "full" {
                            self.mark("execute.freshness_full", started);
                        }
                    }
                }
                let started = Instant::now();
                let value = plan.value.as_deref();
                let output = match operation {
                    Operation::Click => {
                        navigation_dispatched = true;
                        match self.call_on_navigation_aware(
                            &object,
                            "function(){this.click();return true}",
                            &plan.document.context_id,
                        )? {
                            NavigationCall::Completed { value, navigated } => {
                                if navigated {
                                    status = "navigation_completed";
                                    json!({"dispatch": "established", "navigation": "completed"})
                                } else {
                                    value
                                }
                            }
                            NavigationCall::Indeterminate => {
                                status = "navigation_indeterminate";
                                json!({"dispatch": "established", "navigation": "indeterminate"})
                            }
                        }
                    }
                    Operation::Focus => {
                        self.call_on(&object, "function(){this.focus();return true}", vec![])?
                    }
                    Operation::Fill => self.fill(&object, value.context("fill requires value")?)?,
                    Operation::Type => {
                        self.type_text(&object, value.context("type requires value")?)?
                    }
                    Operation::Check => self.call_on(
                        &object,
                        "function(){if(!this.checked)this.click();return !!this.checked}",
                        vec![],
                    )?,
                    Operation::Uncheck => self.call_on(
                        &object,
                        "function(){if(this.checked)this.click();return !!this.checked}",
                        vec![],
                    )?,
                    Operation::Select => {
                        self.select(&object, value.context("select requires value")?)?
                    }
                    Operation::GetText => self.call_on(
                        &object,
                        "function(){return this.innerText||this.textContent||this.value||''}",
                        vec![],
                    )?,
                    _ => unreachable!(),
                };
                self.mark("execute.action", started);
                Some(output)
            }
        };
        let started = Instant::now();
        let document = if status == "navigation_indeterminate" {
            plan.document.clone()
        } else {
            match self.document() {
                Ok(document) => document,
                Err(_) if navigation_dispatched => {
                    status = "navigation_indeterminate";
                    result =
                        Some(json!({"dispatch": "established", "navigation": "indeterminate"}));
                    plan.document.clone()
                }
                Err(error) => return Err(error),
            }
        };
        self.mark("execute.document_after", started);
        Ok(ExecutionResult {
            contract: CONTRACT_VERSION.into(),
            status: status.into(),
            operation: plan.operation,
            target_id: plan.target.as_ref().map(|target| target.element_id.clone()),
            result,
            document,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn navigation_server(close_after_dispatch: bool) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let request = socket.read().unwrap();
            assert!(matches!(request, Message::Text(_)));
            if close_after_dispatch {
                socket.close(None).unwrap();
                return;
            }
            socket
                .send(Message::Text(
                    json!({"method":"Page.frameStartedLoading","params":{"frameId":"frame"}})
                        .to_string()
                        .into(),
                ))
                .unwrap();
            socket
                .send(Message::Text(
                    json!({"method":"Page.frameStoppedLoading","params":{"frameId":"frame"}})
                        .to_string()
                        .into(),
                ))
                .unwrap();

            let request = socket.read().unwrap();
            let Message::Text(request) = request else {
                panic!("expected follow-up CDP command")
            };
            let request: Value = serde_json::from_str(&request).unwrap();
            socket
                .send(Message::Text(
                    json!({"id":request["id"],"result":{"active":true}})
                        .to_string()
                        .into(),
                ))
                .unwrap();
        });
        (format!("ws://{address}"), handle)
    }

    fn test_backend(endpoint: &str) -> CdpBackend {
        let (socket, _) = connect(endpoint).unwrap();
        CdpBackend {
            socket,
            next_id: 1,
            freshness: Freshness::default(),
            timings: Vec::new(),
        }
    }

    #[test]
    fn react_text_write_uses_native_setter_and_stabilized_events() {
        assert!(PREPARE_FILL.contains("Object.getOwnPropertyDescriptor(prototype,'value')"));
        assert!(PREPARE_FILL.contains("deleteContentBackward"));
        assert!(SET_TEXT_VALUE.contains("Object.getOwnPropertyDescriptor(prototype,'value')"));
        assert!(SET_TEXT_VALUE.contains("new InputEvent('input'"));
        assert!(COMMIT_TEXT.contains("change"));
        assert!(COMMIT_TEXT.contains("this.blur()"));
        assert!(COMMIT_TEXT.contains("[0,16,50,100,250]"));
    }

    #[test]
    fn timeout_policy_keeps_navigation_bounded_and_allows_slow_snapshots() {
        assert_eq!(
            CdpBackend::response_timeout("Accessibility.getFullAXTree"),
            Duration::from_secs(120)
        );
        assert_eq!(
            CdpBackend::response_timeout("Runtime.evaluate"),
            Duration::from_secs(30)
        );
        assert!(ACTION_RESPONSE_TIMEOUT < CDP_COMMAND_RESPONSE_TIMEOUT);
        assert!(NAVIGATION_SETTLE_TIMEOUT < ACCESSIBILITY_SNAPSHOT_TIMEOUT);
    }

    #[test]
    fn exploration_collection_restores_socket_timeout() {
        let (endpoint, server) = navigation_server(false);
        let mut backend = test_backend(&endpoint);
        let id = backend
            .send_raw(None, "Runtime.evaluate", json!({}))
            .unwrap();
        assert!(
            backend
                .collect(&[id], Instant::now() + Duration::from_millis(50))
                .is_empty()
        );
        let MaybeTlsStream::Plain(stream) = backend.socket.get_ref() else {
            panic!("test requires a plain socket");
        };
        assert_eq!(stream.read_timeout().unwrap(), None);
        backend.call("Runtime.evaluate", json!({})).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn async_controlled_input_reset_fails_without_exposing_value() {
        let secret_test_value = "iam-user";
        let delayed_reset = json!({
            "value": "",
            "stable": false,
            "samples": [secret_test_value, ""]
        });
        let error = verified_value(Operation::Fill, secret_test_value, delayed_reset)
            .expect_err("controlled input reset after a tick must fail");
        assert!(error.to_string().contains("ACTION_NOT_APPLIED"));
        assert!(!error.to_string().contains(secret_test_value));
        assert_eq!(
            verified_value(
                Operation::Fill,
                secret_test_value,
                json!({"value": secret_test_value, "stable": true})
            )
            .unwrap(),
            json!({"verified": true})
        );
    }

    #[test]
    fn navigation_response_loss_does_not_block_follow_up_command() {
        let (endpoint, server) = navigation_server(false);
        let mut backend = test_backend(&endpoint);
        let outcome = backend
            .call_navigation_aware("Runtime.callFunctionOn", json!({}), "frame")
            .unwrap();
        assert_eq!(
            outcome,
            NavigationCall::Completed {
                value: json!(true),
                navigated: true,
            }
        );
        assert_eq!(
            backend.call("Runtime.evaluate", json!({})).unwrap(),
            json!({"active":true})
        );
        server.join().unwrap();
    }

    #[test]
    fn closed_target_after_dispatch_returns_navigation_indeterminate() {
        let (endpoint, server) = navigation_server(true);
        let mut backend = test_backend(&endpoint);
        let outcome = backend
            .call_navigation_aware("Runtime.callFunctionOn", json!({}), "frame")
            .unwrap();
        assert_eq!(outcome, NavigationCall::Indeterminate);
        server.join().unwrap();
    }

    fn doc(url: &str, context: &str, revision: &str) -> DocumentIdentity {
        DocumentIdentity {
            url: url.into(),
            title: "t".into(),
            context_id: context.into(),
            revision: revision.into(),
        }
    }

    fn element(backend: i64, fingerprint: &str) -> crate::contracts::Element {
        crate::contracts::Element {
            id: "e1".into(),
            backend_node_id: Some(backend),
            role: "link".into(),
            name: "x".into(),
            description: String::new(),
            value: String::new(),
            context: vec![],
            states: Default::default(),
            attributes: Default::default(),
            fingerprint: fingerprint.into(),
            url: None,
        }
    }

    #[test]
    fn stale_document_on_any_identity_change() {
        let planned = doc("https://a.test/", "f", "l");
        assert!(check_document(&doc("https://a.test/", "f", "l"), &planned).is_ok());
        for current in [
            doc("https://a.test/x", "f", "l"),
            doc("https://a.test/", "g", "l"),
            doc("https://a.test/", "f", "m"),
        ] {
            let error = check_document(&current, &planned).unwrap_err().to_string();
            assert!(error.starts_with("STALE_DOCUMENT"), "{error}");
        }
    }

    #[test]
    fn stale_target_when_hidden_or_disabled() {
        assert!(check_interactable(&json!({"visible": true, "enabled": true})).is_ok());
        for identity in [
            json!({"visible": false, "enabled": true}),
            json!({"visible": true, "enabled": false}),
            json!({}),
        ] {
            let error = check_interactable(&identity).unwrap_err().to_string();
            assert!(error.starts_with("STALE_TARGET"), "{error}");
        }
    }

    #[test]
    fn check_target_classifies_same_missing_changed() {
        let elements = [element(7, "fp")];
        assert_eq!(check_target(&elements, 7, "fp"), TargetCheck::Same);
        assert_eq!(check_target(&elements, 8, "fp"), TargetCheck::Missing);
        assert_eq!(check_target(&elements, 7, "other"), TargetCheck::Changed);
    }

    #[test]
    fn targeted_match_accepts_without_full_recapture() {
        let path = verify_fingerprint(Some(Ok(TargetCheck::Same)), || {
            panic!("full recapture must not run after a targeted match")
        })
        .unwrap();
        assert_eq!(path, "targeted");
    }

    #[test]
    fn any_targeted_doubt_defers_to_full_verdict() {
        for targeted in [
            None,
            Some(Ok(TargetCheck::Changed)),
            Some(Ok(TargetCheck::Missing)),
            Some(Err(anyhow::anyhow!("partial tree unavailable"))),
        ] {
            let mut ran = false;
            let path = verify_fingerprint(targeted, || {
                ran = true;
                Ok(TargetCheck::Same)
            })
            .unwrap();
            assert!(ran);
            assert_eq!(path, "full");
        }
    }

    #[test]
    fn full_verdict_is_authoritative_for_stale_target() {
        let missing =
            verify_fingerprint(Some(Ok(TargetCheck::Changed)), || Ok(TargetCheck::Missing))
                .unwrap_err()
                .to_string();
        assert_eq!(missing, "STALE_TARGET: target disappeared");
        let changed =
            verify_fingerprint(Some(Ok(TargetCheck::Missing)), || Ok(TargetCheck::Changed))
                .unwrap_err()
                .to_string();
        assert_eq!(changed, "STALE_TARGET: target identity changed");
        let error = verify_fingerprint(None, || Err(anyhow::anyhow!("CDP failed")));
        assert!(error.is_err());
    }

    fn ax(id: &str, parent: Option<&str>, role: &str, name: &str) -> RawNode {
        RawNode {
            node_id: id.into(),
            parent_id: parent.map(Into::into),
            backend_node_id: Some(id.parse().unwrap()),
            ignored: false,
            role: role.into(),
            name: name.into(),
            description: String::new(),
            value: String::new(),
            properties: Default::default(),
        }
    }

    fn fingerprint_of(nodes: Vec<RawNode>, backend: i64) -> Option<String> {
        let raw = RawSnapshot {
            contract: CONTRACT_VERSION.into(),
            backend: "t".into(),
            snapshot_id: String::new(),
            document: doc("https://a.test/", "f", "l"),
            captured_at_ms: 0,
            nodes,
        };
        crate::extraction::extract(&raw)
            .elements
            .into_iter()
            .find(|element| element.backend_node_id == Some(backend))
            .map(|element| element.fingerprint)
    }

    #[test]
    fn partial_tree_with_full_ancestry_reproduces_full_fingerprint() {
        let full = vec![
            ax("1", None, "RootWebArea", "Page"),
            ax("2", Some("1"), "navigation", "Main"),
            ax("3", Some("2"), "link", "Downloads"),
            ax("4", Some("1"), "contentinfo", ""),
            ax("5", Some("4"), "link", "Downloads"),
            ax("6", Some("1"), "button", "Other"),
        ];
        let partial = vec![
            ax("1", None, "RootWebArea", "Page"),
            ax("2", Some("1"), "navigation", "Main"),
            ax("3", Some("2"), "link", "Downloads"),
        ];
        assert_eq!(fingerprint_of(full, 3), fingerprint_of(partial, 3));
    }

    #[test]
    fn partial_tree_missing_an_ancestor_cannot_accept() {
        let full = vec![
            ax("1", None, "RootWebArea", "Page"),
            ax("2", Some("1"), "navigation", "Main"),
            ax("3", Some("2"), "link", "Downloads"),
        ];
        let truncated = vec![ax("3", Some("2"), "link", "Downloads")];
        let planned = fingerprint_of(full, 3).unwrap();
        let elements = {
            let raw = RawSnapshot {
                contract: CONTRACT_VERSION.into(),
                backend: "t".into(),
                snapshot_id: String::new(),
                document: doc("https://a.test/", "f", "l"),
                captured_at_ms: 0,
                nodes: truncated,
            };
            crate::extraction::extract(&raw).elements
        };
        assert_eq!(check_target(&elements, 3, &planned), TargetCheck::Changed);
    }
}
