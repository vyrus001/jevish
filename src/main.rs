use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use jevish::backend::{
    BrowserBackend, StageTiming,
    cdp::{CdpBackend, Freshness},
    process::ProcessBackend,
};
use jevish::contracts::*;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "jevish",
    version,
    about = "Model-agnostic browser decision pipeline"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ExploreMode {
    Off,
    Auto,
    /// Diagnostic only: explore every click instruction even when the deterministic
    /// path resolves it (blocks still apply). Measures exploration accuracy alone.
    Always,
}

#[derive(Clone, ValueEnum)]
enum BackendKind {
    Cdp,
    Process,
}

#[cfg(unix)]
#[derive(Subcommand)]
enum BrowserCommand {
    /// Keep bounded, owner-scoped tabs connected to an existing Chrome browser.
    Serve {
        #[arg(
            long,
            required_unless_present = "endpoint_file",
            conflicts_with = "endpoint_file"
        )]
        endpoint: Option<String>,
        /// Read Chrome's DevToolsActivePort without exposing its endpoint in arguments.
        #[arg(
            long,
            required_unless_present = "endpoint",
            conflicts_with = "endpoint"
        )]
        endpoint_file: Option<PathBuf>,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        max_tabs: usize,
        #[arg(long, value_enum)]
        on_exit: jevish::browser::ExitPolicy,
    },
    /// Create a background tab in the connected browser profile, owned by this worker.
    Create {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        owner: String,
    },
    /// List only this owner's broker-created handles; never enumerate unrelated Chrome tabs.
    List {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        owner: String,
    },
    /// Serve one process-adapter request on the named owned tab.
    Adapter {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        tab_id: String,
    },
    /// Close only this owner's tab after any operation on it settles.
    Close {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        tab_id: String,
    },
    /// Stop admission, settle workers, then apply the server's explicit exit policy.
    Stop {
        #[arg(long)]
        socket: PathBuf,
    },
}

#[derive(Subcommand)]
enum Command {
    #[cfg(unix)]
    /// Manage persistent owned tabs in an already-running Chrome profile.
    Browser {
        #[command(subcommand)]
        command: BrowserCommand,
    },
    Snapshot {
        #[arg(long, value_enum, default_value = "cdp")]
        backend: BackendKind,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
        #[arg(last = true)]
        adapter_args: Vec<String>,
    },
    Extract {
        #[arg(default_value = "-")]
        input: PathBuf,
    },
    Candidates {
        #[arg(default_value = "-")]
        input: PathBuf,
        #[arg(long)]
        operation: Operation,
    },
    Bind {
        instruction: String,
        #[arg(long)]
        operation: Option<Operation>,
    },
    Questions {
        #[arg(long)]
        binding: PathBuf,
        #[arg(long)]
        candidates: Option<PathBuf>,
    },
    Decide {
        #[arg(default_value = "-")]
        questions: PathBuf,
    },
    Gate {
        #[arg(long)]
        questions: PathBuf,
        #[arg(long)]
        decisions: PathBuf,
        #[arg(long)]
        candidates: PathBuf,
        #[arg(long)]
        binding: PathBuf,
        #[arg(long, default_value_t = 0.8)]
        probability: f64,
        #[arg(long, default_value_t = 0.2)]
        margin: f64,
    },
    /// Gather page evidence for the invoking model without clicking a target.
    Explore {
        #[arg(long)]
        binding: PathBuf,
        #[arg(long)]
        candidates: PathBuf,
        #[arg(long, value_enum, default_value = "cdp")]
        backend: BackendKind,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=4))]
        k: u8,
        #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u64).range(500..=15000))]
        timeout_ms: u64,
        #[arg(last = true)]
        adapter_args: Vec<String>,
    },
    /// Gate the invoking model's exploration decision; emit a plan, never execute it.
    ExploreGate {
        request: PathBuf,
        #[arg(long)]
        decisions: PathBuf,
    },
    /// Snapshot through execute in one process over one browser connection.
    Run {
        instruction: String,
        #[arg(long)]
        operation: Operation,
        #[arg(long, value_enum, default_value = "cdp")]
        backend: BackendKind,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
        #[arg(long, default_value_t = 0.8)]
        probability: f64,
        #[arg(long, default_value_t = 0.2)]
        margin: f64,
        /// Write the same per-stage artifacts the split pipeline produces.
        #[arg(long)]
        artifacts: Option<PathBuf>,
        /// Write per-stage wall-clock timings as JSON.
        #[arg(long)]
        profile: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "targeted")]
        freshness: Freshness,
        /// Experimental: explore top link destinations after a rejected click target.
        /// May choose the wrong destination. Disabled unless explicitly requested.
        #[arg(long, value_enum, default_value = "off")]
        explore: ExploreMode,
        /// Destinations to read in parallel (1-4).
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=4))]
        explore_k: u8,
        /// Per-page budget for background reads, in milliseconds.
        #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u64).range(500..=15000))]
        explore_timeout_ms: u64,
        #[arg(last = true)]
        adapter_args: Vec<String>,
    },
    Execute {
        #[arg(default_value = "-")]
        plan: PathBuf,
        #[arg(long, value_enum, default_value = "targeted")]
        freshness: Freshness,
        #[arg(long, value_enum, default_value = "cdp")]
        backend: BackendKind,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
        #[arg(last = true)]
        adapter_args: Vec<String>,
    },
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let mut data = String::new();
    if path == Path::new("-") {
        io::stdin().read_to_string(&mut data)?;
    } else {
        data = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
    }
    serde_json::from_str(&data).with_context(|| format!("invalid JSON in {}", path.display()))
}

