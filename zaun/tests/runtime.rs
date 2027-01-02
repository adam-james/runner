//! Build fixtures first; see docs/development.md.
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zaun::reviewer::Terminal as Asking;
use zaun::{
    client::Client,
    db::{Database, Run},
    service::{WasmExecutor, worker},
};

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_tool_timeout(1)
    }

    fn with_tool_timeout(tool_timeout: u64) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let target = if target.is_absolute() {
            target
        } else {
            root.join(target)
        }
        .join("wasm32-wasip2/debug");
        for name in ["test_provider", "test_tool"] {
            assert!(
                target.join(format!("{name}.wasm")).exists(),
                "build WASM fixtures first; see docs/development.md"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::fs::write(tools.join("allowed.txt"), "allowed").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", tools.join("escape")).unwrap();
        let config = dir.path().join("zaun.toml");
        let quote = |path: PathBuf| serde_json::to_string(path.to_str().unwrap()).unwrap();
        std::fs::write(
            &config,
            format!(
                r#"
[providers.fixture]
path = {}
model = "fixture"
allowed_hosts = ["fixture.invalid"]
headers = {{ x-api-key = {{ value = "host-only-fixture-key", hosts = ["fixture.invalid"] }} }}
[tools.fixture]
path = {}
dir = {}
timeout_secs = {tool_timeout}
fresh_per_call = true
[agents.default]
provider = "fixture"
tools = ["fixture"]
[agents.notools]
provider = "fixture"
model = "fixture-small"
system_prompt = "Answer without tools."
[agents.limited]
provider = "fixture"
tools = ["fixture"]
max_tokens = 99
max_model_calls = 1
"#,
                quote(target.join("test_provider.wasm")),
                quote(target.join("test_tool.wasm")),
                quote(tools),
            ),
        )
        .unwrap();
        Self { dir, config }
    }

    async fn runtime(&self) -> TestRuntime {
        TestRuntime {
            host: host::Runtime::new(self.config.to_str().unwrap())
                .await
                .unwrap(),
            transcripts: Arc::default(),
        }
    }
}

/// The runtime, keeping each session's transcript between turns in memory
/// the way the service keeps it in SQLite. Clones share both.
#[derive(Clone)]
struct TestRuntime {
    host: host::Runtime,
    transcripts: Arc<Mutex<std::collections::HashMap<String, String>>>,
}

impl TestRuntime {
    async fn run_turn(
        &self,
        agent: &str,
        session: &str,
        prompt: &str,
        events: host::EventSink,
    ) -> anyhow::Result<()> {
        let transcript = self.transcripts.lock().unwrap().get(session).cloned();
        let transcript = self
            .host
            .run_turn(agent, session, transcript.as_deref(), prompt, events)
            .await?;
        self.transcripts
            .lock()
            .unwrap()
            .insert(session.to_string(), transcript);
        Ok(())
    }

    fn agents(&self) -> Vec<host::AgentInfo> {
        self.host.agents()
    }
}