fn output<T: serde::Serialize>(value: &T) -> Result<()> {
    serde_json::to_writer_pretty(io::stdout(), value)?;
    println!();
    Ok(())
}

fn backend(
    kind: BackendKind,
    endpoint: Option<String>,
    adapter: Option<String>,
    args: Vec<String>,
) -> Result<Box<dyn BrowserBackend>> {
    backend_with(kind, endpoint, adapter, args, Freshness::default())
}

fn backend_with(
    kind: BackendKind,
    endpoint: Option<String>,
    adapter: Option<String>,
    args: Vec<String>,
    freshness: Freshness,
) -> Result<Box<dyn BrowserBackend>> {
    match kind {
        BackendKind::Cdp => Ok(Box::new(
            CdpBackend::connect(
                endpoint
                    .as_deref()
                    .context("--endpoint is required for CDP")?,
            )?
            .with_freshness(freshness),
        )),
        BackendKind::Process => Ok(Box::new(ProcessBackend::new(
            adapter.context("--adapter is required for process backend")?,
            args,
        ))),
    }
}

fn write_artifact<T: serde::Serialize>(dir: Option<&Path>, name: &str, value: &T) -> Result<()> {
    if let Some(dir) = dir {
        // Serialize to memory, then write once. Writing straight to an unbuffered
        // File issues one syscall per JSON token, which took tens of seconds on
        // multi-megabyte snapshots.
        let bytes = serde_json::to_vec_pretty(value)?;
        fs::write(dir.join(name), bytes).with_context(|| format!("failed to write {name}"))?;
    }
    Ok(())
}

struct Profiler {
    stages: Vec<StageTiming>,
}

impl Profiler {
    fn time<T>(&mut self, stage: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let started = Instant::now();
        let output = work();
        self.stages.push(StageTiming {
            stage: stage.into(),
            ms: started.elapsed().as_secs_f64() * 1000.0,
        });
        output
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    instruction: &str,
    operation: Operation,
    browser: &mut dyn BrowserBackend,
    probability: f64,
    margin: f64,
    artifacts: Option<&Path>,
    profiler: &mut Profiler,
    explore: ExploreConfig,
) -> Result<ExecutionResult> {
    if let Some(dir) = artifacts {
        fs::create_dir_all(dir)?;
    }
    let raw = profiler.time("snapshot", || browser.snapshot())?;
    profiler.time("artifacts", || write_artifact(artifacts, "raw.json", &raw))?;
    let elements = profiler.time("extract", || Ok(jevish::extraction::extract(&raw)))?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "elements.json", &elements)
    })?;
    let candidates = profiler.time("candidates", || {
        Ok(jevish::candidates::candidates(&elements, operation))
    })?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "candidates.json", &candidates)
    })?;
    let binding = profiler.time("bind", || {
        Ok(jevish::binding::bind(instruction, Some(operation)))
    })?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "binding.json", &binding)
    })?;
    let questions = profiler.time("questions", || {
        Ok(jevish::questions::build(&binding, Some(&candidates)))
    })?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "questions.json", &questions)
    })?;
    let decisions = profiler.time("decide", || Ok(jevish::decision::heuristic(&questions)))?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "decisions.json", &decisions)
    })?;
    let plan = profiler.time("gate", || {
        jevish::gate::build_plan(
            &questions,
            &decisions,
            &candidates,
            &binding,
            probability,
            margin,
        )
    });
    let plan = match plan {
        Ok(_) if explore.mode == ExploreMode::Always && operation == Operation::Click => {
            return explore_and_click(
                anyhow::anyhow!("GATE_NO_TARGET: target diagnostic --explore always"),
                ExploreInputs {
                    instruction,
                    binding: &binding,
                    questions: &questions,
                    candidates: &candidates,
                    probability,
                    margin,
                },
                explore,
                browser,
                artifacts,
                profiler,
            );
        }
        Ok(plan) => plan,
        // Only a rejected click target reaches exploration; a resolved target never does.
        Err(error)
            if explore.mode != ExploreMode::Off
                && operation == Operation::Click
                && jevish::explore::triggers(&error.to_string()) =>
        {
            return explore_and_click(
                error,
                ExploreInputs {
                    instruction,
                    binding: &binding,
                    questions: &questions,
                    candidates: &candidates,
                    probability,
                    margin,
                },
                explore,
                browser,
                artifacts,
                profiler,
            );
        }
        Err(error) => return Err(error),
    };
    profiler.time("artifacts", || {
        write_artifact(artifacts, "plan.json", &plan)
    })?;
    let execution = profiler.time("execute", || browser.execute(&plan));
    profiler.stages.extend(browser.take_timings());
    let execution = execution?;
    profiler.time("artifacts", || {
        write_artifact(artifacts, "execution.json", &execution)
    })?;
    Ok(execution)
}

#[derive(Clone, Copy)]
struct ExploreConfig {
    mode: ExploreMode,
    k: usize,
    timeout_ms: u64,
}

struct ExploreInputs<'a> {
    instruction: &'a str,
    binding: &'a Binding,
    questions: &'a QuestionBundle,
    candidates: &'a CandidateSet,
    probability: f64,
    margin: f64,
}