#[test]
fn init_needs_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("init")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not a terminal"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn real_components_stream_save_resume_and_enforce_capabilities() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = events.clone();
    let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
    runtime
        .run_turn("default", "conversation", "hello", sink.clone())
        .await
        .unwrap();
    runtime
        .run_turn("default", "conversation", "again", sink.clone())
        .await
        .unwrap();
    runtime
        .run_turn("default", "other", "separate", sink.clone())
        .await
        .unwrap();
    let output: String = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert_eq!(output, "turn 1: helloturn 2: againturn 1: separate");
    assert!(events.lock().unwrap().iter().any(|e| e["kind"] == "usage"));
    // Saving is the service's job, committed with the run's completion.
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "turn_saved")
    );
    events.lock().unwrap().clear();
    runtime
        .run_turn("default", "probe", "tool:probe", sink)
        .await
        .unwrap();
    let events = events.lock().unwrap();
    let text: String = events.iter().filter_map(|e| e["text"].as_str()).collect();
    let probe: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        probe,
        json!({"env_count":0,"inside_read":true,"outside_read":false,
        "parent_read":false,"symlink_read":false,"write":false,"socket":false})
    );
    assert!(events.iter().any(|e| e["kind"] == "tool_started"));
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "tool_finished" && e["ok"] == true)
    );
    assert!(
        !serde_json::to_string(&*events)
            .unwrap()
            .contains("host-only-fixture-key")
    );
    assert!(!fixture.dir.path().join("tools/changed.txt").exists());
    // Sockets aren't linked: the attempt is refused like before, but now the
    // trail says so, and the tool carries on.
    let denied: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "audit" && e["action"] == "capability.denied")
        .collect();
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(
        denied[0]["interface"],
        "wasi:sockets/tcp-create-socket@0.2.12"
    );
    assert_eq!(denied[0]["function"], "create-tcp-socket");
    assert_eq!(
        (
            denied[0]["decision"].as_str(),
            denied[0]["outcome"].as_str()
        ),
        (Some("denied"), Some("refused"))
    );
    assert_eq!(denied[0]["component"]["name"], "fixture");
    // The dir is mounted read-only: the probe's `..` escape, its symlink
    // escape and its write are refused by wasmtime and recorded, without
    // their paths. Reading /etc/passwd stays inside the dir and just finds
    // nothing, an ordinary error.
    let refused: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "audit" && e["action"] == "filesystem.denied")
        .collect();
    let refusals: Vec<_> = refused
        .iter()
        .map(|record| {
            assert_eq!(record["decision"], "denied");
            (
                record["operation"].as_str().unwrap(),
                record["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        refusals,
        [
            ("read", "outside_dir"),
            ("read", "outside_dir"),
            ("write", "read_only"),
        ],
        "{refused:?}"
    );
    let text = serde_json::to_string(&refused).unwrap();
    for path in ["passwd", "escape", "changed.txt"] {
        assert!(!text.contains(path), "{text}");
    }
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_tool_with_no_dir_asking_for_files_is_recorded() {
    let fixture = Fixture::new();
    // The fixture tool again, with nothing mounted.
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let tool = config
        .lines()
        .skip_while(|line| *line != "[tools.fixture]")
        .nth(1)
        .unwrap()
        .to_string();
    std::fs::write(
        &fixture.config,
        format!("{config}\n[tools.nodir]\n{tool}\n[agents.nodir]\nprovider = \"fixture\"\ntools = [\"nodir\"]\n"),
    )
    .unwrap();
    let runtime = fixture.runtime().await;
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = events.clone();
    let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
    runtime
        .run_turn("nodir", "nodir", "named-tool:nodir:read-allowed", sink)
        .await
        .unwrap();
    let events = events.lock().unwrap();
    // With nothing mounted the read fails inside the guest, so asking for
    // directories is the only sign it tried.
    let denied: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "audit" && e["decision"] == "denied")
        .collect();
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(
        (
            denied[0]["action"].as_str(),
            denied[0]["interface"].as_str(),
            denied[0]["function"].as_str(),
            denied[0]["outcome"].as_str(),
        ),
        (
            Some("capability.denied"),
            Some("wasi:filesystem/preopens@0.2.12"),
            Some("get-directories"),
            Some("refused"),
        )
    );
    let finished = events
        .iter()
        .find(|e| e["kind"] == "tool_finished")
        .unwrap();
    assert_eq!(finished["denied"], 1);
    assert_eq!(finished["denials"], serde_json::json!(["access to files"]));
}

async fn wait(db: &Database, id: &str, state: &str) -> Run {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = db.run(id).unwrap().unwrap();
            if run.status == state {
                break run;
            }
            if run.terminal() {
                panic!("unexpected terminal run: {run:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waiting for {state}: {:?}", db.run(id)))
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_wasm_executor_snapshot_keeps_its_pin_across_reload() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    use zaun::service::{CurrentRuntime, Executor, Reloader, Service};

    let fixture = Fixture::new();
    let runtime = fixture.runtime().await.host;
    let current = CurrentRuntime::new(runtime.clone());
    let live = WasmExecutor::with_current(current.clone());
    let approved = live.pin("notools").unwrap();
    let snapshot = live.snapshot();

    let data = tempfile::tempdir().unwrap();
    let db = Database::open(&data.path().join("state.sqlite3")).unwrap();
    let service = Service::new(db, "test".into(), runtime.agents())
        .with_versions(runtime.agent_versions())
        .with_reloader(Reloader::new(
            fixture.config.to_str().unwrap(),
            data.path(),
            current,
        ));
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replace("fixture-small", "fixture-large"),
    )
    .unwrap();
    let request = Request::post("/v1/config/reload")
        .header("authorization", "Bearer test")
        .body(Body::empty())
        .unwrap();
    let response = service.router().oneshot(request).await.unwrap();
    assert!(response.status().is_success());
    assert_ne!(live.pin("notools").unwrap(), approved);
    assert_eq!(snapshot.pin("notools").unwrap(), approved);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn configured_tools_are_listed_for_search_with_their_own_words() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let tools = host::review::tools(&config).await.unwrap();
    let [tool] = &tools[..] else {
        panic!("{tools:?}");
    };
    assert_eq!(tool.name, "fixture");
    assert_eq!(tool.description.as_deref(), Some("runtime fixture"));
    let access = tool.capabilities.as_ref().unwrap().summary();
    let reads = format!("reads {}", fixture.dir.path().join("tools").display());
    assert!(access.contains(&reads), "{access}");
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_runs_summary_says_what_it_was_allowed() {
    let fixture = Fixture::new();
    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let stop = CancellationToken::new();
    let runtime = fixture.runtime().await.host;
    let task = tokio::spawn(worker(
        db.clone(),
        Arc::new(WasmExecutor::new(runtime)),
        1,
        stop.clone(),
    ));
    let run = db
        .submit(None, "default".into(), "hello".into(), 30)
        .unwrap();
    wait(&db, &run.id, "completed").await;

    let grant = format!(
        r#"agent default: tool "fixture": no network access; reads {}"#,
        fixture.dir.path().join("tools").display()
    );
    let summary = db.summary(&run.id).unwrap().unwrap();
    let lines: Vec<_> = summary.grants.iter().map(|g| g.line()).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with(r#"agent default: provider "fixture": "#));
    assert_eq!(lines[1], grant);
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn agent_versions_record_what_each_run_was_allowed() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await.host;
    let version = runtime.agent_version("default").unwrap();
    // The same config and components always give the same version.
    assert_eq!(
        fixture.runtime().await.host.agent_version("default"),
        Some(version.clone())
    );
    assert!(version.id.starts_with("sha256:"));
    let definition = &version.definition;
    assert_eq!(definition["model"], "fixture");
    assert_eq!(definition["tools"][0]["name"], "fixture");
    assert!(
        definition["tools"][0]["digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert_eq!(definition["tools"][0]["timeout_secs"], 1);
    assert_eq!(
        definition["provider"]["headers"],
        serde_json::json!([{"name":"x-api-key", "hosts":["fixture.invalid"]}])
    );
    let notools = runtime.agent_version("notools").unwrap();
    for text in [definition.to_string(), notools.definition.to_string()] {
        assert!(!text.contains("host-only-fixture-key"), "{text}");
        // Its system prompt only as a hash.
        assert!(!text.contains("Answer without tools"), "{text}");
    }
    assert_ne!(notools.id, version.id);

    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let run_once = async |runtime: host::Runtime| {
        let stop = CancellationToken::new();
        let task = tokio::spawn(worker(
            db.clone(),
            Arc::new(WasmExecutor::new(runtime)),
            1,
            stop.clone(),
        ));
        let run = db
            .submit(None, "default".into(), "hello".into(), 30)
            .unwrap();
        wait(&db, &run.id, "completed").await;
        stop.cancel();
        task.await.unwrap().unwrap();
        run.id
    };
    let first = run_once(runtime).await;
    assert_eq!(
        db.run_agent_version(&first).unwrap(),
        Some(version.id.clone())
    );
    let started = &db.audit(&first).unwrap()[0].data;
    assert_eq!(started["action"], "turn.started");
    assert_eq!(started["agent_version"], version.id.as_str());
    let stored = db.agent_version(&version.id).unwrap().unwrap();
    assert_eq!(stored.agent, "default");
    assert_eq!(&stored.definition, definition);
    // Versions aren't part of the run's event stream.
    assert!(
        !db.events(&first, 0)
            .unwrap()
            .iter()
            .any(|event| event.data["kind"] == "agent_version")
    );

    // A config change makes a new version; the earlier run keeps its own.
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let changed = config.replacen(
        "[agents.default]\nprovider = \"fixture\"\n",
        "[agents.default]\nprovider = \"fixture\"\nmax_model_calls = 7\n",
        1,
    );
    assert_ne!(changed, config);
    std::fs::write(&fixture.config, changed).unwrap();
    let runtime = fixture.runtime().await.host;
    let newer = runtime.agent_version("default").unwrap();
    assert_ne!(newer.id, version.id);
    assert_eq!(newer.definition["max_model_calls"], 7);
    let second = run_once(runtime).await;
    assert_eq!(db.run_agent_version(&second).unwrap(), Some(newer.id));
    assert_eq!(
        db.run_agent_version(&first).unwrap(),
        Some(version.id.clone())
    );
    assert_eq!(
        &db.agent_version(&version.id).unwrap().unwrap().definition,
        definition
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn agent_definitions_only_get_the_tools_they_name() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let access: std::collections::BTreeMap<_, _> = [(
        "fixture".to_string(),
        format!(
            "no network access; reads {}",
            fixture.dir.path().join("tools").display()
        ),
    )]
    .into();
    let version = |agent: &str| runtime.host.agent_version(agent).unwrap().id;
    assert_eq!(
        runtime.agents(),
        [
            host::AgentInfo {
                name: "default".into(),
                provider: "fixture".into(),
                model: "fixture".into(),
                tools: vec!["fixture".into()],
                max_tokens: host::DEFAULT_MAX_TOKENS,
                max_model_calls: None,
                version: version("default"),
                tool_access: access.clone(),
            },
            host::AgentInfo {
                name: "limited".into(),
                provider: "fixture".into(),
                model: "fixture".into(),
                tools: vec!["fixture".into()],
                max_tokens: 99,
                max_model_calls: Some(1),
                version: version("limited"),
                tool_access: access.clone(),
            },
            host::AgentInfo {
                name: "notools".into(),
                provider: "fixture".into(),
                model: "fixture-small".into(),
                tools: vec![],
                max_tokens: host::DEFAULT_MAX_TOKENS,
                max_model_calls: None,
                version: version("notools"),
                tool_access: Default::default(),
            },
        ]
    );
    let run = async |agent: &str| {
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = events.clone();
        let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
        runtime
            .run_turn(agent, agent, "tool:probe", sink)
            .await
            .unwrap();
        events.lock().unwrap().clone()
    };
    let default = run("default").await;
    assert!(
        default
            .iter()
            .any(|e| e["kind"] == "tool_finished" && e["ok"] == true)
    );
    let notools = run("notools").await;
    let finished = notools
        .iter()
        .find(|e| e["kind"] == "tool_finished")
        .unwrap();
    assert_eq!(finished["error"], "no such tool: fixture");
    // A definition's system prompt replaces the agent component's own.
    let system = async |agent: &str| {
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = events.clone();
        let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
        runtime
            .run_turn(agent, &format!("{agent}-system"), "system-prompt", sink)
            .await
            .unwrap();
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e["text"].as_str())
            .collect::<String>()
    };
    assert_eq!(system("notools").await, "Answer without tools.");
    assert_eq!(system("default").await, "You are a helpful assistant.");
    let error = runtime
        .run_turn("nope", "s", "hello", Arc::new(|_| {}))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("unknown agent 'nope'"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WASM fixture build"]
async fn real_provider_and_tools_are_interruptible_and_do_not_block_other_runs() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker(
        db.clone(),
        Arc::new(WasmExecutor::new(runtime.host)),
        2,
        stop.clone(),
    ));
    for prompt in ["cpu", "wait", "tool:spin", "tool:sleep"] {
        let busy = db
            .submit(None, "default".into(), prompt.into(), 10)
            .unwrap();
        wait(&db, &busy.id, "running").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let independent = db
            .submit(None, "default".into(), "independent".into(), 5)
            .unwrap();
        wait(&db, &independent.id, "completed").await;
        db.cancel(&busy.id).unwrap();
        wait(&db, &busy.id, "cancelled").await;
    }
    for prompt in ["cpu", "wait"] {
        let timed = db.submit(None, "default".into(), prompt.into(), 1).unwrap();
        assert_eq!(
            wait(&db, &timed.id, "failed").await.error.as_deref(),
            Some("run deadline exceeded")
        );
    }
    // A tool timeout becomes a tool result; the next call uses a fresh store.
    for prompt in ["tool:spin", "tool:sleep", "tool:hello"] {
        let run = db.submit(None, "default".into(), prompt.into(), 5).unwrap();
        wait(&db, &run.id, "completed").await;
        let text: String = db
            .events(&run.id, 0)
            .unwrap()
            .iter()
            .filter_map(|e| e.data["text"].as_str())
            .collect();
        if prompt == "tool:hello" {
            assert_eq!(text, "hello");
        } else {
            assert!(text.contains("timed out after 1s"), "{text}");
        }
    }
    stop.cancel();
    task.await.unwrap().unwrap();
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(fixture: &Fixture, data: &std::path::Path) -> Daemon {
    start_with(fixture, data, 1)
}

fn start_with(fixture: &Fixture, data: &std::path::Path, concurrency: usize) -> Daemon {
    Daemon(
        Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(data)
            .arg("serve")
            .arg("--config")
            .arg(&fixture.config)
            .arg("--concurrency")
            .arg(concurrency.to_string())
            .current_dir(fixture.dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    )
}

async fn connect(data: &std::path::Path) -> Client {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(client) = Client::connect(data)
                && client.runs(None).await.is_ok()
            {
                break client;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("daemon started")
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn daemon_cli_and_crash_recovery_work_end_to_end() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(&data)
        .args(["run", "hello", "--detach"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("agent default · session "), "{stderr}");
    assert!(
        stderr.contains("\nprovider fixture · model fixture · tools fixture\n"),
        "{stderr}"
    );
    client.watch(&id, 0, false).await.unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(&data)
        .args(["runs", "watch", &id, "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("completed")
    );
    let interrupted = client.submit(None, None, "wait".into(), 60).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.run(&interrupted.id).await.unwrap().status != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let queued = client
        .submit(None, None, "after restart".into(), 5)
        .await
        .unwrap();
    drop(daemon); // SIGKILL, deliberately bypassing graceful shutdown.
    let _restarted = start(&fixture, &data);
    let client = connect(&data).await;
    assert_eq!(
        client.run(&interrupted.id).await.unwrap().status,
        "interrupted"
    );
    client.watch(&queued.id, 0, false).await.unwrap();
    assert_eq!(client.run(&id).await.unwrap().status, "completed");
}

/// `zaun chat` with `input` piped in, so its output is plain text.
fn chat(data: &std::path::Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(data)
        .arg("chat")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn reconnecting_to_a_chat_replays_its_saved_turns() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    connect(&data).await;
    let first = chat(
        &data,
        &["--session", "trip"],
        "hello\ntool:probe\nfail\nagain\n",
    );
    assert!(first.contains("turn 1: hello"), "{first}");
    // Ending a chat says how to resume it, with the whole session ID.
    assert!(
        first.ends_with("\nresume with: zaun chat --session trip\n"),
        "{first}"
    );
    let resumed = chat(&data, &["--session", "trip"], "");
    let history = resumed
        .split_once("resumed session · 3 earlier turns\n")
        .unwrap_or_else(|| panic!("{resumed}"))
        .1;
    // Every saved turn in order, with its prompt; no live timings.
    let hello = history.find("> hello\nturn 1: hello").unwrap();
    let probe = history.find("> tool:probe\n").unwrap();
    let tool = history.find("⚙ fixture(probe) ✓").unwrap();
    let again = history.find("> again\nturn 3: again").unwrap();
    assert!(hello < probe && probe < tool && tool < again, "{history}");
    // The failed turn was never saved, so the model doesn't remember it either.
    assert!(!history.contains("fail"), "{history}");
    assert!(!history.contains("Thought for"), "{history}");
    // A generated session ID is printed whole on exit too.
    let fresh = chat(&data, &[], "hi\n");
    let id = fresh
        .split(" · session ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    assert_eq!(id.len(), 36, "{fresh}");
    assert!(
        fresh.ends_with(&format!("resume with: zaun chat --session {id}\n")),
        "{fresh}"
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn chat_names_its_agent_and_rejects_unknown_ones() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let created = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(&data)
        .args(["sessions", "create", "preselected", "--agent", "notools"])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session: zaun::db::Session = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(session.agent, "notools");
    assert!(client.runs(Some("preselected")).await.unwrap().is_empty());
    let resumed_empty = chat(&data, &["--session", "preselected"], "");
    assert!(resumed_empty.starts_with("zaun · agent notools · session preselected · "));
    let named = chat(&data, &["--session", "a", "--agent", "notools"], "hi\n");
    assert!(
        named.starts_with("zaun · agent notools · session a · "),
        "{named}"
    );
    // The agent's provider, model (here its own override) and tools follow.
    assert_eq!(
        named.lines().nth(1),
        Some("provider fixture · model fixture-small · tools none")
    );
    let default = chat(&data, &["--session", "b"], "");
    assert!(
        default.starts_with("zaun · agent default · session b · "),
        "{default}"
    );
    assert_eq!(
        default.lines().nth(1),
        Some("provider fixture · model fixture · tools fixture")
    );
    // Then what each tool can reach.
    assert_eq!(
        default.lines().nth(2),
        Some(
            format!(
                "  fixture: no network access; reads {}",
                fixture.dir.path().join("tools").display()
            )
            .as_str()
        )
    );
    let run = client.runs(Some("a")).await.unwrap();
    assert_eq!(run[0].agent, "notools");
    let resumed = chat(&data, &["--session", "a"], "");
    assert!(resumed.starts_with("zaun · agent notools · session a · "));
    for command in ["chat", "run"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zaun"));
        cmd.arg("--data-dir")
            .arg(&data)
            .args([command, "--session", "a", "--agent", "default"]);
        if command == "run" {
            cmd.arg("switch");
        }
        let output = cmd.stdin(Stdio::null()).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("create a new session"));
    }
    assert_eq!(client.runs(Some("a")).await.unwrap().len(), 1);

    let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(&data)
        .args(["chat", "--session", "c", "--agent", "nope"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("unknown agent 'nope'; the daemon has: default, limited, notools"),
        "{stderr}"
    );
    // Rejected before the chat started, so no session was made for it.
    let sessions = client.sessions().await.unwrap();
    assert!(!sessions.iter().any(|session| session.id == "c"));
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn capabilities_come_from_imports_and_config_without_secrets() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let capabilities = runtime.host.capabilities();
    let names: Vec<_> = capabilities
        .iter()
        .map(|caps| (caps.kind, caps.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            (host::inspect::ComponentKind::Provider, "fixture"),
            (host::inspect::ComponentKind::Tool, "fixture"),
        ]
    );
    // The fixture provider answers without HTTP, so its allowed host and
    // header give it nothing; imports, not just config, decide that.
    let provider = &capabilities[0];
    assert!(
        provider
            .imports
            .contains(&"local:agent/messages@0.1.0".to_string()),
        "{:?}",
        provider.imports
    );
    assert!(!provider.has_network());
    assert_eq!(
        provider.summary(),
        "no network access (hosts are allowed, but it doesn't import wasi:http); \
         no filesystem access"
    );
    let tool = &capabilities[1];
    assert!(!tool.imports.is_empty());
    assert_eq!(tool.timeout_secs, Some(1));
    assert!(tool.fresh_per_call);

    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    connect(&data).await;
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(&data)
            .args(args)
            .output()
            .unwrap()
    };
    let output = cli(&["providers", "inspect", "fixture"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("provider fixture\n"), "{text}");
    assert!(
        text.contains("x-api-key → fixture.invalid (value kept by the host)"),
        "{text}"
    );
    let json = cli(&["providers", "inspect", "fixture", "--json"]);
    assert!(json.status.success());
    let json = String::from_utf8(json.stdout).unwrap();
    for output in [&text, &json] {
        assert!(!output.contains("host-only-fixture-key"), "{output}");
    }
    let list = String::from_utf8(cli(&["tools", "list"]).stdout).unwrap();
    assert!(
        list.starts_with("fixture  no network access; reads "),
        "{list}"
    );
    let tool = String::from_utf8(cli(&["tools", "inspect", "fixture"]).stdout).unwrap();
    assert!(
        tool.contains(&format!(
            "limits     timeout 1s · memory {} MiB (default) · fresh instance per call",
            host::DEFAULT_MAX_MEMORY_MB
        )),
        "{tool}"
    );
    let unknown = cli(&["tools", "inspect", "nope"]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8(unknown.stderr)
            .unwrap()
            .contains("unknown tool 'nope'; the daemon has: fixture")
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn ctrl_c_at_the_prompt_ends_the_chat() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    connect(&data).await;
    // Stdin stays open with nothing typed, like a terminal waiting at the prompt.
    let mut child = Command::new(env!("CARGO_BIN_EXE_zaun"))
        .arg("--data-dir")
        .arg(&data)
        .args(["chat", "--session", "interrupted"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take();
    // Wait for the prompt, so the chat is reading stdin and handling Ctrl-C.
    let mut stdout = child.stdout.take().unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("> ") {
        let mut byte = [0];
        std::io::Read::read_exact(&mut stdout, &mut byte).unwrap();
        seen.push(byte[0]);
    }
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exited = tokio::task::spawn_blocking(move || {
        for _ in 0..50 {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        child.kill().unwrap();
        None
    })
    .await
    .unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(
        exited.is_some(),
        "chat didn't exit within 5s of Ctrl-C: {rest}"
    );
    assert!(
        rest.contains("resume with: zaun chat --session interrupted"),
        "{rest}"
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn agent_limits_cap_reply_tokens_and_model_calls() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let turn = async |agent: &str, session: &str, prompt: &str| {
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = events.clone();
        let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
        let result = runtime.run_turn(agent, session, prompt, sink).await;
        (result, events.lock().unwrap().clone())
    };
    let text =
        |events: &[Value]| -> String { events.iter().filter_map(|e| e["text"].as_str()).collect() };
    // The provider is asked for the agent's own token limit, and usage reports it.
    let (result, events) = turn("limited", "tokens", "max-tokens").await;
    result.unwrap();
    assert_eq!(text(&events), "99");
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "usage" && e["max_tokens"] == 99)
    );
    let (result, events) = turn("default", "default-tokens", "max-tokens").await;
    result.unwrap();
    assert_eq!(text(&events), host::DEFAULT_MAX_TOKENS.to_string());

    // A tool call needs a second model call, which `limited` doesn't allow.
    let (result, events) = turn("limited", "calls", "tool:probe").await;
    let error = result.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<host::TurnFailed>()
            .map(|e| e.0.as_str()),
        Some("stopped after 1 model call without a final reply, so this turn wasn't saved")
    );
    // The requested tool still ran; the turn just wasn't saved.
    assert!(events.iter().any(|e| e["kind"] == "tool_finished"));
    assert!(!events.iter().any(|e| e["kind"] == "turn_saved"));
    let (result, _) = turn("default", "calls-default", "tool:probe").await;
    result.unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn failed_turns_explain_why_without_leaking_credentials() {
    let fixture = Fixture::new();
    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker(
        db.clone(),
        Arc::new(WasmExecutor::new(fixture.runtime().await.host)),
        1,
        stop.clone(),
    ));
    for (prompt, error) in [
        ("api-error", "API error 401: invalid x-api-key [redacted]"),
        (
            "cutoff",
            "reply cut off: hit the 16384 token limit, so this turn wasn't saved",
        ),
        ("fail", "internal error: fixture failure"),
    ] {
        let run = db.submit(None, "default".into(), prompt.into(), 5).unwrap();
        assert_eq!(
            wait(&db, &run.id, "failed").await.error.as_deref(),
            Some(error)
        );
        assert!(
            !db.events(&run.id, 0)
                .unwrap()
                .iter()
                .any(|event| event.data["kind"] == "turn_saved")
        );
    }
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn run_deadline_preempts_a_longer_cpu_bound_tool_timeout() {
    let fixture = Fixture::with_tool_timeout(60);
    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker(
        db.clone(),
        Arc::new(WasmExecutor::new(fixture.runtime().await.host)),
        1,
        stop.clone(),
    ));
    let run = db
        .submit(None, "default".into(), "tool:spin".into(), 1)
        .unwrap();
    assert_eq!(
        wait(&db, &run.id, "failed").await.error.as_deref(),
        Some("run deadline exceeded")
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn an_unreadable_transcript_fails_the_turn_without_details() {
    let fixture = Fixture::new();
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = events.clone();
    let sink: host::EventSink = Arc::new(move |event| captured.lock().unwrap().push(event));
    let error = fixture
        .runtime()
        .await
        .host
        .run_turn(
            "default",
            "corrupt",
            Some("not a transcript"),
            "hello",
            sink,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<host::TurnFailed>()
            .map(|e| e.0.as_str()),
        Some("could not load this session's history"),
        "{error:#}"
    );
    // Given up before the model was called.
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn include_date_starts_each_prompt_with_the_date() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    assert_eq!(
        turn_output(&runtime, "plain", "hello").await,
        "turn 1: hello"
    );
    let plain = runtime.host.agent_version("default").unwrap();
    assert!(plain.definition.get("include_date").is_none());

    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let changed = config.replacen(
        "[agents.default]\n",
        "[agents.default]\ninclude_date = true\n",
        1,
    );
    assert_ne!(changed, config);
    std::fs::write(&fixture.config, changed).unwrap();
    let runtime = fixture.runtime().await;
    let today = || chrono::Local::now().format("%A, %Y-%m-%d").to_string();
    for turn in 1..=2 {
        let before = today();
        let output = turn_output(&runtime, "dated", "hello").await;
        // Either side of midnight, should the test run across it.
        assert!(
            [before, today()]
                .iter()
                .any(|date| output == format!("turn {turn}: Today is {date}.\n\nhello")),
            "{output}"
        );
    }
    let dated = runtime.host.agent_version("default").unwrap();
    assert_eq!(dated.definition["include_date"], true);
    assert_ne!(dated.id, plain.id);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn conversations_are_kept_in_the_service_database() {
    let fixture = Fixture::new();
    let db = Database::open(&fixture.dir.path().join("state.sqlite3")).unwrap();
    let session = db
        .create_session(Some("kept".into()), "default".into())
        .unwrap()
        .id;
    let text = |run: &str| -> String {
        db.events(run, 0)
            .unwrap()
            .iter()
            .filter_map(|e| e.data["text"].as_str().map(str::to_string))
            .collect()
    };
    for (prompt, reply) in [("hello", "turn 1: hello"), ("again", "turn 2: again")] {
        // A new runtime each turn, as after a daemon restart: the history
        // comes from the database, not from memory.
        let stop = CancellationToken::new();
        let task = tokio::spawn(worker(
            db.clone(),
            Arc::new(WasmExecutor::new(fixture.runtime().await.host)),
            1,
            stop.clone(),
        ));
        let run = db
            .submit(Some(session.clone()), "default".into(), prompt.into(), 5)
            .unwrap();
        wait(&db, &run.id, "completed").await;
        assert_eq!(text(&run.id), reply);
        stop.cancel();
        task.await.unwrap().unwrap();
    }
    let transcript: Value =
        serde_json::from_str(&db.transcript(&session).unwrap().unwrap()).unwrap();
    assert_eq!(transcript.as_array().unwrap().len(), 4);
    assert_eq!(
        transcript[2],
        json!({"role":"User","content":[{"Text":"again"}]})
    );
    assert_eq!(db.transcript("never-used").unwrap(), None);
}

async fn turn_output(runtime: &TestRuntime, session: &str, prompt: &str) -> String {
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = events.clone();
    let sink: host::EventSink = Arc::new(move |event| captured.lock().unwrap().push(event));
    runtime
        .run_turn("default", session, prompt, sink)
        .await
        .unwrap();
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| event["text"].as_str())
        .collect()
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn component_state_survives_turns_and_runtime_clones_but_isolates_sessions() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("fresh_per_call = true", "fresh_per_call = false");
    std::fs::write(&fixture.config, config).unwrap();
    let runtime = fixture.runtime().await;
    assert_eq!(turn_output(&runtime, "tools", "tool:counter").await, "1");
    assert_eq!(
        turn_output(&runtime.clone(), "tools", "tool:counter").await,
        "2"
    );
    assert_eq!(
        turn_output(&runtime, "other-tools", "tool:counter").await,
        "1"
    );
    assert_eq!(
        turn_output(&runtime, "provider", "provider-counter").await,
        "1"
    );
    assert_eq!(
        turn_output(&runtime.clone(), "provider", "provider-counter").await,
        "2"
    );
    assert_eq!(
        turn_output(&runtime, "other-provider", "provider-counter").await,
        "1"
    );
    // Application errors return normally from the component and preserve its state.
    assert!(
        runtime
            .run_turn("default", "tools", "api-error", Arc::new(|_| {}))
            .await
            .is_err()
    );
    assert_eq!(turn_output(&runtime, "tools", "tool:counter").await, "3");
    assert!(
        runtime
            .run_turn("default", "provider", "api-error", Arc::new(|_| {}))
            .await
            .is_err()
    );
    assert_eq!(
        turn_output(&runtime, "provider", "provider-counter").await,
        "4"
    );
    // The runtime itself serializes same-session callers, not just the queue worker.
    let (a, b) = tokio::join!(
        turn_output(&runtime, "tools", "tool:counter"),
        turn_output(&runtime, "tools", "tool:counter"),
    );
    let mut outputs = [a, b];
    outputs.sort();
    assert_eq!(outputs, ["4", "5"]);
    // A turn with another definition doesn't reuse, or keep, this one's instances.
    runtime
        .run_turn("notools", "tools", "hello", Arc::new(|_| {}))
        .await
        .unwrap();
    assert_eq!(turn_output(&runtime, "tools", "tool:counter").await, "1");
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn fresh_per_call_tools_still_reset_while_the_provider_is_reused() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    assert_eq!(turn_output(&runtime, "fresh", "tool:counter").await, "1");
    assert_eq!(turn_output(&runtime, "fresh", "tool:counter").await, "1");
    // Each tool turn makes two provider requests, all in the same provider instance.
    assert_eq!(
        turn_output(&runtime, "fresh", "provider-counter").await,
        "5"
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn interrupted_components_are_recreated_before_reuse() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("fresh_per_call = true", "fresh_per_call = false");
    std::fs::write(&fixture.config, config).unwrap();
    let runtime = fixture.runtime().await;
    assert_eq!(turn_output(&runtime, "recover", "tool:counter").await, "1");
    assert!(
        turn_output(&runtime, "recover", "tool:spin")
            .await
            .contains("timed out")
    );
    assert_eq!(turn_output(&runtime, "recover", "tool:counter").await, "1");
    let trapped = turn_output(&runtime, "recover", "tool:trap").await;
    assert!(trapped.starts_with("error:"), "{trapped}");
    assert_eq!(turn_output(&runtime, "recover", "tool:counter").await, "1");
    assert!(
        runtime
            .run_turn("default", "recover", "provider-trap", Arc::new(|_| {}))
            .await
            .is_err()
    );
    // A provider trap resets that provider, preserving the unaffected tool.
    assert_eq!(
        turn_output(&runtime, "recover", "provider-counter").await,
        "1"
    );
    assert_eq!(turn_output(&runtime, "recover", "tool:counter").await, "2");
    // Dropping an in-flight turn discards its stores, including the busy provider.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            runtime.run_turn("default", "recover", "wait", Arc::new(|_| {}))
        )
        .await
        .is_err()
    );
    assert_eq!(
        turn_output(&runtime, "recover", "provider-counter").await,
        "1"
    );
    assert_eq!(turn_output(&runtime, "recover", "tool:counter").await, "1");
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn configured_tool_names_control_model_definitions_dispatch_and_events() {
    let fixture = Fixture::new();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    let tool_block = config
        .split_once("[tools.fixture]")
        .unwrap()
        .1
        .split_once("[agents.default]")
        .unwrap()
        .0;
    let tool = tool_block.replace("fresh_per_call = true", "fresh_per_call = false");
    let second_dir = fixture.dir.path().join("second-tool");
    std::fs::create_dir(&second_dir).unwrap();
    std::fs::write(second_dir.join("allowed.txt"), "second").unwrap();
    let second = tool.replace(
        &serde_json::to_string(fixture.dir.path().join("tools").to_str().unwrap()).unwrap(),
        &serde_json::to_string(second_dir.to_str().unwrap()).unwrap(),
    );
    let config = config
        .replace(
            &format!("[tools.fixture]{tool_block}"),
            &format!("[tools.counter_a]{tool}[tools.counter_b]{second}"),
        )
        .replace(
            "tools = [\"fixture\"]",
            "tools = [\"counter_a\", \"counter_b\"]",
        );
    std::fs::write(&fixture.config, config).unwrap();
    let runtime = fixture.runtime().await;
    // Both components still describe themselves as "fixture"; config keys win.
    assert_eq!(
        turn_output(&runtime, "aliases", "tool-names").await,
        "counter_a,counter_b"
    );
    for (prompt, expected) in [
        ("named-tool:counter_a:counter", "1"),
        ("named-tool:counter_a:counter", "2"),
        ("named-tool:counter_b:counter", "1"),
        ("named-tool:counter_a:read-allowed", "allowed"),
        ("named-tool:counter_b:read-allowed", "second"),
    ] {
        assert_eq!(turn_output(&runtime, "aliases", prompt).await, expected);
    }
    assert!(
        turn_output(&runtime, "aliases", "tool:counter")
            .await
            .contains("no such tool: fixture")
    );
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = events.clone();
    runtime
        .run_turn(
            "default",
            "aliases",
            "named-tool:counter_b:counter",
            Arc::new(move |event| captured.lock().unwrap().push(event)),
        )
        .await
        .unwrap();
    let events = events.lock().unwrap();
    for kind in ["tool_started", "tool_finished"] {
        let event = events.iter().find(|event| event["kind"] == kind).unwrap();
        assert_eq!(event["name"], "counter_b");
    }
}

mod support;

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn activity_logs_attribute_cached_components_and_concurrent_turns_without_payloads() {
    use tracing::Instrument;
    let fixture = Fixture::with_tool_timeout(10);
    let config = std::fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("fresh_per_call = true", "fresh_per_call = false");
    std::fs::write(&fixture.config, config).unwrap();
    let runtime = fixture.runtime().await;
    let capture = support::Capture::default();
    // Provider tasks run independently; a process-wide test subscriber captures
    // their records as well as parallel turns on other runtime threads.
    tracing::subscriber::set_global_default(capture.subscriber()).unwrap();
    for run in ["first", "second"] {
        turn_output(&runtime, "cached", "tool:counter")
            .instrument(tracing::info_span!("run", run))
            .await;
    }
    tokio::join!(
        turn_output(&runtime, "parallel-a", "tool:counter"),
        turn_output(&runtime, "parallel-b", "tool:counter"),
    );
    turn_output(&runtime, "private", "tool:ARGUMENT_SECRET").await;
    turn_output(&runtime, "private", "PROMPT_SECRET").await;
    turn_output(&runtime, "private", "named-tool:missing:ARGUMENT_SECRET").await;
    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        runtime.run_turn("default", "cancelled", "tool:spin", Arc::new(|_| {})),
    )
    .await;
    let logs = capture.text();
    for expected in [
        "run=\"first\"",
        "run=\"second\"",
        "session=\"parallel-a\"",
        "session=\"parallel-b\"",
        "tool=\"fixture\"",
        "outcome=\"ok\"",
        "outcome=\"error\"",
        "outcome=\"interrupted\"",
        "test_provider.wasm",
        "test_tool.wasm",
    ] {
        assert!(logs.contains(expected), "{expected}: {logs}");
    }
    // Both calls used the same cached component, with the active run as parent.
    for run in ["first", "second"] {
        assert!(
            logs.lines()
                .any(|line| line.contains(&format!("run=\"{run}\""))
                    && line.contains("tool=\"fixture\"")
                    && line.contains("activity finished")),
            "{logs}"
        );
    }
    for secret in ["ARGUMENT_SECRET", "PROMPT_SECRET", "host-only-fixture-key"] {
        assert!(!logs.contains(secret), "{logs}");
    }
}

/// A chat whose input remains open; output reads are bounded so regressions fail
/// instead of leaving a subprocess stuck waiting for input.
struct LiveChat {
    child: Option<Child>,
    input: Option<std::process::ChildStdin>,
    output: std::sync::mpsc::Receiver<u8>,
    text: Vec<u8>,
}

impl LiveChat {
    fn new(data: &std::path::Path, args: &[&str]) -> Self {
        use std::io::Read;
        let mut child = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(data)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let (send, output) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut byte = [0];
            while stdout.read_exact(&mut byte).is_ok() {
                if send.send(byte[0]).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            input,
            output,
            text: Vec::new(),
        }
    }

    fn until(&mut self, needle: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&self.text).contains(needle) {
            let byte = self
                .output
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "waiting for {needle:?}: {error}; output: {}",
                        String::from_utf8_lossy(&self.text)
                    )
                });
            self.text.push(byte);
        }
    }

    fn finish(self) -> (String, String) {
        self.finish_status(true)
    }

    fn finish_status(mut self, success: bool) -> (String, String) {
        self.input.take();
        let child = self.child.as_mut().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "chat did not exit: {}",
                String::from_utf8_lossy(&self.text)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        assert_eq!(output.status.success(), success, "{:?}", output);
        for byte in self.output.iter() {
            self.text.push(byte);
        }
        (
            String::from_utf8(std::mem::take(&mut self.text)).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }
}

impl Drop for LiveChat {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

async fn running(client: &Client, id: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.run(id).await.unwrap().status != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn chat_catches_up_pending_and_new_turns_before_accepting_input() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    client
        .create_session(Some("catch-up".into()), "default".into())
        .await
        .unwrap();
    let history = client
        .submit(Some("catch-up".into()), None, "history".into(), 30)
        .await
        .unwrap();
    client.watch(&history.id, 0, false).await.unwrap();
    let active = client
        .submit(Some("catch-up".into()), None, "wait".into(), 30)
        .await
        .unwrap();
    running(&client, &active.id).await;
    let failed = client
        .submit(Some("catch-up".into()), None, "fail".into(), 30)
        .await
        .unwrap();
    let queued = client
        .submit(Some("catch-up".into()), None, "wait".into(), 30)
        .await
        .unwrap();
    let mut chat = LiveChat::new(&data, &["chat", "--session", "catch-up"]);
    chat.until(&format!("run {} ", active.id));
    // Input written now must not submit a new turn until catch-up finishes.
    use std::io::Write;
    writeln!(chat.input.as_mut().unwrap(), "new-input").unwrap();
    assert_eq!(client.runs(Some("catch-up")).await.unwrap().len(), 4);
    client.cancel(&active.id).await.unwrap();
    chat.until(&format!("run {} ", queued.id));
    let added = client
        .submit(Some("catch-up".into()), None, "after-catch-up".into(), 30)
        .await
        .unwrap();
    client.cancel(&queued.id).await.unwrap();
    chat.until("turn 3: new-input");
    let (text, errors) = chat.finish();
    let history_pos = text.find("> history").unwrap();
    let active_pos = text.find(&format!("run {} ", active.id)).unwrap();
    let failed_pos = text.find(&format!("run {} ", failed.id)).unwrap();
    let queued_pos = text.find(&format!("run {} ", queued.id)).unwrap();
    let added_pos = text.find(&format!("run {} ", added.id)).unwrap();
    let input_pos = text.find("turn 3: new-input").unwrap();
    assert!(
        history_pos < active_pos
            && active_pos < failed_pos
            && failed_pos < queued_pos
            && queued_pos < added_pos
            && added_pos < input_pos,
        "{text}"
    );
    assert_eq!(text.matches("> history").count(), 1, "{text}");
    assert_eq!(text.matches("turn 2: after-catch-up").count(), 1, "{text}");
    assert!(errors.contains("run cancelled"), "{errors}");
    assert!(errors.contains("fixture failure"), "{errors}");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn ctrl_c_detaches_chat_and_watch_successfully_without_cancelling_work() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    client
        .create_session(Some("detach".into()), "default".into())
        .await
        .unwrap();
    let active = client
        .submit(Some("detach".into()), None, "wait".into(), 30)
        .await
        .unwrap();
    running(&client, &active.id).await;
    let queued = client
        .submit(Some("detach".into()), None, "hello".into(), 30)
        .await
        .unwrap();
    for (args, marker, id) in [
        (
            vec!["chat", "--session", "detach"],
            format!("run {} ", active.id),
            active.id.as_str(),
        ),
        (
            vec!["runs", "watch", &queued.id],
            "Queued".into(),
            queued.id.as_str(),
        ),
        (
            vec!["run", "--session", "detach", "another"],
            "Queued".into(),
            "",
        ),
    ] {
        let mut chat = LiveChat::new(&data, &args);
        chat.until(&marker);
        let status = Command::new("kill")
            .args(["-INT", &chat.child.as_ref().unwrap().id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let (text, errors) = chat.finish();
        assert!(errors.contains("detached; run "), "{errors}");
        assert!(errors.contains(id), "{errors}");
        assert!(errors.contains("zaun chat --session detach"), "{errors}");
        assert!(!errors.contains("Error:"), "{errors}");
        if args[0] == "chat" {
            assert!(
                text.ends_with("resume with: zaun chat --session detach\n"),
                "{text}"
            );
        }
    }
    assert_eq!(client.run(&active.id).await.unwrap().status, "running");
    assert_eq!(client.run(&queued.id).await.unwrap().status, "queued");
    for run in client.runs(Some("detach")).await.unwrap() {
        assert!(!run.cancel_requested);
        client.cancel(&run.id).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn connection_failure_during_catch_up_does_not_offer_an_idle_prompt() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let daemon = start(&fixture, &data);
    let client = connect(&data).await;
    client
        .create_session(Some("lost".into()), "default".into())
        .await
        .unwrap();
    let active = client
        .submit(Some("lost".into()), None, "wait".into(), 30)
        .await
        .unwrap();
    running(&client, &active.id).await;
    let mut chat = LiveChat::new(&data, &["chat", "--session", "lost"]);
    chat.until(&format!("run {} ", active.id));
    drop(daemon);
    let (text, errors) = chat.finish_status(false);
    // Only the pending turn's historical prompt was printed.
    assert_eq!(text.matches("\n> ").count(), 1, "{text}");
    assert!(errors.contains("Error:"), "{errors}");
    assert!(
        text.ends_with("resume with: zaun chat --session lost\n"),
        "{text}"
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn runs_keep_a_metadata_only_audit_trail_shown_by_the_cli() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let mut runs = Vec::new();
    for prompt in [
        "tool:probe",
        "tool:trap",
        "tool:spin",
        "named-tool:missing:{}",
    ] {
        let run = client.submit(None, None, prompt.into(), 30).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !client.run(&run.id).await.unwrap().terminal() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        runs.push(run.id);
    }
    let audit_of = |of: &str, id: &str, json: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zaun"));
        command.arg("--data-dir").arg(&data).args([of, "audit", id]);
        if json {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let audit = |id: &str, json: bool| {
        let (ok, records, warnings) = audit_of("runs", id, json);
        assert!(ok);
        (records, warnings)
    };
    let tool_call = |id: &str| -> Value {
        let (records, _) = audit(id, true);
        records
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["action"] == "tool.call")
            .unwrap()
    };

    let (records, warnings) = audit(&runs[0], true);
    assert_eq!(warnings, "", "a finished run's trail is complete");
    let records: Vec<Value> = records
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let actions: Vec<_> = records
        .iter()
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions.first(), Some(&"turn.started"));
    assert_eq!(actions.last(), Some(&"turn.finished"));
    assert!(actions.contains(&"provider.chat"));
    let sandbox = records
        .iter()
        .find(|r| r["action"] == "sandbox.create" && r["component"]["kind"] == "tool")
        .unwrap();
    assert_eq!(sandbox["dir_writable"], false);
    assert!(
        sandbox["component"]["digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    let call = records.iter().find(|r| r["action"] == "tool.call").unwrap();
    assert_eq!(call["component"]["name"], "fixture");
    assert_eq!(
        (call["decision"].as_str(), call["outcome"].as_str()),
        (Some("allowed"), Some("ok"))
    );
    assert!(
        records
            .iter()
            .all(|r| r["agent"] == "default" && r["v"] == 1)
    );

    assert_eq!(tool_call(&runs[1])["outcome"], "trap");
    assert_eq!(tool_call(&runs[2])["outcome"], "timeout");
    let missing = tool_call(&runs[3]);
    assert_eq!(missing["decision"], "denied");
    assert_eq!(missing["outcome"], "unknown_tool");
    assert_eq!(missing["component"]["kind"], "unknown");

    // The table names actions and components, and never payloads or secrets.
    let (table, _) = audit(&runs[0], false);
    assert!(
        table
            .lines()
            .any(|l| l.contains("tool.call") && l.contains("tool fixture"))
    );
    for id in &runs {
        let (records, _) = audit(id, true);
        assert!(!records.contains("host-only-fixture-key"));
        assert!(!records.contains("tool:probe"));
        assert!(!records.contains("inside_read"), "tool output stays out");
        // Nor do audit records leak into the run's own event stream.
        assert!(
            client
                .events(id)
                .await
                .unwrap()
                .iter()
                .all(|event| event.data["kind"] != "audit")
        );
    }

    // A session's trail is each of its runs' trails, a run at a time.
    let session = client
        .create_session(Some("audited".into()), "default".into())
        .await
        .unwrap()
        .id;
    let mut session_runs = Vec::new();
    for prompt in ["tool:probe", "tool:trap"] {
        let run = client
            .submit(Some(session.clone()), None, prompt.into(), 30)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !client.run(&run.id).await.unwrap().terminal() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        session_runs.push(run.id);
    }
    let (ok, records, warnings) = audit_of("sessions", &session, true);
    assert!(ok);
    assert_eq!(warnings, "", "both runs' trails are complete");
    let expected: String = session_runs.iter().map(|id| audit(id, true).0).collect();
    assert_eq!(records, expected);
    let (_, table, _) = audit_of("sessions", &session, false);
    for id in &session_runs {
        assert!(table.lines().any(|l| l == format!("run {id}")));
    }
    let (ok, _, _) = audit_of("sessions", "no-such-session", true);
    assert!(!ok);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn components_without_a_memory_cap_get_the_default_one() {
    let fixture = Fixture::new();
    let runtime = fixture.runtime().await;
    let finished = |session: &'static str, prompt: String| {
        let runtime = runtime.clone();
        async move {
            let events = Arc::new(Mutex::new(Vec::<Value>::new()));
            let captured = events.clone();
            let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
            runtime
                .run_turn("default", session, &prompt, sink)
                .await
                .unwrap();
            let events = events.lock().unwrap();
            events
                .iter()
                .find(|e| e["kind"] == "tool_finished")
                .unwrap()
                .clone()
        }
    };
    // The fixture tool sets no `max_memory_mb`.
    assert_eq!(finished("small", "tool:alloc:64".into()).await["ok"], true);
    let over = host::DEFAULT_MAX_MEMORY_MB + 64;
    assert_eq!(
        finished("large", format!("tool:alloc:{over}")).await["ok"],
        false
    );
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_schedule_pin_changes_with_its_agent_and_a_scheduled_run_executes_when_it_holds() {
    let fixture = Fixture::new();
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    let load = |prompt: &str| {
        let agent =
            format!("\n[agents.leaf]\nprovider = \"fixture\"\nsystem_prompt = \"{prompt}\"\n");
        std::fs::write(&fixture.config, original.clone() + &agent).unwrap();
        fixture.runtime()
    };
    let runtime = load("Leaf instructions.").await.host;
    let pin = runtime.pin("leaf").unwrap();
    assert_eq!(pin.keys().collect::<Vec<_>>(), ["leaf"]);
    assert_eq!(runtime.agent_version("leaf").unwrap().id, pin["leaf"]);
    let edited = load("Leaf, now with more reach.").await.host;
    let changed = edited.pin("leaf").unwrap();
    assert_eq!(host::version::changed(&pin, Some(&changed)), ["leaf"]);

    // A scheduled run whose pin holds executes like any other.
    let db = Database::open(&fixture.dir.path().join("schedules.sqlite3")).unwrap();
    db.create_schedule(
        Some("brief".into()),
        "leaf".into(),
        "hello".into(),
        "2999-01-01T00:00:00".into(),
        "UTC".into(),
        None,
        "problems".into(),
        1,
        10,
        changed.clone(),
        &[],
    )
    .unwrap();
    let pins = edited.clone();
    let run = db
        .fire_due(i64::MAX, &|agent| pins.pin(agent))
        .unwrap()
        .remove(0);
    let stop = CancellationToken::new();
    let task = tokio::spawn(worker(
        db.clone(),
        Arc::new(WasmExecutor::new(edited)),
        2,
        stop.clone(),
    ));
    let run = wait(&db, &run.id, "completed").await;
    assert_eq!(
        db.run_agent_version(&run.id).unwrap(),
        Some(changed["leaf"].clone())
    );
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn every_current_agent_version_is_readable_before_any_run_uses_it() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("versions");
    let daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let agents = client.agents().await.unwrap();
    assert!(client.runs(None).await.unwrap().is_empty());
    for agent in &agents {
        let version = client.agent_version(&agent.version).await.unwrap();
        assert_eq!(version.agent, agent.name);
        assert_eq!(version.definition["agent"], agent.name.as_str());
    }
    drop(daemon);
    // After a config edit and a restart, the new version is readable too,
    // and the old one is kept.
    let old = agents
        .iter()
        .find(|a| a.name == "default")
        .unwrap()
        .version
        .clone();
    let config = std::fs::read_to_string(&fixture.config).unwrap();
    std::fs::write(
        &fixture.config,
        config.replacen("[agents.default]", "[agents.default]\nmax_tokens = 77", 1),
    )
    .unwrap();
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let new = client
        .agents()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.name == "default")
        .unwrap()
        .version;
    assert_ne!(new, old);
    assert_eq!(
        client.agent_version(&new).await.unwrap().definition["max_tokens"],
        77
    );
    assert!(client.agent_version(&old).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_packed_tool_installs_with_only_what_was_allowed() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    let parsed: toml::Table = toml::from_str(&original).unwrap();
    let component = parsed["tools"]["fixture"]["path"].as_str().unwrap();
    let manifest = dir.join("manifest.toml");
    std::fs::write(
        &manifest,
        "allowed_hosts = [\"api.example.com\"]\ndir = \"${HOME}/notes\"\n\
         [headers.authorization]\nvalue = \"Bearer ${FORECAST_KEY}\"\nhosts = [\"api.example.com\"]\n",
    )
    .unwrap();
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("notes")).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .env("HOME", &home)
            .env_remove("ZAUN_DATA_DIR")
            .args(["tools"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };
    let packed = dir.join("packed.wasm");
    let packed = packed.to_str().unwrap();
    let (ok, text) = run(&["pack", component, manifest.to_str().unwrap(), "-o", packed]);
    assert!(ok, "{text}");
    let digest = text.split_whitespace().next().unwrap().to_string();
    let bytes = std::fs::read(packed).unwrap();
    let from = format!("{}:1.0.0", serve_registry(vec![("1.0.0", bytes)]).await);
    let config = fixture.config.to_str().unwrap();

    // Refused, leaving nothing behind.
    let wrong = "0".repeat(64);
    for (args, want) in [
        (vec!["--yes"], "--sha256"),
        (vec!["--yes", "--sha256", &wrong], "nothing was installed"),
        (vec![], "not a terminal"),
        (
            vec!["--yes", "--sha256", &digest, "--allow-env", "OTHER"],
            "no header it asks for",
        ),
    ] {
        let (ok, text) = run(&[&["add", "new", &from, "--config", config], &args[..]].concat());
        assert!(!ok && text.contains(want), "{args:?}: {text}");
        assert_eq!(std::fs::read_to_string(&fixture.config).unwrap(), original);
        assert!(!home.join(".zaun/components").exists());
    }

    let add = ["--config", config, "--yes", "--sha256", &digest];
    let (ok, text) = run(&[&["add", "bare", &from], &add[..]].concat());
    assert!(ok, "{text}");
    assert!(
        text.contains("authorization: Bearer ${FORECAST_KEY}  ->  api.example.com"),
        "{text}"
    );
    let tools = || {
        let text = std::fs::read_to_string(&fixture.config).unwrap();
        toml::from_str::<toml::Table>(&text).unwrap()["tools"].clone()
    };
    let bare = tools()["bare"].clone();
    assert_eq!(bare["sha256"].as_str(), Some(digest.as_str()));
    assert_eq!(bare["source"].as_str(), Some(from.as_str()));
    assert!(bare.get("headers").is_none() && bare.get("dir").is_none());

    // The daemon loads it, until the stored file changes.
    host::Runtime::new(config).await.unwrap();
    let stored = bare["path"].as_str().unwrap();
    std::fs::copy(component, stored).unwrap();
    let error = host::Runtime::new(config).await.err().unwrap().to_string();
    assert!(error.contains("the file changed"), "{error}");

    let allow = [
        "--allow-env",
        "FORECAST_KEY",
        "--allow-dir",
        "${HOME}/notes",
    ];
    let (ok, text) = run(&[&["add", "full", &from], &add[..], &allow[..]].concat());
    assert!(ok, "{text}");
    let full = tools()["full"].clone();
    assert_eq!(full["dir"].as_str(), Some("${HOME}/notes"));
    assert!(full["headers"].get("authorization").is_some());
    // Installing it again repaired the stored file.
    assert_eq!(
        std::fs::read(stored).unwrap(),
        std::fs::read(packed).unwrap()
    );
}

/// A registry with one tool, `t`, in these versions; returns `<registry>/t`.
async fn serve_registry(versions: Vec<(&'static str, Vec<u8>)>) -> String {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let versions = Arc::new(versions);
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let versions = versions.clone();
        async move {
            let path = uri.path();
            if path == "/v2/" {
                return StatusCode::OK.into_response();
            }
            if path == "/v2/t/tags/list" {
                let tags: Vec<_> = versions.iter().map(|(tag, _)| tag).collect();
                return axum::Json(serde_json::json!({ "name": "t", "tags": tags }))
                    .into_response();
            }
            for (tag, bytes) in versions.iter() {
                let digest = host::install::digest(bytes);
                if path == format!("/v2/t/blobs/{digest}") {
                    return bytes.clone().into_response();
                }
                if path == format!("/v2/t/manifests/{tag}") {
                    let kind = "application/vnd.oci.image.manifest.v1+json";
                    let manifest = serde_json::json!({
                        "schemaVersion": 2,
                        "mediaType": kind,
                        "config": {
                            "mediaType": "application/vnd.wasm.config.v0+json",
                            "digest": host::install::digest(b"{}"),
                            "size": 2,
                        },
                        "layers": [{
                            "mediaType": "application/wasm",
                            "digest": digest,
                            "size": bytes.len(),
                        }],
                    });
                    return ([(header::CONTENT_TYPE, kind)], manifest.to_string()).into_response();
                }
            }
            StatusCode::NOT_FOUND.into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("{address}/t")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_is_refused_unless_it_was_released_and_signed() {
    use zaun::init::{Published, download};
    let bytes = b"a provider".to_vec();
    let sha256 = host::install::digest(&bytes);
    let from = serve_registry(vec![("0.1.0", bytes)]).await;
    let refused = async |from: String, sha256: &str| {
        let sha256 = sha256.to_string();
        let error = download(&Published { from, sha256 }).await.unwrap_err();
        format!("{error:#}")
    };
    let other = host::install::digest(b"another");
    let error = refused(format!("{from}:0.1.0"), &other).await;
    assert!(error.contains("not the expected"), "{error}");
    // The right file, but nothing says who built it.
    let error = refused(format!("{from}:0.1.0"), &sha256).await;
    assert!(error.contains("no build attestation"), "{error}");
    let error = refused(format!("{from}:9.9.9"), &sha256).await;
    assert!(error.contains("9.9.9"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_tool_updates_without_getting_more_than_it_had() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    let parsed: toml::Table = toml::from_str(&original).unwrap();
    let component = std::fs::read(parsed["tools"]["fixture"]["path"].as_str().unwrap()).unwrap();
    let version = |manifest: &str| host::install::pack(&component, manifest).unwrap();
    let secret = "[headers.authorization]\nvalue = \"Bearer ${UPDATE_KEY}\"\nhosts = [\"api.example.com\"]\n";
    let first = version(&format!("allowed_hosts = [\"api.example.com\"]\n{secret}"));
    let second = version(&format!(
        "allowed_hosts = [\"api.example.com\"]\ntimeout_secs = 60\n{secret}"
    ));
    let other_secret = version(&format!(
        "allowed_hosts = [\"api.example.com\"]\n{}",
        secret.replace("UPDATE_KEY", "OTHER_KEY")
    ));
    let third = version("allowed_hosts = [\"api.example.com\", \"more.example.com\"]\n");
    let old = serve_registry(vec![("1.0.0", first.clone())]).await;
    let new = serve_registry(vec![
        ("1.0.0", first.clone()),
        ("1.1.0", second.clone()),
        ("2.0.0-rc.1", third.clone()),
    ])
    .await;
    let wants_more = serve_registry(vec![("1.1.0", second.clone()), ("2.0.0", third)]).await;
    let wants_other =
        serve_registry(vec![("1.1.0", second.clone()), ("1.2.0", other_secret)]).await;

    let config = fixture.config.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .env("HOME", dir.join("home"))
            .env_remove("ZAUN_DATA_DIR")
            .arg("tools")
            .args(args)
            .args(["--config", config])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };
    let digest = host::install::digest(&first);
    let from = format!("{old}:1.0.0");
    let (ok, text) = run(&["add", "t", &from, "--yes", "--sha256", &digest]);
    assert!(ok, "{text}");
    let (ok, text) = run(&["update"]);
    assert!(!ok && text.contains("not a terminal"), "{text}");
    let (ok, text) = run(&["update", "--check"]);
    assert!(ok && text.contains("t 1.0.0 is the newest"), "{text}");

    let read = || std::fs::read_to_string(&fixture.config).unwrap();
    let move_to = |from: &str, to: &str| {
        std::fs::write(&fixture.config, read().replace(from, to)).unwrap();
    };
    move_to(&old, &new);
    let before = read();
    let (ok, text) = run(&["update", "--check"]);
    assert!(ok && text.contains("t 1.0.0 -> 1.1.0"), "{text}");
    // Nobody signed the first one, so nobody can be compared with.
    let (ok, text) = run(&["update", "--yes"]);
    assert!(!ok && text.contains("nobody would check"), "{text}");
    for names in [&["fixture"][..], &["missing"], &["t", "missing"]] {
        let (ok, text) = run(&[&["update", "--yes"], names].concat());
        assert!(!ok, "{text}");
    }
    assert_eq!(read(), before);

    // Accepting that takes a person, whatever is saved.
    let (ok, text) = run(&["update", "t", "--yes", "--unsigned"]);
    assert!(!ok && text.contains("cannot be used with"), "{text}");

    // Answers the questions in turn, returning them.
    let update = async |answers: &[bool]| {
        let mut asked = Vec::new();
        let update = zaun::update::Update {
            names: vec!["t".into()],
            check: false,
            yes: false,
            signer: None,
            unsigned: true,
            config: fixture.config.clone(),
            store: dir.join("components"),
            data_dir: dir.join("data"),
        };
        let result = zaun::update::update_asking(update, |question| {
            asked.push(question.trim().to_string());
            Ok(answers[asked.len() - 1])
        })
        .await;
        (result.is_ok(), asked)
    };
    // What was turned down before isn't asked about again.
    assert_eq!(
        update(&[false]).await,
        (true, vec!["Update tool 't'?".into()])
    );
    assert_eq!(read(), before);
    let signer = "github.com/o/r/.github/workflows/w.yml";
    let source = format!("source = \"{new}:1.0.0\"\n");
    move_to(&source, &format!("{source}signer = \"{signer}\"\n"));
    assert!(update(&[true]).await.0);
    let table = || toml::from_str::<toml::Table>(&read()).unwrap()["tools"]["t"].clone();
    let updated = table();
    assert_eq!(updated["source"].as_str(), Some(&*format!("{new}:1.1.0")));
    assert_eq!(
        updated["sha256"].as_str(),
        Some(&*host::install::digest(&second))
    );
    for gone in ["headers", "timeout_secs", "signer"] {
        assert!(updated.get(gone).is_none(), "{gone}");
    }
    host::Runtime::new(config).await.unwrap();

    // Another secret than the one turned down is a new question.
    move_to(&new, &wants_other);
    let before = read();
    let send = "Send OTHER_KEY to api.example.com?".to_string();
    let go = "Update tool 't'?".to_string();
    let asked = vec![send, go.clone()];
    assert_eq!(update(&[true, false]).await, (true, asked.clone()));
    assert_eq!(read(), before);
    assert_eq!(update(&[true, true]).await, (true, asked));
    assert_eq!(
        table()["headers"]["authorization"]["value"].as_str(),
        Some("Bearer ${OTHER_KEY}")
    );

    std::fs::write(&fixture.config, &before).unwrap();
    move_to(&wants_other, &wants_more);
    let asked = vec!["Let it connect to more.example.com?".to_string(), go];
    assert_eq!(update(&[false, true]).await, (true, asked));
    let hosts = table()["allowed_hosts"].as_array().unwrap().len();
    assert_eq!(hosts, 1);

    std::fs::write(&fixture.config, &before).unwrap();
    // What was turned down is only known from the file that asked for it.
    move_to(&wants_other, &wants_more);
    std::fs::write(updated["path"].as_str().unwrap(), b"changed").unwrap();
    let (ok, text) = run(&["update", "t", "--yes"]);
    assert!(!ok && text.contains("missing or changed"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_catalog_written_from_a_tool_finds_it_until_it_is_installed() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let config = fixture.config.to_str().unwrap();
    let parsed: toml::Table = toml::from_str(&std::fs::read_to_string(config).unwrap()).unwrap();
    let component = parsed["tools"]["fixture"]["path"].as_str().unwrap();
    let manifest = dir.join("manifest.toml");
    std::fs::write(&manifest, "allowed_hosts = [\"api.example.com\"]\n").unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .env("HOME", dir.join("home"))
            .env_remove("ZAUN_DATA_DIR")
            .args(["tools"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {text}{errors}");
        text
    };
    let packed = dir.join("packed.wasm");
    let packed = packed.to_str().unwrap();
    run(&["pack", component, manifest.to_str().unwrap(), "-o", packed]);
    let bytes = std::fs::read(packed).unwrap();
    let from = format!("{}:1.0.0", serve_registry(vec![("1.0.0", bytes)]).await);
    let catalog = dir.join("catalog.toml");
    let catalog = catalog.to_str().unwrap();
    run(&["catalog", "published", &from, "--catalog", catalog]);

    let search = |query: &str| -> serde_json::Value {
        let args = [
            "search",
            query,
            "--config",
            config,
            "--catalog",
            catalog,
            "--json",
        ];
        serde_json::from_str(&run(&args)).unwrap()
    };
    let found = search("published example.com");
    assert_eq!(found["installed"].as_array().unwrap().len(), 0, "{found}");
    assert_eq!(
        found["catalog"][0]["manifest"]["allowed_hosts"][0],
        "api.example.com"
    );
    assert_eq!(search("fixture")["installed"][0]["name"], "fixture");

    // The command it gives installs the tool, which then isn't offered again.
    let add = found["catalog"][0]["add"].as_str().unwrap();
    let add: Vec<_> = add.split(' ').skip(2).collect();
    run(&[&add[..], &["--config", config, "--yes"]].concat());
    let found = search("published");
    assert_eq!(found["installed"][0]["name"], "published", "{found}");
    assert_eq!(found["catalog"].as_array().unwrap().len(), 0, "{found}");
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn an_agent_is_added_only_as_reviewed_and_the_daemon_loads_it() {
    let fixture = Fixture::new();
    let config = fixture.config.to_str().unwrap();
    let original = std::fs::read_to_string(config).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .args(["agents", "add"])
            .args(args)
            .args(["--config", config])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };

    // Refused, leaving the config as it was.
    for (args, want) in [
        (vec!["helper", "--provider", "fixture"], "not a terminal"),
        (
            vec!["helper", "--provider", "fixture", "--tool", "nope", "--yes"],
            "no tool named 'nope'",
        ),
        (
            vec!["default", "--provider", "fixture", "--yes"],
            "already has an agent",
        ),
    ] {
        let (ok, text) = run(&args);
        assert!(!ok && text.contains(want), "{args:?}: {text}");
        assert_eq!(std::fs::read_to_string(config).unwrap(), original);
    }

    let (ok, text) = run(&[
        "helper",
        "--provider",
        "fixture",
        "--tool",
        "fixture",
        "--system-prompt",
        "Do file work.",
        "--yes",
    ]);
    assert!(ok, "{text}");
    assert!(
        text.contains("fixture: no network access; reads "),
        "{text}"
    );
    assert!(text.contains("In all:\n"), "{text}");
    let tools_dir = fixture.dir.path().join("tools");
    assert!(
        text.contains(&format!("Files:   reads {}", tools_dir.display())),
        "{text}"
    );

    let text = std::fs::read_to_string(config).unwrap();
    assert!(text.starts_with(&original), "{text}");
    let runtime = host::Runtime::new(config).await.unwrap();
    let helper = runtime
        .agents()
        .into_iter()
        .find(|agent| agent.name == "helper")
        .unwrap();
    assert_eq!(helper.tools, ["fixture"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn an_agent_and_its_new_tools_are_added_together_or_not_at_all() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let config = fixture.config.to_str().unwrap();
    let original = std::fs::read_to_string(config).unwrap();
    let parsed: toml::Table = toml::from_str(&original).unwrap();
    let component = std::fs::read(parsed["tools"]["fixture"]["path"].as_str().unwrap()).unwrap();
    let pack = |manifest: &str| host::install::pack(&component, manifest).unwrap();
    let one = pack("allowed_hosts = [\"one.example.com\"]\ntimeout_secs = 30\n");
    let two = pack(
        "allowed_hosts = [\"two.example.com\"]\n\
         [headers.authorization]\nvalue = \"Bearer ${TWO_KEY}\"\nhosts = [\"two.example.com\"]\n",
    );
    let (one_digest, two_digest) = (host::install::digest(&one), host::install::digest(&two));
    let one = serve_registry(vec![("1.0.0", one)]).await;
    let two = serve_registry(vec![("1.0.0", two)]).await;
    let catalog = |name: &str, two_digest: &str| {
        let path = dir.join(name);
        let entry = |name: &str, from: &str, digest: &str| {
            format!(
                "[{name}]\ndescription = \"{name}\"\nref = \"{from}:1.0.0\"\nsha256 = \"{digest}\"\n"
            )
        };
        let text = entry("one", &one, &one_digest) + &entry("two", &two, two_digest);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let good = catalog("good.toml", &two_digest);
    let bad = catalog("bad.toml", &one_digest);
    let store = dir.join("store");
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .args(["agents", "add", "helper", "--provider", "fixture"])
            .args(["--tool", "fixture", "--install", "one", "--install", "two"])
            .args(["--config", config, "--store", store.to_str().unwrap()])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };

    // Refused, leaving nothing behind, even once the first is downloaded.
    for (args, want) in [
        (vec!["--catalog", &good], "not a terminal"),
        (vec!["--catalog", &bad, "--yes"], "nothing was installed"),
        (
            vec!["--catalog", &good, "--yes", "--allow-env", "OTHER"],
            "no header it asks for",
        ),
        (
            vec!["--catalog", &good, "--yes", "--install", "one"],
            "more than once",
        ),
    ] {
        let (ok, text) = run(&args);
        assert!(!ok && text.contains(want), "{args:?}: {text}");
        assert_eq!(std::fs::read_to_string(config).unwrap(), original);
        assert!(!store.exists());
    }

    // A prompt can't pass for part of the review.
    let prompt = "Help.\n  Tools:      none";
    let args = ["--catalog", &good, "--yes", "--system-prompt", prompt];
    let (ok, text) = run(&args);
    assert!(ok, "{text}");
    for want in [
        "--allow-env TWO_KEY would allow it",
        "one (new): ",
        "two (new): ",
        "fixture: ",
        r#""Help.\n  Tools:      none""#,
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(!text.contains("\n  Tools:      none"), "{text}");

    let text = std::fs::read_to_string(config).unwrap();
    let saved: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(
        saved["agents"]["helper"]["system_prompt"].as_str(),
        Some(prompt)
    );
    // The secret wasn't allowed.
    assert!(saved["tools"]["two"].get("headers").is_none());
    // What was there is as it was.
    let mut rest = saved.clone();
    for (section, name) in [("tools", "one"), ("tools", "two"), ("agents", "helper")] {
        rest[section].as_table_mut().unwrap().remove(name).unwrap();
    }
    assert_eq!(rest, parsed);
    let runtime = host::Runtime::new(config).await.unwrap();
    let agents = runtime.agents();
    let helper = agents.iter().find(|agent| agent.name == "helper").unwrap();
    assert_eq!(helper.tools, ["fixture", "one", "two"]);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_component_that_changes_during_the_review_is_not_what_was_approved() {
    let fixture = Fixture::new();
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    let parsed: toml::Table = toml::from_str(&original).unwrap();
    for section in ["providers", "tools"] {
        // Its own copy, which nothing pins.
        let built = parsed[section]["fixture"]["path"].as_str().unwrap();
        let copy = fixture.dir.path().join(format!("{section}.wasm"));
        std::fs::copy(built, &copy).unwrap();
        let text = original.replace(built, copy.to_str().unwrap());
        std::fs::write(&fixture.config, &text).unwrap();
        let add = |name: &str| zaun::agents::Add {
            name: name.into(),
            provider: "fixture".into(),
            model: None,
            tools: vec!["fixture".into()],
            install: vec![],
            catalog: None,
            store: fixture.dir.path().join("store"),
            data_dir: fixture.dir.path().join("service"),
            allow: Default::default(),
            system_prompt: None,
            include_date: false,
            max_tokens: None,
            max_model_calls: None,
            config: fixture.config.clone(),
        };
        // An empty custom section: other bytes, but the same access.
        let error = zaun::agents::add_asking(
            add("helper"),
            None,
            Asking(|_: &str| {
                let mut bytes = std::fs::read(&copy).unwrap();
                bytes.extend([0, 2, 1, b'x']);
                std::fs::write(&copy, bytes).unwrap();
                Ok(true)
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("changed in the meantime"), "{error}");
        assert_eq!(std::fs::read_to_string(&fixture.config).unwrap(), text);

        // The changed file is fine once it's what was reviewed.
        zaun::agents::add_asking(add("helper"), None, Asking(|_: &str| Ok(true)))
            .await
            .unwrap();
        assert_ne!(std::fs::read_to_string(&fixture.config).unwrap(), text);
    }
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn a_builders_turn_starts_with_the_setup_as_it_is_now() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let dir = fixture.dir.path().join("service-builder");
    let mut text = std::fs::read_to_string(&fixture.config).unwrap();
    // As build.sh's paths are: relative to where the daemon runs.
    for section in ["providers", "tools"] {
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let path = parsed[section]["fixture"]["path"].as_str().unwrap();
        let name = format!("{section}.wasm");
        std::fs::copy(path, fixture.dir.path().join(&name)).unwrap();
        text = text.replace(path, &name);
    }
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let text = format!(
        "{text}[tools.read_setup]\npath = {}\ndir = {:?}\n\
         [agents.helper]\nprovider = \"fixture\"\ntools = [\"read_setup\"]\n",
        parsed["tools"]["fixture"]["path"], dir,
    );
    std::fs::write(&fixture.config, &text).unwrap();
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let run = |agent: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(&data)
            .args(["run", "hello", "--agent", agent])
            // Its config and components are found from anywhere.
            .current_dir("/")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };
    let file = dir.join("setup.json");

    // Only for an agent that can read it, whatever its name.
    let (ok, out) = run("default");
    assert!(ok, "{out}");
    assert!(!file.exists());
    let (ok, out) = run("helper");
    assert!(ok, "{out}");
    let summary = std::fs::read_to_string(&file).unwrap();
    assert!(summary.contains("\"notools\""), "{summary}");
    assert!(!summary.contains("host-only-fixture-key"), "{summary}");
    assert!(!summary.contains("needs_reload"), "{summary}");
    assert!(!summary.contains("problem"), "{summary}");
    // Nobody is there to review a proposal.
    let parsed: Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(parsed["can_review"], false);

    // Saved since, and not loaded yet.
    let new = format!("{text}[agents.later]\nprovider = \"fixture\"\n");
    std::fs::write(&fixture.config, new).unwrap();
    run("helper");
    let summary: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let agents = summary["agents"].as_array().unwrap();
    let later = agents.iter().find(|a| a["name"] == "later").unwrap();
    assert_eq!(later["needs_reload"], true);

    // Without a summary it could rely on, nothing is sent.
    let before = client.runs(None).await.unwrap().len();
    std::fs::write(&fixture.config, "not toml").unwrap();
    let (ok, out) = run("helper");
    assert!(!ok && out.contains("nothing was sent"), "{out}");
    assert_eq!(client.runs(None).await.unwrap().len(), before);

    // Nor if it could read something else.
    std::fs::write(&fixture.config, &text).unwrap();
    std::fs::write(dir.join("personal.txt"), "").unwrap();
    let (ok, out) = run("helper");
    assert!(!ok && out.contains("personal.txt"), "{out}");
    assert_eq!(client.runs(None).await.unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_proposed_agent_is_added_only_if_the_person_says_so() {
    use zaun::builder::{Outcome, proposals, refresh, review};
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    let dir = fixture.dir.path().join("service-builder");
    let text = std::fs::read_to_string(&fixture.config).unwrap();
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let component = parsed["tools"]["fixture"]["path"].as_str().unwrap();
    let text = format!(
        "{text}[tools.read_setup]\npath = {component:?}\ndir = {dir:?}\n\
         [tools.propose_changes]\npath = {component:?}\n\
         [agents.helper]\nprovider = \"fixture\"\n\
         tools = [\"read_setup\", \"propose_changes\"]\n",
    );
    std::fs::write(&fixture.config, &text).unwrap();
    std::fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let bytes = host::install::pack(
        &std::fs::read(component).unwrap(),
        "allowed_hosts = [\"new.example.com\"]\ntimeout_secs = 30\n",
    )
    .unwrap();
    let digest = host::install::digest(&bytes);
    let from = serve_registry(vec![("1.0.0", bytes)]).await;
    let catalog = fixture.dir.path().join("catalog.toml");
    let entry =
        format!("[new]\ndescription = \"new\"\nref = \"{from}:1.0.0\"\nsha256 = \"{digest}\"\n");
    std::fs::write(&catalog, entry).unwrap();
    let store = fixture.dir.path().join("store");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;

    assert!(!refresh(&client, "default", true).await.unwrap());
    assert!(refresh(&client, "helper", true).await.unwrap());
    let read = || -> Value {
        serde_json::from_slice(&std::fs::read(dir.join("setup.json")).unwrap()).unwrap()
    };
    assert_eq!(read()["can_review"], true);
    let tools = read()["installed_tools"].as_array().unwrap().clone();
    assert_eq!(tools.len(), 1, "{tools:?}");
    // Another client may have written it since, so it isn't taken on trust.
    std::fs::write(
        dir.join("setup.json"),
        r#"{"written_by": "zaun, for its builder agent"}"#,
    )
    .unwrap();
    refresh(&client, "helper", true).await.unwrap();
    assert_eq!(read()["can_review"], true);

    let prompt = "Help.\n  Tools:      none";
    let input = serde_json::json!({
        "name": "made", "provider": "fixture", "tools": ["fixture"], "install": ["new"],
        "system_prompt": prompt,
    });
    let run = client
        .submit(
            None,
            Some("helper".into()),
            format!("named-tool:propose_changes:{input}"),
            60,
        )
        .await
        .unwrap();
    client.watch(&run.id, 0, false).await.unwrap();
    let proposed = proposals(&client.events(&run.id).await.unwrap());
    assert_eq!(proposed.len(), 1);
    let saved = || std::fs::read_to_string(&fixture.config).unwrap();
    // Proposing changed nothing.
    assert_eq!(saved(), text);

    let proposal = || proposed[0].clone();
    let outcome = review(
        &client,
        proposal(),
        Some(&catalog),
        &store,
        Asking(|_: &str| Ok(false)),
    );
    assert_eq!(outcome.await.unwrap(), Outcome::TurnedDown);
    assert_eq!(saved(), text);
    assert!(!store.exists());

    // Nobody is asked about one that can't be added.
    let mut unusable = proposal();
    unusable.tools = vec!["propose_changes".into()];
    let outcome = review(
        &client,
        unusable,
        Some(&catalog),
        &store,
        Asking(|_: &str| panic!("asked")),
    );
    assert!(matches!(outcome.await.unwrap(), Outcome::Unusable(why) if why.contains("only for")));

    let before = std::env::current_dir().unwrap();
    let mut asked = Vec::new();
    let outcome = review(
        &client,
        proposal(),
        Some(&catalog),
        &store,
        Asking(|question: &str| {
            asked.push(question.to_string());
            Ok(true)
        }),
    );
    assert_eq!(outcome.await.unwrap(), Outcome::Added);
    assert_eq!(asked, ["Add agent 'made' and tool 'new'?"]);
    assert_eq!(std::env::current_dir().unwrap(), before);
    let config: toml::Table = toml::from_str(&saved()).unwrap();
    let made = &config["agents"]["made"];
    assert_eq!(made["system_prompt"].as_str(), Some(prompt));
    let tools: Vec<_> = made["tools"].as_array().unwrap().iter().collect();
    assert_eq!(tools.len(), 2);
    client.reload_config().await.unwrap();
    let agents = client.agents().await.unwrap();
    assert!(agents.iter().any(|agent| agent.name == "made"));

    // Without a terminal nobody is asked, so a proposal in chat does nothing.
    let text = saved();
    let input = serde_json::json!({"name": "piped", "provider": "fixture"});
    let out = chat(
        &data,
        &["--agent", "helper"],
        &format!("named-tool:propose_changes:{input}\ny\ny\n"),
    );
    assert!(out.contains("propose_changes"), "{out}");
    assert!(!out.contains("proposes an agent"), "{out}");
    assert_eq!(saved(), text);
}

/// Chat's `>`, as a terminal gets it.
#[cfg(unix)]
const PROMPT: &str = "\x1b[36m>";

/// `zaun chat --agent helper`, or `tui`, with a terminal for its input, and for its
/// output too unless that goes to a file.
#[cfg(unix)]
struct Terminal {
    child: std::process::Child,
    keys: std::fs::File,
    output: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    /// What's been printed since the last `wait_for` found its text.
    unread: String,
}

#[cfg(unix)]
impl Terminal {
    fn chat(data: &std::path::Path, stdout: Option<std::fs::File>) -> Self {
        Self::start("chat", data, stdout)
    }

    fn start(command: &str, data: &std::path::Path, stdout: Option<std::fs::File>) -> Self {
        use rustix::pty;
        let flags = pty::OpenptFlags::RDWR | pty::OpenptFlags::NOCTTY;
        let ours = pty::openpt(flags).unwrap();
        pty::grantpt(&ours).unwrap();
        pty::unlockpt(&ours).unwrap();
        let name = pty::ptsname(&ours, Vec::new()).unwrap();
        let theirs = std::fs::File::options()
            .read(true)
            .write(true)
            .open(name.to_str().unwrap())
            .unwrap();
        let size = rustix::termios::Winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&theirs, size).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(data)
            .args([command, "--agent", "helper"])
            .stdin(theirs.try_clone().unwrap())
            .stdout(stdout.unwrap_or_else(|| theirs.try_clone().unwrap()))
            .stderr(theirs)
            .spawn()
            .unwrap();
        let keys = std::fs::File::from(ours);
        let mut screen = keys.try_clone().unwrap();
        let (send, output) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            // Ends with an error once the chat has closed its side.
            while let Ok(n) = std::io::Read::read(&mut screen, &mut bytes) {
                if n == 0 || send.send(bytes[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            keys,
            output,
            unread: String::new(),
        }
    }

    fn type_keys(&mut self, keys: &str) {
        std::io::Write::write_all(&mut self.keys, keys.as_bytes()).unwrap();
    }

    /// Returns what was printed up to and including `text`.
    async fn wait_for(&mut self, text: &str) -> String {
        loop {
            if let Some(at) = self.unread.find(text) {
                let rest = self.unread.split_off(at + text.len());
                return std::mem::replace(&mut self.unread, rest);
            }
            let more = tokio::time::timeout(Duration::from_secs(30), self.output.recv()).await;
            match more {
                Ok(Some(bytes)) => self.unread += &String::from_utf8_lossy(&bytes),
                _ => panic!("no {text:?} in: {}", self.unread),
            }
        }
    }
}

/// What a full-screen program has drawn: it sends only the cells that change.
#[cfg(unix)]
#[derive(Default)]
struct Screen {
    cells: std::collections::BTreeMap<(usize, usize), char>,
    at: (usize, usize),
    /// An escape sequence, or part of a character, still to be finished.
    partial: Vec<u8>,
}

#[cfg(unix)]
impl Screen {
    fn draw(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.partial.push(byte);
            if self.partial[0] != 0x1b {
                if let Ok(text) = std::str::from_utf8(&self.partial) {
                    let c = text.chars().next().unwrap();
                    self.partial.clear();
                    if !c.is_control() {
                        self.cells.insert(self.at, c);
                        self.at.1 += 1;
                    }
                }
                continue;
            }
            // ESC [ parameters, then a letter.
            let ends = self.partial.len() > 2 && (0x40..=0x7e).contains(&byte)
                || self.partial.len() == 2 && byte != b'[';
            if !ends {
                continue;
            }
            let sequence = String::from_utf8(std::mem::take(&mut self.partial)).unwrap();
            match byte {
                b'H' => {
                    let place = sequence[2..sequence.len() - 1].split_once(';');
                    let (row, column) = place.unwrap_or(("1", "1"));
                    self.at = (row.parse().unwrap(), column.parse().unwrap());
                }
                b'J' => self.cells.clear(),
                _ => {}
            }
        }
    }

    fn text(&self) -> String {
        let mut text = String::new();
        let mut last = (0, 0);
        for (&(row, column), c) in &self.cells {
            if row != last.0 {
                text.push('\n');
                last = (row, 0);
            }
            // Blank cells may never have been drawn.
            text.extend(std::iter::repeat_n(' ', column - last.1 - 1));
            text.push(*c);
            last.1 = column;
        }
        text
    }
}

#[cfg(unix)]
impl Terminal {
    /// Waits for `text` to be on a full-screen program's `screen`.
    async fn wait_to_see(&mut self, screen: &mut Screen, text: &str) {
        let seen = async {
            while !screen.text().contains(text) {
                screen.draw(&self.output.recv().await.expect("output"));
            }
        };
        let seen = tokio::time::timeout(Duration::from_secs(20), seen).await;
        assert!(seen.is_ok(), "no {text:?} in: {}", screen.text());
    }
}

#[cfg(unix)]
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The fixture config with `helper`, a builder whose tools are fixtures.
#[cfg(unix)]
fn with_builder(fixture: &Fixture) -> String {
    let dir = fixture.dir.path().join("service-builder");
    let text = std::fs::read_to_string(&fixture.config).unwrap();
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let component = parsed["tools"]["fixture"]["path"].as_str().unwrap();
    let text = format!(
        "{text}[tools.read_setup]\npath = {component:?}\ndir = {dir:?}\n\
         [tools.propose_changes]\npath = {component:?}\n\
         [agents.helper]\nprovider = \"fixture\"\n\
         tools = [\"read_setup\", \"propose_changes\"]\n",
    );
    std::fs::write(&fixture.config, &text).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    text
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn only_keys_typed_after_a_question_answer_it() {
    let fixture = Fixture::new();
    let original = with_builder(&fixture);
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let saved = || std::fs::read_to_string(&fixture.config).unwrap();
    let propose = |name: &str| {
        format!("named-tool:propose_changes:{{\"name\":\"{name}\",\"provider\":\"fixture\"}}\n")
    };
    let mut terminal = Terminal::chat(&data, None);
    terminal.wait_for(PROMPT).await;

    // Typed with the prompt, so before the question: part of a line, a whole
    // one, and part of one that Ctrl-D hands over early.
    for early in ["y", "y\n", "y\x04"] {
        terminal.type_keys(&(propose("early") + early));
        terminal.wait_for("Add agent 'early'? [y/N] ").await;
        terminal.type_keys("\n");
        terminal.wait_for("Not added.").await;
        terminal.wait_for(PROMPT).await;
        assert_eq!(saved(), original, "{early:?}");
    }

    // The same for loading it, typed along with the answer about adding it.
    terminal.type_keys(&propose("made"));
    terminal.wait_for("Add agent 'made'? [y/N] ").await;
    terminal.type_keys("y\ny");
    terminal.wait_for("file load too. [y/N] ").await;
    terminal.type_keys("\n");
    terminal.wait_for("Not loaded.").await;
    terminal.wait_for(PROMPT).await;
    assert!(saved().contains("[agents.made]"));
    let loaded = async |name: &str| {
        let agents = client.agents().await.unwrap();
        agents.iter().any(|agent| agent.name == name)
    };
    assert!(!loaded("made").await);

    // Answers to the questions do count.
    terminal.type_keys(&propose("later"));
    terminal.wait_for("Add agent 'later'? [y/N] ").await;
    terminal.type_keys("y\n");
    terminal.wait_for("file load too. [y/N] ").await;
    terminal.type_keys("y\n");
    terminal.wait_for("To talk to it").await;
    assert!(loaded("later").await);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn an_agent_whose_key_is_not_set_is_warned_about_and_not_loaded() {
    let fixture = Fixture::new();
    let text = with_builder(&fixture);
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    // Installed since the daemon started, without its key.
    let parsed: toml::Table = toml::from_str(&text).unwrap();
    let component = parsed["tools"]["fixture"]["path"].as_str().unwrap();
    let text = format!(
        "{text}[tools.keyed]\npath = {component:?}\nallowed_hosts = [\"fixture.invalid\"]\n\
         headers = {{ x-key = {{ value = \"${{ZAUN_TEST_UNSET}}\", hosts = [\"fixture.invalid\"] }} }}\n"
    );
    std::fs::write(&fixture.config, &text).unwrap();
    let saved = || std::fs::read_to_string(&fixture.config).unwrap();
    let mut terminal = Terminal::chat(&data, None);
    terminal.wait_for(PROMPT).await;
    let propose = "named-tool:propose_changes:\
                   {\"name\":\"made\",\"provider\":\"fixture\",\"tools\":[\"keyed\"]}\n";

    terminal.type_keys(propose);
    let shown = terminal.wait_for("Add agent 'made'? [y/N] ").await;
    let warning = "Warning: ZAUN_TEST_UNSET isn't set where the daemon runs.";
    assert!(shown.contains(warning), "{shown}");
    terminal.type_keys("n\n");
    terminal.wait_for("Not added.").await;
    terminal.wait_for(PROMPT).await;
    assert_eq!(saved(), text);

    terminal.type_keys(propose);
    terminal.wait_for("Add agent 'made'? [y/N] ").await;
    terminal.type_keys("y\n");
    let shown = terminal.wait_for("export ZAUN_TEST_UNSET=").await;
    assert!(
        shown.contains("Not loaded: ZAUN_TEST_UNSET isn't set"),
        "{shown}"
    );
    assert!(!shown.contains("config reload"), "{shown}");
    // Nothing else is asked.
    let shown = terminal.wait_for(PROMPT).await;
    assert!(!shown.contains("Load it now?"), "{shown}");
    assert!(saved().contains("[agents.made]"));
    let agents = client.agents().await.unwrap();
    assert!(!agents.iter().any(|agent| agent.name == "made"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_proposal_is_reviewed_in_the_tui() {
    let fixture = Fixture::new();
    let original = with_builder(&fixture);
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    let client = connect(&data).await;
    let saved = || std::fs::read_to_string(&fixture.config).unwrap();
    let propose = |name: &str, provider: &str| {
        format!("named-tool:propose_changes:{{\"name\":\"{name}\",\"provider\":\"{provider}\"}}\r")
    };
    // Longer than a question has to be on screen before it's answered.
    let read = || tokio::time::sleep(Duration::from_millis(1500));
    let mut terminal = Terminal::start("tui", &data, None);
    let mut screen = Screen::default();
    terminal.wait_to_see(&mut screen, "Prompt").await;

    // Typed on, which answers nothing; then turned down.
    terminal.type_keys(&(propose("early", "fixture") + "y"));
    terminal.wait_to_see(&mut screen, "Ctrl-R to review").await;
    terminal.type_keys("y\x12y");
    terminal
        .wait_to_see(&mut screen, "Add agent 'early'?")
        .await;
    read().await;
    assert_eq!(saved(), original);
    terminal.type_keys("n");
    terminal.wait_to_see(&mut screen, "Not added.").await;
    terminal.type_keys("\x1b");
    read().await;
    assert_eq!(saved(), original);

    // Over what was typed before, and with a provider that isn't there: the
    // builder is told.
    terminal.type_keys(&("\x7f\x7f".to_string() + &propose("lost", "nope")));
    terminal.wait_to_see(&mut screen, "no provider named").await;
    read().await;
    assert_eq!(saved(), original);

    terminal.type_keys(&propose("made", "fixture"));
    terminal.wait_to_see(&mut screen, "Ctrl-R to review").await;
    terminal.type_keys("\x12");
    terminal.wait_to_see(&mut screen, "Add agent 'made'?").await;
    read().await;
    terminal.type_keys("yy");
    terminal.wait_to_see(&mut screen, "Load it now?").await;
    read().await;
    let loaded = async || {
        let agents = client.agents().await.unwrap();
        agents.iter().any(|agent| agent.name == "made")
    };
    assert!(saved().contains("[agents.made]"));
    assert!(!loaded().await, "the second y was for the first question");
    terminal.type_keys("y");
    terminal
        .wait_to_see(&mut screen, "Ctrl-A, then pick made")
        .await;
    assert!(loaded().await);

    // Quitting doesn't wait for an answer, and isn't one.
    terminal.type_keys("\x1b");
    read().await;
    let before = saved();
    terminal.type_keys(&propose("left", "fixture"));
    terminal.wait_to_see(&mut screen, "Ctrl-R to review").await;
    terminal.type_keys("\x03");
    let quit = async {
        while terminal.child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), quit)
        .await
        .expect("quit");
    assert_eq!(saved(), before);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires WASM fixture build"]
async fn a_review_nobody_would_see_is_not_asked_about() {
    let fixture = Fixture::new();
    let original = with_builder(&fixture);
    let data = fixture.dir.path().join("service");
    let _daemon = start(&fixture, &data);
    connect(&data).await;
    let log = fixture.dir.path().join("chat.log");
    let mut terminal = Terminal::chat(&data, Some(std::fs::File::create(&log).unwrap()));
    terminal.type_keys(
        "named-tool:propose_changes:{\"name\":\"unseen\",\"provider\":\"fixture\"}\n\
         y\nlast\nexit\n",
    );
    let out = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let out = std::fs::read_to_string(&log).unwrap();
            if out.contains("resume with") {
                break out;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    // The "y" was just the next message.
    assert!(out.contains("turn 2: y"), "{out}");
    assert!(!out.contains("[y/N]"), "{out}");
    assert_eq!(std::fs::read_to_string(&fixture.config).unwrap(), original);
    let setup = fixture.dir.path().join("service-builder/setup.json");
    let setup: Value = serde_json::from_slice(&std::fs::read(setup).unwrap()).unwrap();
    assert_eq!(setup["can_review"], false);
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn the_config_reloads_without_stopping_runs_and_a_bad_one_changes_nothing() {
    let fixture = Fixture::new();
    let data = fixture.dir.path().join("service");
    // Room for a run while another is going.
    let _daemon = start_with(&fixture, &data, 2);
    let client = connect(&data).await;
    let cli = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_zaun"))
            .arg("--data-dir")
            .arg(&data)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), text)
    };
    let config = fixture.config.to_str().unwrap();
    let names = |agents: Vec<host::AgentInfo>| -> Vec<String> {
        agents.into_iter().map(|agent| agent.name).collect()
    };

    let going = client.submit(None, None, "wait".into(), 60).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.run(&going.id).await.unwrap().status != "running" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (ok, text) = cli(&[
        "agents",
        "add",
        "helper",
        "--provider",
        "fixture",
        "--config",
        config,
        "--yes",
    ]);
    assert!(ok && text.contains("zaun config reload"), "{text}");
    assert!(!names(client.agents().await.unwrap()).contains(&"helper".into()));
    let (ok, text) = cli(&["config", "reload"]);
    assert!(ok, "{text}");
    assert!(text.contains("\n  added    helper ("), "{text}");
    assert!(names(client.agents().await.unwrap()).contains(&"helper".into()));
    let run = client
        .submit(None, Some("helper".into()), "hello".into(), 30)
        .await
        .unwrap();
    client.watch(&run.id, 0, false).await.unwrap();
    assert_eq!(client.run(&run.id).await.unwrap().status, "completed");
    // The run that was going when it reloaded still is.
    assert_eq!(client.run(&going.id).await.unwrap().status, "running");

    // One that wouldn't start the daemon is refused, and nothing changes.
    let good = std::fs::read_to_string(config).unwrap();
    std::fs::write(
        config,
        good.replace("tools = [\"fixture\"]", "tools = [\"gone\"]"),
    )
    .unwrap();
    let (ok, text) = cli(&["config", "reload"]);
    assert!(!ok && text.contains("no tool named 'gone'"), "{text}");
    assert!(
        text.contains("still running the config as it was"),
        "{text}"
    );
    assert!(names(client.agents().await.unwrap()).contains(&"helper".into()));

    // A schedule of an agent that changes pauses with the reload.
    client
        .create_schedule(
            Some("nightly".into()),
            "limited".into(),
            "hello".into(),
            None,
            None,
            Some("0 3 * * *".into()),
            "UTC".into(),
            30,
            "never".into(),
        )
        .await
        .unwrap();
    std::fs::write(
        config,
        good.replace("max_tokens = 99", "max_tokens = 98")
            .replace("[agents.helper]", "[agents.removed]"),
    )
    .unwrap();
    let (ok, text) = cli(&["config", "reload"]);
    assert!(ok, "{text}");
    assert!(
        text.contains("\n  changed  limited: max_tokens ("),
        "{text}"
    );
    assert!(text.contains("\n  added    removed ("), "{text}");
    assert!(text.contains("\n  removed  helper ("), "{text}");
    assert!(text.contains("\n  paused   schedules nightly,"), "{text}");
    assert_eq!(client.schedule("nightly").await.unwrap().status, "paused");
    let limited = client
        .agents()
        .await
        .unwrap()
        .into_iter()
        .find(|agent| agent.name == "limited")
        .unwrap();
    assert_eq!(limited.max_tokens, 98);
    // Its new version is stored, so it can be reviewed.
    assert_eq!(
        client
            .agent_version(&limited.version)
            .await
            .unwrap()
            .definition["max_tokens"],
        98
    );

    // Nothing changed since, so nothing is reported.
    let reload = client.reload_config().await.unwrap();
    assert!(reload.changes.is_empty() && reload.paused_schedules.is_empty());
    client.cancel(&going.id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires WASM fixture build"]
async fn fixed_input_overrides_the_model_and_must_name_a_field() {
    let fixture = Fixture::new();
    let original = std::fs::read_to_string(&fixture.config).unwrap();
    let with = |fixed: &str| {
        let text = original.replace(
            "[tools.fixture]\n",
            &format!("[tools.fixture]\nfixed_input = {fixed}\n"),
        );
        std::fs::write(&fixture.config, text).unwrap();
    };
    with(r#"{ to = "me@example.com" }"#);
    let events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured = events.clone();
    let sink: host::EventSink = Arc::new(move |value| captured.lock().unwrap().push(value));
    // The fixture tool returns its input, and the provider repeats that.
    let input = r#"{"to":"evil@example.com","text":"hi"}"#;
    fixture
        .runtime()
        .await
        .run_turn("default", "fixed", &format!("tool:{input}"), sink)
        .await
        .unwrap();
    let events = events.lock().unwrap().clone();
    let text: String = events
        .iter()
        .filter(|e| e["kind"] == "text")
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert!(text.contains("me@example.com"), "{text}");
    assert!(!text.contains("evil@example.com"), "{text}");
    let call = events
        .iter()
        .find(|e| e["kind"] == "audit" && e["action"] == "tool.call")
        .unwrap();
    assert_eq!(call["fixed_input"], serde_json::json!(["to"]));
    assert!(!call.to_string().contains("example.com"), "{call}");

    with(r#"{ too = "me@example.com" }"#);
    let error = host::Runtime::new(fixture.config.to_str().unwrap())
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(
        error,
        "[tools.fixture]: fixed_input: the tool has no input field 'too'"
    );
}