/// Exploration after a rejected click target. Either clicks the chosen link through
/// the normal gate and execute path or fails with the original gate error (blocked)
/// or an EXPLORE_* refusal. Every branch writes `explore.json`.
fn explore_and_click(
    gate_error: anyhow::Error,
    inputs: ExploreInputs,
    config: ExploreConfig,
    browser: &mut dyn BrowserBackend,
    artifacts: Option<&Path>,
    profiler: &mut Profiler,
) -> Result<ExecutionResult> {
    use jevish::explore::{LexicalDecider, PageDecider, blocked, build_pool};
    let gate_error_text = gate_error.to_string();
    let mut report = serde_json::json!({
        "trigger": gate_error_text,
        "config": {"k": config.k, "page_timeout_ms": config.timeout_ms},
    });
    let finish = |report: &serde_json::Value, profiler: &mut Profiler| {
        profiler.time("artifacts", || {
            write_artifact(artifacts, "explore.json", report)
        })
    };
    let question = inputs
        .questions
        .questions
        .iter()
        .find(|q| q.id == "target")
        .context("GATE_MISSING_QUESTION: missing target question")?;
    if let Some(block) = blocked(question, inputs.instruction, &inputs.binding.values) {
        report["blocked"] = serde_json::to_value(block)?;
        finish(&report, profiler)?;
        return Err(gate_error);
    }
    let pool = profiler.time("explore.pool", || {
        Ok(build_pool(inputs.candidates, inputs.instruction))
    })?;
    let explored: Vec<_> = pool.ranked.iter().take(config.k).cloned().collect();
    report["pool"] = serde_json::json!({
        "plain_links": pool.plain_links,
        "excluded_side_effect": pool.excluded_side_effect,
        "excluded_same_page": pool.excluded_same_page,
        "ranked_destinations": pool.ranked.len(),
        "weights": &pool.weights,
        "top": pool.ranked.iter().take(10).collect::<Vec<_>>(),
    });
    if explored.is_empty() {
        report["refusal"] = "EXPLORE_NONE".into();
        finish(&report, profiler)?;
        anyhow::bail!(
            "EXPLORE_NONE: no plain link matches the instruction (after {gate_error_text})"
        )
    }
    let urls: Vec<String> = explored.iter().map(|e| e.destination.clone()).collect();
    let pages = browser.explore_pages(&urls, config.timeout_ms);
    profiler.stages.extend(browser.take_timings());
    let pages = match pages {
        Ok(pages) => pages,
        Err(error) => {
            report["refusal"] = error.to_string().into();
            finish(&report, profiler)?;
            return Err(error);
        }
    };
    let decision = profiler.time("explore.decide", || {
        Ok(LexicalDecider::default().decide(inputs.instruction, &pool.weights, &explored, &pages))
    })?;
    report["pages"] = serde_json::to_value(&pages)?;
    report["decision"] = serde_json::to_value(&decision)?;
    let Some(choice) = decision.choice else {
        let code = decision
            .refusal
            .clone()
            .unwrap_or_else(|| "EXPLORE_NONE".into());
        report["refusal"] = code.clone().into();
        finish(&report, profiler)?;
        anyhow::bail!(
            "{code}: exploration could not pick one destination (after {gate_error_text})"
        )
    };
    let entry = &explored[choice];
    report["chosen"] = serde_json::to_value(entry)?;
    // Click a link to the chosen destination through the normal gate and execute,
    // trying the next same-destination link only if the previous one is hidden.
    let mut last_error = None;
    for element_id in &entry.element_ids {
        let decisions = DecisionBundle {
            contract: CONTRACT_VERSION.into(),
            snapshot_id: inputs.questions.snapshot_id.clone(),
            engine: decision.engine.clone(),
            decisions: vec![Decision {
                question_id: "target".into(),
                choice: element_id.clone(),
                probabilities: [(element_id.clone(), 1.0)].into_iter().collect(),
            }],
        };
        let plan = profiler.time("explore.gate", || {
            jevish::gate::build_plan(
                inputs.questions,
                &decisions,
                inputs.candidates,
                inputs.binding,
                inputs.probability,
                inputs.margin,
            )
        })?;
        profiler.time("artifacts", || {
            write_artifact(artifacts, "plan.json", &plan)
        })?;
        let execution = profiler.time("execute", || browser.execute(&plan));
        profiler.stages.extend(browser.take_timings());
        match execution {
            Ok(execution) => {
                report["clicked"] = element_id.clone().into();
                finish(&report, profiler)?;
                profiler.time("artifacts", || {
                    write_artifact(artifacts, "execution.json", &execution)
                })?;
                return Ok(execution);
            }
            Err(error)
                if error
                    .to_string()
                    .starts_with("STALE_TARGET: target is hidden") =>
            {
                last_error = Some(error);
            }
            Err(error) => {
                report["execute_error"] = error.to_string().into();
                finish(&report, profiler)?;
                return Err(error);
            }
        }
    }
    let error = last_error.context("EXPLORE_NONE: chosen destination has no link")?;
    report["execute_error"] = error.to_string().into();
    finish(&report, profiler)?;
    Err(error)
}

#[cfg(unix)]
fn browser_command(command: BrowserCommand) -> Result<()> {
    use jevish::browser::{self, Request, Response};
    let (socket, request) = match command {
        BrowserCommand::Serve {
            endpoint,
            endpoint_file,
            socket,
            max_tabs,
            on_exit,
        } => {
            let endpoint = match (endpoint, endpoint_file) {
                (Some(endpoint), None) => endpoint,
                (None, Some(path)) => browser::chrome_endpoint(&path)?,
                _ => anyhow::bail!("provide exactly one browser endpoint source"),
            };
            return browser::serve(endpoint, &socket, max_tabs, on_exit);
        }
        BrowserCommand::Adapter {
            socket,
            owner,
            tab_id,
        } => {
            return output(&browser::adapter(&socket, owner, tab_id));
        }
        BrowserCommand::Create { socket, owner } => (socket, Request::Create { owner }),
        BrowserCommand::List { socket, owner } => (socket, Request::List { owner }),
        BrowserCommand::Close {
            socket,
            owner,
            tab_id,
        } => (socket, Request::Close { owner, tab_id }),
        BrowserCommand::Stop { socket } => (socket, Request::Stop {}),
    };
    match browser::request(&socket, &request)? {
        Response::Created { tab_id } => output(&serde_json::json!({"tab_id":tab_id})),
        Response::Tabs(tabs) => output(&tabs),
        Response::Closed => output(&serde_json::json!({"closed":true})),
        Response::Stopping => output(&serde_json::json!({"stopping":true})),
        Response::Error { code, message } => anyhow::bail!("{code}: {message}"),
        Response::Adapter(_) => anyhow::bail!("unexpected browser response kind"),
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        #[cfg(unix)]
        Command::Browser { command } => browser_command(command),
        Command::Snapshot {
            backend: kind,
            endpoint,
            adapter,
            adapter_args,
        } => output(&backend(kind, endpoint, adapter, adapter_args)?.snapshot()?),
        Command::Extract { input } => output(&jevish::extraction::extract(&read(&input)?)),
        Command::Candidates { input, operation } => {
            output(&jevish::candidates::candidates(&read(&input)?, operation))
        }
        Command::Bind {
            instruction,
            operation,
        } => output(&jevish::binding::bind(&instruction, operation)),
        Command::Questions {
            binding,
            candidates,
        } => {
            let binding: Binding = read(&binding)?;
            let candidates: Option<CandidateSet> =
                candidates.map(|path| read(&path)).transpose()?;
            output(&jevish::questions::build(&binding, candidates.as_ref()))
        }
        Command::Decide { questions } => output(&jevish::decision::heuristic(&read(&questions)?)),
        Command::Gate {
            questions,
            decisions,
            candidates,
            binding,
            probability,
            margin,
        } => output(&jevish::gate::build_plan(
            &read(&questions)?,
            &read(&decisions)?,
            &read(&candidates)?,
            &read(&binding)?,
            probability,
            margin,
        )?),
        Command::Explore {
            binding,
            candidates,
            backend: kind,
            endpoint,
            adapter,
            k,
            timeout_ms,
            adapter_args,
        } => {
            let binding: Binding = read(&binding)?;
            let candidates: CandidateSet = read(&candidates)?;
            let selected = jevish::explore_model::prepare(&binding, &candidates, k as usize)?;
            let mut browser = backend(kind, endpoint, adapter, adapter_args)?;
            let current = browser.snapshot()?;
            jevish::backend::cdp::check_document(&current.document, &candidates.document)?;
            let fresh = jevish::extraction::extract(&current);
            for candidate in &selected.candidates {
                let node = candidate
                    .backend_node_id
                    .context("STALE_TARGET: target has no DOM identity")?;
                if jevish::backend::cdp::check_target(&fresh.elements, node, &candidate.fingerprint)
                    != jevish::backend::cdp::TargetCheck::Same
                {
                    anyhow::bail!("STALE_TARGET: target changed before exploration")
                }
            }
            let urls = selected
                .candidates
                .iter()
                .map(|candidate| {
                    candidate
                        .url
                        .as_deref()
                        .and_then(jevish::decision::link_destination_key)
                        .context("EXPLORE_INVALID_REQUEST: target has no destination")
                })
                .collect::<Result<Vec<_>>>()?;
            let pages = browser.explore_pages(&urls, timeout_ms)?;
            output(&jevish::explore_model::build_request(
                binding, candidates, pages,
            )?)
        }
        Command::ExploreGate { request, decisions } => output(&jevish::explore_model::build_plan(
            &read(&request)?,
            &read(&decisions)?,
        )?),
        Command::Run {
            instruction,
            operation,
            backend: kind,
            endpoint,
            adapter,
            probability,
            margin,
            artifacts,
            profile,
            freshness,
            explore,
            explore_k,
            explore_timeout_ms,
            adapter_args,
        } => {
            let explore = ExploreConfig {
                mode: explore,
                k: explore_k as usize,
                timeout_ms: explore_timeout_ms,
            };
            let total = Instant::now();
            let mut profiler = Profiler { stages: Vec::new() };
            let mut browser = profiler.time("connect", || {
                backend_with(kind, endpoint, adapter, adapter_args, freshness)
            })?;
            let result = run(
                &instruction,
                operation,
                browser.as_mut(),
                probability,
                margin,
                artifacts.as_deref(),
                &mut profiler,
                explore,
            );
            if let Some(path) = profile {
                profiler.stages.push(StageTiming {
                    stage: "total".into(),
                    ms: total.elapsed().as_secs_f64() * 1000.0,
                });
                fs::write(
                    &path,
                    serde_json::to_vec_pretty(&serde_json::json!({
                        "ok": result.is_ok(),
                        "stages": profiler.stages,
                    }))?,
                )?;
            }
            output(&result?)
        }
        Command::Execute {
            plan,
            freshness,
            backend: kind,
            endpoint,
            adapter,
            adapter_args,
        } => output(
            &backend_with(kind, endpoint, adapter, adapter_args, freshness)?
                .execute(&read(&plan)?)?,
        ),
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;
    use jevish::explore::PageSummary;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn exploration_requires_explicit_opt_in() {
        let cli =
            Cli::try_parse_from(["jevish", "run", "click Docs", "--operation", "click"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                explore: ExploreMode::Off,
                ..
            }
        ));
    }

    /// Fake browser: a fixed page, counts exploration calls and records the click.
    struct Fake {
        nodes: Vec<RawNode>,
        explore_calls: Rc<Cell<usize>>,
        clicked: Rc<Cell<Option<i64>>>,
        pages: Vec<(&'static str, &'static str)>,
    }

    fn doc() -> DocumentIdentity {
        DocumentIdentity {
            url: "https://site.test/".into(),
            title: "Home".into(),
            context_id: "f".into(),
            revision: "r".into(),
        }
    }

    fn link(id: i64, name: &str, url: &str) -> RawNode {
        RawNode {
            node_id: id.to_string(),
            parent_id: Some("1".into()),
            backend_node_id: Some(id),
            ignored: false,
            role: "link".into(),
            name: name.into(),
            description: String::new(),
            value: String::new(),
            properties: [(
                "url".to_string(),
                serde_json::json!({"type": "string", "value": url}),
            )]
            .into_iter()
            .collect(),
        }
    }

    impl BrowserBackend for Fake {
        fn snapshot(&mut self) -> Result<RawSnapshot> {
            let mut nodes = vec![RawNode {
                node_id: "1".into(),
                parent_id: None,
                backend_node_id: Some(1),
                ignored: false,
                role: "navigation".into(),
                name: String::new(),
                description: String::new(),
                value: String::new(),
                properties: Default::default(),
            }];
            nodes.extend(self.nodes.clone());
            Ok(RawSnapshot {
                contract: CONTRACT_VERSION.into(),
                backend: "fake".into(),
                snapshot_id: "s".into(),
                document: doc(),
                captured_at_ms: 0,
                nodes,
            })
        }
        fn execute(&mut self, plan: &ActionPlan) -> Result<ExecutionResult> {
            self.clicked
                .set(plan.target.as_ref().and_then(|t| t.backend_node_id));
            Ok(ExecutionResult {
                contract: CONTRACT_VERSION.into(),
                status: "executed".into(),
                operation: plan.operation,
                target_id: plan.target.as_ref().map(|t| t.element_id.clone()),
                result: None,
                document: doc(),
            })
        }
        fn explore_pages(&mut self, urls: &[String], _: u64) -> Result<Vec<PageSummary>> {
            self.explore_calls.set(self.explore_calls.get() + 1);
            Ok(urls
                .iter()
                .map(|u| {
                    let (title, h1) = self
                        .pages
                        .iter()
                        .find(|(url, _)| url == u)
                        .map(|(_, t)| (*t, *t))
                        .unwrap_or(("Other", "Other"));
                    PageSummary {
                        requested: u.clone(),
                        url: u.clone(),
                        title: title.into(),
                        h1: vec![h1.into()],
                        status: "ok".into(),
                        ..Default::default()
                    }
                })
                .collect())
        }
    }

    fn page_links() -> Vec<RawNode> {
        vec![
            link(10, "Docs", "https://docs.site.test/"),
            link(11, "Docs", "https://site.test/doc/"),
            link(12, "Downloads", "https://site.test/downloads/"),
            link(13, "Learn", "https://site.test/tutorial/"),
            link(14, "Blog", "https://site.test/blog/"),
            link(15, "Sign out", "https://site.test/logout"),
        ]
    }

    fn go(
        instruction: &str,
        mode: ExploreMode,
    ) -> (Result<ExecutionResult>, usize, Option<i64>, Vec<String>) {
        let calls = Rc::new(Cell::new(0));
        let clicked = Rc::new(Cell::new(None));
        let mut fake = Fake {
            nodes: page_links(),
            explore_calls: calls.clone(),
            clicked: clicked.clone(),
            pages: vec![
                ("https://site.test/tutorial/", "The tutorial for beginners"),
                ("https://site.test/blog/", "Blog news"),
            ],
        };
        let mut profiler = Profiler { stages: Vec::new() };
        let result = run(
            instruction,
            Operation::Click,
            &mut fake,
            0.8,
            0.2,
            None,
            &mut profiler,
            ExploreConfig {
                mode,
                k: 3,
                timeout_ms: 1000,
            },
        );
        let stages = profiler.stages.into_iter().map(|s| s.stage).collect();
        (result, calls.get(), clicked.get(), stages)
    }

    #[test]
    fn resolved_target_never_explores_and_runs_v2_stages_only() {
        let v2_stages = [
            "snapshot",
            "artifacts",
            "extract",
            "candidates",
            "bind",
            "questions",
            "decide",
            "gate",
            "execute",
        ];
        for mode in [ExploreMode::Auto, ExploreMode::Off] {
            let (result, calls, clicked, stages) = go("click the \"Downloads\" link", mode);
            assert!(result.is_ok());
            assert_eq!(calls, 0);
            assert_eq!(clicked, Some(12));
            assert!(
                stages.iter().all(|s| v2_stages.contains(&s.as_str())),
                "{stages:?}"
            );
        }
    }

    #[test]
    fn dup_diff_refuses_without_exploring() {
        for instruction in ["click the \"Docs\" link", "open the docs"] {
            let (result, calls, clicked, _) = go(instruction, ExploreMode::Auto);
            let error = result.expect_err("dup-diff must refuse").to_string();
            assert!(error.starts_with("GATE_NO_TARGET"), "{error}");
            assert_eq!(calls, 0, "{instruction}");
            assert_eq!(clicked, None);
        }
    }

    #[test]
    fn unresolved_instruction_explores_and_clicks_through_gate() {
        let (result, calls, clicked, stages) =
            go("open the tutorial for beginners", ExploreMode::Auto);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, 1);
        assert_eq!(clicked, Some(13));
        assert!(stages.contains(&"explore.gate".to_string()));
        let (result, calls, clicked, _) = go("open the tutorial for beginners", ExploreMode::Off);
        assert!(result.unwrap_err().to_string().starts_with("GATE_"));
        assert_eq!((calls, clicked), (0, None));
    }

    #[test]
    fn unmatched_instruction_refuses_without_clicking() {
        let (result, _, clicked, _) = go("open the quarterly earnings report", ExploreMode::Auto);
        assert!(result.unwrap_err().to_string().starts_with("EXPLORE_NONE"));
        assert_eq!(clicked, None);
    }
}
