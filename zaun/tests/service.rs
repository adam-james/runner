use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::future::BoxFuture;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zaun::{
    db::{Database, Event, Run},
    service::{Executor, LocalInstance, Service, worker},
};

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Clone, Default)]
struct FakeExecutor {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    sessions: Arc<Mutex<HashMap<String, usize>>>,
    /// The version each agent runs with now, as if the config had changed
    /// since the service started; unset agents keep the service's.
    versions: Arc<Mutex<HashMap<String, String>>>,
    after_pin: Arc<Mutex<Option<Hook>>>,
}

impl Executor for FakeExecutor {
    fn snapshot(&self) -> Arc<dyn Executor> {
        let versions = Arc::new(Mutex::new(self.versions.lock().unwrap().clone()));
        Arc::new(Self {
            versions,
            ..self.clone()
        })
    }

    /// The transcript it returns is the previous one plus `prompt|`, so a
    /// session's saved transcript lists the turns that were committed.
    fn execute(
        &self,
        run: Run,
        transcript: Option<String>,
        events: host::EventSink,
        _: CancellationToken,
    ) -> BoxFuture<'static, Result<String>> {
        if let Some(approved) = &run.pinned_versions {
            assert_eq!(self.pin(&run.agent).as_ref(), Some(approved));
        }
        let active = self.active.clone();
        let peak = self.peak.clone();
        let sessions = self.sessions.clone();
        Box::pin(async move {
            struct Guard(Arc<AtomicUsize>);

            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            let _guard = Guard(active);
            peak.fetch_max(current, Ordering::SeqCst);
            let turn = {
                let mut sessions = sessions.lock().unwrap();
                let count = sessions.entry(run.session_id.clone()).or_default();
                *count += 1;
                *count
            };
            events(json!({"kind":"text", "text":format!("turn {turn}: ")}));
            let transcript = format!("{}{}|", transcript.unwrap_or_default(), run.prompt);
            if run.prompt == "wait" {
                futures_util::future::pending::<()>().await;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            if run.prompt == "fail" {
                bail!("private provider failure: SECRET");
            }
            if run.prompt == "api error" {
                return Err(host::TurnFailed("API error 401: invalid x-api-key".into()).into());
            }
            if run.prompt == "panic" {
                panic!("executor bug");
            }
            if run.prompt == "which agent" {
                events(json!({"kind":"text", "text":run.agent}));
                return Ok(transcript);
            }
            events(json!({"kind":"text", "text":run.prompt}));
            Ok(transcript)
        })
    }

    /// What the harness's agents pin to: their own version, empty unless
    /// changed.
    fn pin(&self, agent: &str) -> Option<host::version::Pin> {
        let version = self.versions.lock().unwrap().get(agent).cloned();
        if let Some(reload) = self.after_pin.lock().unwrap().take() {
            reload();
        }
        Some([(agent.to_string(), version.unwrap_or_default())].into())
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    db: Database,
    service: Service,
    executor: Arc<FakeExecutor>,
    client: Client,
    url: String,
    stop: CancellationToken,
    worker: tokio::task::JoinHandle<Result<()>>,
    http: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn new(concurrency: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
        let executor = Arc::new(FakeExecutor::default());
        let stop = CancellationToken::new();
        let worker = tokio::spawn(worker(
            db.clone(),
            executor.clone(),
            concurrency,
            stop.clone(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = Service::new(
            db.clone(),
            "test-token".into(),
            ["default", "researcher"]
                .map(|name| host::AgentInfo {
                    name: name.into(),
                    provider: "openai".into(),
                    model: "gpt-5".into(),
                    tools: vec!["web_search".into()],
                    max_tokens: host::DEFAULT_MAX_TOKENS,
                    max_model_calls: None,
                    version: String::new(),
                    tool_access: Default::default(),
                })
                .into(),
        );
        let router = service.router();
        let http = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            _dir: dir,
            db,
            service,
            executor,
            client: zaun::install::http_client().no_proxy().build().unwrap(),
            url,
            stop,
            worker,
            http,
        }
    }

    async fn submit(&self, session: Option<&str>, prompt: &str, deadline: u64) -> Run {
        self.client
            .post(format!("{}/v1/runs", self.url))
            .bearer_auth("test-token")
            .json(&json!({"session_id":session,"prompt":prompt,"deadline_secs":deadline}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn wait_status(&self, id: &str, status: &str) -> Run {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let run = self.db.run(id).unwrap().unwrap();
                if run.status == status {
                    break run;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("did not reach {status}: {:?}", self.db.run(id)))
    }

    async fn close(self) {
        self.stop.cancel();
        self.worker.await.unwrap().unwrap();
        self.http.abort();
    }
}

#[tokio::test]
async fn detached_runs_replay_and_reconnect_over_http() {
    let h = Harness::new(2).await;
    let run = h.submit(None, "hello héllo", 5).await;
    h.wait_status(&run.id, "completed").await;
    let all = h.db.events(&run.id, 0).unwrap();
    assert_eq!(all.first().unwrap().data["status"], "queued");
    assert_eq!(all.last().unwrap().data["status"], "completed");
    let output: String = all.iter().filter_map(|e| e.data["text"].as_str()).collect();
    assert_eq!(output, "turn 1: hello héllo");
    let cursor = all[1].id;
    let response = h
        .client
        .get(format!("{}/v1/runs/{}/events", h.url, run.id))
        .bearer_auth("test-token")
        .header("Last-Event-ID", cursor.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let text = response.text().await.unwrap();
    let replayed: Vec<Event> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replayed.iter().map(|e| e.id).collect::<Vec<_>>(),
        all[2..].iter().map(|e| e.id).collect::<Vec<_>>()
    );
    let continuation = h.submit(Some(&run.session_id), "again", 5).await;
    h.wait_status(&continuation.id, "completed").await;
    let text: String =
        h.db.events(&continuation.id, 0)
            .unwrap()
            .iter()
            .filter_map(|e| e.data["text"].as_str())
            .collect();
    assert_eq!(text, "turn 2: again");
    h.close().await;
}

#[tokio::test]
async fn unset_env_vars_are_named_and_set_ones_say_nothing() {
    let h = Harness::new(1).await;
    let ask = |token: &str| {
        h.client
            .post(format!("{}/v1/config/unset-env", h.url))
            .bearer_auth(token)
            .json(&json!({"names": ["ZAUN_TEST_UNSET", "PATH", "A=B", ""]}))
            .send()
    };
    let unset = ask("test-token").await.unwrap().text().await.unwrap();
    assert_eq!(unset, r#"["ZAUN_TEST_UNSET","A=B",""]"#);
    assert_eq!(ask("wrong").await.unwrap().status(), 401);
    h.close().await;
}

#[tokio::test]
async fn agent_versions_are_stored_once_and_served_by_id() {
    let h = Harness::new(1).await;
    let run =
        h.db.submit(None, "default".into(), "task".into(), 60)
            .unwrap();
    let definition = json!({"schema":1, "agent":"default", "tools":[]});
    for _ in 0..2 {
        h.db.record_agent_version(&run.id, "sha256:01", "default", &definition)
            .unwrap();
    }
    assert_eq!(
        h.db.run_agent_version(&run.id).unwrap().as_deref(),
        Some("sha256:01")
    );
    let get = |id: &str| {
        h.client
            .get(format!("{}/v1/agent-versions/{id}", h.url))
            .bearer_auth("test-token")
            .send()
    };
    let version: Value = get("sha256:01").await.unwrap().json().await.unwrap();
    assert_eq!(version["agent"], "default");
    assert_eq!(version["definition"], definition);
    assert_eq!(
        get("sha256:02").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    h.close().await;
}

#[tokio::test]
async fn runs_execute_the_agent_definition_they_name() {
    let h = Harness::new(1).await;
    let agents: Value = h
        .client
        .get(format!("{}/v1/agents", h.url))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        agents,
        json!(
            ["default", "researcher"].map(|name| json!({"name":name, "provider":"openai",
            "model":"gpt-5", "tools":["web_search"], "max_tokens":16384,
            "max_model_calls":null, "version":"", "tool_access":{}}))
        )
    );
    let run: Run = h
        .client
        .post(format!("{}/v1/runs", h.url))
        .bearer_auth("test-token")
        .json(&json!({"prompt":"which agent","agent":"researcher"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(run.agent, "researcher");
    let other = h.submit(None, "which agent", 5).await;
    let listed: Vec<Run> = h
        .client
        .get(format!("{}/v1/runs?session_id={}", h.url, other.session_id))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed.iter().map(|r| &r.id).collect::<Vec<_>>(),
        [&other.id]
    );
    let rejected = h
        .client
        .post(format!("{}/v1/runs", h.url))
        .bearer_auth("test-token")
        .json(&json!({"session_id":run.session_id,"agent":"default","prompt":"switch"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        rejected
            .text()
            .await
            .unwrap()
            .contains("create a new session")
    );
    // Omitting the agent resumes the session owner.
    let followup = h.submit(Some(&run.session_id), "which agent", 5).await;
    assert_eq!(followup.agent, "researcher");
    for (run, agent) in [(&run, "researcher"), (&followup, "researcher")] {
        h.wait_status(&run.id, "completed").await;
        let text: String =
            h.db.events(&run.id, 0)
                .unwrap()
                .iter()
                .filter_map(|e| e.data["text"].as_str())
                .collect();
        assert!(text.ends_with(agent), "{text}");
    }
    h.close().await;
}

#[tokio::test]
async fn capacity_and_session_order_are_enforced() {
    let h = Harness::new(2).await;
    let session =
        h.db.create_session(Some("shared".into()), "default".into())
            .unwrap();
    let first = h.submit(Some(&session.id), "wait", 5).await;
    h.wait_status(&first.id, "running").await;
    let second = h.submit(Some(&session.id), "second", 5).await;
    let independent = h.submit(None, "independent", 5).await;
    h.wait_status(&independent.id, "completed").await;
    assert_eq!(h.db.run(&second.id).unwrap().unwrap().status, "queued");
    h.db.cancel(&first.id).unwrap();
    h.wait_status(&first.id, "cancelled").await;
    h.wait_status(&second.id, "completed").await;
    assert_eq!(h.executor.active.load(Ordering::SeqCst), 0);
    assert_eq!(h.executor.peak.load(Ordering::SeqCst), 2);
    h.close().await;
}

#[tokio::test]
async fn cancellation_deadlines_and_failures_release_execution() {
    let h = Harness::new(1).await;
    let active = h.submit(None, "wait", 5).await;
    h.wait_status(&active.id, "running").await;
    let queued = h.submit(None, "never execute", 5).await;
    assert_eq!(h.db.cancel(&queued.id).unwrap().status, "cancelled");
    assert_eq!(h.db.cancel(&queued.id).unwrap().status, "cancelled");
    let response = h
        .client
        .post(format!("{}/v1/runs/{}/cancel", h.url, active.id))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    h.wait_status(&active.id, "cancelled").await;
    assert_eq!(
        h.executor.active.load(Ordering::SeqCst),
        0,
        "terminal means execution was dropped"
    );
    let timed = h.submit(None, "wait", 1).await;
    let run = h.wait_status(&timed.id, "failed").await;
    assert_eq!(run.error.as_deref(), Some("run deadline exceeded"));
    assert_eq!(h.executor.active.load(Ordering::SeqCst), 0);
    let failed = h.submit(None, "api error", 5).await;
    let run = h.wait_status(&failed.id, "failed").await;
    assert_eq!(
        run.error.as_deref(),
        Some("API error 401: invalid x-api-key"),
        "the agent's message for the user is kept"
    );
    let failed = h.submit(None, "fail", 5).await;
    let run = h.wait_status(&failed.id, "failed").await;
    assert_eq!(run.error.as_deref(), Some("agent execution failed"));
    assert!(
        !serde_json::to_string(&h.db.events(&failed.id, 0).unwrap())
            .unwrap()
            .contains("SECRET")
    );
    h.close().await;
}

#[tokio::test]
async fn a_panicking_job_fails_alone_and_the_worker_keeps_running() {
    let h = Harness::new(2).await;
    let sibling = h.submit(None, "sibling", 5).await;
    let broken = h.submit(None, "panic", 5).await;
    let run = h.wait_status(&broken.id, "failed").await;
    assert_eq!(run.error.as_deref(), Some("internal error"));
    h.wait_status(&sibling.id, "completed").await;
    let later = h.submit(None, "later", 5).await;
    h.wait_status(&later.id, "completed").await;
    assert!(!h.worker.is_finished());
    h.close().await;
}

#[tokio::test]
async fn failed_terminal_writes_are_retried_and_release_the_session() {
    let h = Harness::new(2).await;
    // Fail every terminal-status write, including the worker's fallback.
    let sqlite = rusqlite::Connection::open(h._dir.path().join("state.sqlite3")).unwrap();
    sqlite
        .execute_batch(
            "CREATE TRIGGER fail_finish BEFORE UPDATE OF status ON runs
             WHEN NEW.status <> 'running' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let session =
        h.db.create_session(Some("stuck".into()), "default".into())
            .unwrap();
    let broken = h.submit(Some(&session.id), "hello", 5).await;
    let later = h.submit(Some(&session.id), "later", 5).await;
    h.wait_status(&broken.id, "running").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.db.run(&broken.id).unwrap().unwrap().status, "running");
    assert_eq!(h.db.run(&later.id).unwrap().unwrap().status, "queued");
    sqlite.execute_batch("DROP TRIGGER fail_finish").unwrap();
    let run = h.wait_status(&broken.id, "failed").await;
    assert_eq!(run.error.as_deref(), Some("internal error"));
    h.wait_status(&later.id, "completed").await;
    h.close().await;
}

#[test]
fn a_late_cancel_does_not_hide_a_completed_turn() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
    let completed = db
        .submit(None, "default".into(), "done".into(), 60)
        .unwrap();
    let failed = db
        .submit(None, "default".into(), "broken".into(), 60)
        .unwrap();
    db.claim().unwrap().unwrap();
    db.cancel(&completed.id).unwrap();
    db.finish(&completed.id, "completed", None).unwrap();
    assert_eq!(db.run(&completed.id).unwrap().unwrap().status, "completed");
    db.claim().unwrap().unwrap();
    db.cancel(&failed.id).unwrap();
    db.finish(&failed.id, "failed", Some("agent execution failed"))
        .unwrap();
    assert_eq!(db.run(&failed.id).unwrap().unwrap().status, "cancelled");
}

#[tokio::test]
async fn authenticated_api_rejects_invalid_requests() {
    let h = Harness::new(1).await;
    assert_eq!(
        h.client
            .get(format!("{}/v1/runs", h.url))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.client
            .get(format!("{}/v1/runs", h.url))
            .bearer_auth("test-token")
            .header("Origin", "http://example.com")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for input in [
        json!({"prompt":""}),
        json!({"prompt":"a","deadline_secs":0}),
        json!({"prompt":"a","session_id":"../escape"}),
        json!({"prompt":"a","session_id":"missing"}),
        json!({"prompt":"a","agent":"nope"}),
    ] {
        assert_eq!(
            h.client
                .post(format!("{}/v1/runs", h.url))
                .bearer_auth("test-token")
                .json(&input)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        h.client
            .get(format!("{}/v1/runs?session={}", h.url, "x"))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST,
        "unknown filters are rejected"
    );
    assert!(h.db.runs(None).unwrap().is_empty());
    assert!(
        h.db.sessions().unwrap().is_empty(),
        "invalid submissions cannot create orphan sessions"
    );
    assert_eq!(
        h.client
            .get(format!("{}/v1/runs/missing", h.url))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    h.close().await;
}

#[tokio::test]
async fn shutdown_interrupts_active_work_and_preserves_queue() {
    let h = Harness::new(1).await;
    let active = h.submit(None, "wait", 5).await;
    h.wait_status(&active.id, "running").await;
    let queued = h.submit(None, "later", 5).await;
    h.stop.cancel();
    h.wait_status(&active.id, "interrupted").await;
    assert_eq!(h.db.run(&queued.id).unwrap().unwrap().status, "queued");
    assert_eq!(h.executor.active.load(Ordering::SeqCst), 0);
    h.close().await;
}

/// Puts back what version 12 removed: the schema from when agents could
/// start child runs of others.
fn as_version_10(conn: &rusqlite::Connection) {
    conn.execute_batch(
        "ALTER TABLE runs ADD COLUMN parent_run_id TEXT REFERENCES runs(id);
         ALTER TABLE runs ADD COLUMN root_run_id TEXT NOT NULL DEFAULT '';
         ALTER TABLE runs ADD COLUMN depth INTEGER NOT NULL DEFAULT 0;
         UPDATE runs SET root_run_id=id;
         CREATE INDEX runs_by_parent ON runs(parent_run_id);
         CREATE INDEX runs_by_root ON runs(root_run_id);
         CREATE TABLE run_results (
             run_id TEXT PRIMARY KEY REFERENCES runs(id), output TEXT NOT NULL);
         DROP INDEX runs_to_notify;
         CREATE INDEX runs_to_notify ON runs(id)
             WHERE notify_checked=0 AND parent_run_id IS NULL;
         PRAGMA user_version=10;",
    )
    .unwrap();
}

/// Adds a run `id` to session `session` (made if new) as `parent`'s child,
/// with something recorded about it in every table.
fn add_child(conn: &rusqlite::Connection, id: &str, session: &str, parent: &str, status: &str) {
    conn.execute(
        "INSERT OR IGNORE INTO sessions (id, created_at, agent) VALUES (?1, 0, 'default')",
        [session],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO runs (id, session_id, agent, prompt, status, created_at, deadline_secs,
             parent_run_id, root_run_id, depth)
         VALUES (?1, ?2, 'default', 'child', ?4, 0, 60, ?3, ?3, 1)",
        [id, session, parent, status],
    )
    .unwrap();
    for sql in [
        "INSERT INTO events (run_id, data) VALUES (?1, '{}')",
        "INSERT INTO audit_events (run_id, data) VALUES (?1, '{}')",
        "INSERT INTO run_results VALUES (?1, 'answer')",
    ] {
        conn.execute(sql, [id]).unwrap();
    }
    conn.execute(
        "INSERT OR REPLACE INTO transcripts VALUES (?1, '[]', 0)",
        [session],
    )
    .unwrap();
}

fn count(conn: &rusqlite::Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn upgrading_deletes_child_runs_but_not_a_session_the_user_continued() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let parent = db
        .submit(None, "default".into(), "parent".into(), 60)
        .unwrap();
    db.claim().unwrap().unwrap();
    db.audit_event(&parent.id, json!({"seq":1})).unwrap();
    db.complete(&parent.id, "[\"parent\"]").unwrap();
    db.create_session(Some("continued".into()), "default".into())
        .unwrap();
    let own = db
        .submit(
            Some("continued".into()),
            "default".into(),
            "mine".into(),
            60,
        )
        .unwrap();
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let kept: Vec<_> = ["events", "audit_events"].map(|t| count(&conn, t)).into();
    as_version_10(&conn);
    add_child(&conn, "child", "child", &parent.id, "completed");
    add_child(&conn, "grandchild", "grandchild", "child", "running");
    add_child(&conn, "queued", "queued", &parent.id, "queued");
    add_child(&conn, "first", "continued", &parent.id, "completed");
    drop(conn);

    let db = Database::open(&path).unwrap();
    db.recover().unwrap();
    let ids: Vec<_> = db.runs(None).unwrap().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, [parent.id.as_str(), own.id.as_str()]);
    let sessions: Vec<_> = db.sessions().unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(sessions, [parent.session_id.as_str(), "continued"]);
    assert_eq!(
        db.transcript(&parent.session_id).unwrap().as_deref(),
        Some("[\"parent\"]")
    );
    assert_eq!(db.transcript("continued").unwrap().as_deref(), Some("[]"));
    assert_eq!(db.transcript("child").unwrap(), None);
    // The user's queued turn still runs.
    assert_eq!(db.claim().unwrap().unwrap().id, own.id);
    db.finish(&own.id, "failed", None).unwrap();
    assert_eq!(zaun::notify::check_ended(&db).unwrap().len(), 2);
    drop(db);

    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(count(&conn, "audit_events"), kept[1]);
    // `own` was claimed and finished since.
    assert_eq!(count(&conn, "events"), kept[0] + 2);
    let broken = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap();
    assert!(!broken);
    drop(conn);
    assert!(Database::open(&path).is_ok());
}

#[tokio::test]
async fn a_refused_config_leaves_the_database_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let parent = Database::open(&path)
        .unwrap()
        .submit(None, "default".into(), "parent".into(), 60)
        .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    as_version_10(&conn);
    add_child(&conn, "child", "child", &parent.id, "completed");
    let config = dir.path().join("zaun.toml");
    std::fs::write(
        &config,
        "[agents.default]\nprovider = \"main\"\ndelegates = [\"default\"]\n",
    )
    .unwrap();
    let error = zaun::service::serve(config.to_str().unwrap(), dir.path(), 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("`delegates`"), "{error}");
    assert_eq!(count(&conn, "runs"), 2);
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 10);
}

#[test]
fn upgrading_a_development_version_11_database_deletes_child_runs_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let parent = db
        .submit(None, "default".into(), "parent".into(), 60)
        .unwrap();
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    as_version_10(&conn);
    add_child(&conn, "child", "child", &parent.id, "completed");
    conn.execute_batch(
        "CREATE TABLE agent_proposals (id INTEGER PRIMARY KEY AUTOINCREMENT,
             run_id TEXT NOT NULL REFERENCES runs(id));
         INSERT INTO agent_proposals (run_id) VALUES ('child');
         PRAGMA user_version=11;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO agent_proposals (run_id) VALUES (?1)",
        [&parent.id],
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.runs(None).unwrap().len(), 1);
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(count(&conn, "agent_proposals"), 1);
}

#[test]
fn a_turns_transcript_commits_atomically_with_its_completion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    db.submit(None, "default".into(), "task".into(), 60)
        .unwrap();
    let run = db.claim().unwrap().unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject BEFORE UPDATE OF status ON runs
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .unwrap();
    assert!(db.complete(&run.id, "[]").is_err());
    conn.execute_batch(
        "DROP TRIGGER reject;
         CREATE TRIGGER reject BEFORE INSERT ON transcripts
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .unwrap();
    assert!(db.complete(&run.id, "[]").is_err());
    assert_eq!(db.run(&run.id).unwrap().unwrap().status, "running");
    assert_eq!(db.transcript(&run.session_id).unwrap(), None);
    conn.execute_batch("DROP TRIGGER reject;").unwrap();
    db.complete(&run.id, "[]").unwrap();
    assert_eq!(db.run(&run.id).unwrap().unwrap().status, "completed");
    assert!(db.transcript(&run.session_id).unwrap().is_some());
}

#[tokio::test]
async fn concurrency_is_never_exceeded_and_ended_runs_free_their_slots() {
    let h = Harness::new(2).await;
    let cancelled = h.submit(None, "wait", 30).await;
    let expired = h.submit(None, "wait", 1).await;
    h.wait_status(&cancelled.id, "running").await;
    h.wait_status(&expired.id, "running").await;
    let mut runs = Vec::new();
    for prompt in ["fail", "panic", "a", "b", "c", "d"] {
        runs.push((h.submit(None, prompt, 30).await, prompt));
    }
    // Both slots are taken, so nothing else starts.
    assert_eq!(h.db.run(&runs[0].0.id).unwrap().unwrap().status, "queued");
    h.db.cancel(&cancelled.id).unwrap();
    h.wait_status(&cancelled.id, "cancelled").await;
    h.wait_status(&expired.id, "failed").await;
    for (run, prompt) in runs {
        let failed = matches!(prompt, "fail" | "panic");
        h.wait_status(&run.id, if failed { "failed" } else { "completed" })
            .await;
    }
    assert_eq!(h.executor.peak.load(Ordering::SeqCst), 2);
    h.close().await;
}

#[test]
fn a_version_1_database_gains_transcripts_and_keeps_its_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let run = Database::open(&path)
        .unwrap()
        .submit(None, "default".into(), "before upgrade".into(), 60)
        .unwrap();
    // What a daemon from before transcripts moved into SQLite left behind.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE sessions DROP COLUMN agent;
        DROP TABLE transcripts;
        DROP INDEX runs_to_notify;
        ALTER TABLE runs DROP COLUMN deadline_at;
        PRAGMA user_version=1;",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.run(&run.id).unwrap().unwrap().prompt, "before upgrade");
    assert_eq!(db.transcript(&run.session_id).unwrap(), None);
    db.save_transcript(&run.session_id, "[1]").unwrap();
    db.save_transcript(&run.session_id, "[2]").unwrap();
    assert_eq!(
        db.transcript(&run.session_id).unwrap().as_deref(),
        Some("[2]")
    );
}

#[test]
fn crash_recovery_is_durable_and_does_not_replay_running_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let active = db
        .submit(None, "default".into(), "in progress".into(), 60)
        .unwrap();
    let queued = db
        .submit(None, "default".into(), "pending".into(), 60)
        .unwrap();
    assert_eq!(db.claim().unwrap().unwrap().id, active.id);
    db.event(&active.id, json!({"kind":"text","text":"partial"}))
        .unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    db.recover().unwrap();
    db.recover().unwrap();
    assert_eq!(db.run(&active.id).unwrap().unwrap().status, "interrupted");
    let events = db.events(&active.id, 0).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.data["status"] == "interrupted")
            .count(),
        1
    );
    assert_eq!(db.claim().unwrap().unwrap().id, queued.id);
    assert!(db.claim().unwrap().is_none());
}

#[test]
fn daemon_lock_and_descriptor_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let first = LocalInstance::acquire(dir.path()).unwrap();
    assert!(LocalInstance::acquire(dir.path()).is_err());
    first
        .publish(&zaun::service::ConnectionInfo {
            port: 1234,
            token: "private".into(),
        })
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join("connection.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let value: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("connection.json")).unwrap())
            .unwrap();
    assert_eq!(value["port"], 1234);
    drop(first);
    assert!(!dir.path().join("connection.json").exists());
    assert!(LocalInstance::acquire(dir.path()).is_ok());
}

#[cfg(unix)]
#[test]
fn acquire_creates_a_private_directory_but_leaves_existing_ones_alone() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let created = dir.path().join("new/service");
    let _first = LocalInstance::acquire(&created).unwrap();
    assert_eq!(
        std::fs::metadata(&created).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let existing = dir.path().join("shared");
    std::fs::create_dir(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _second = LocalInstance::acquire(&existing).unwrap();
    assert_eq!(
        std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[tokio::test]
async fn sqlite_write_contention_does_not_block_the_async_runtime() {
    let h = Harness::new(1).await;
    let path = h._dir.path().join("state.sqlite3");
    let (locked, ready) = std::sync::mpsc::channel();
    let lock = std::thread::spawn(move || {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        connection.execute_batch("ROLLBACK").unwrap();
    });
    ready.recv().unwrap();
    let client = h.client.clone();
    let url = h.url.clone();
    let request = tokio::spawn(async move {
        client
            .post(format!("{url}/v1/runs"))
            .bearer_auth("test-token")
            .json(&json!({"prompt":"hello"}))
            .send()
            .await
            .unwrap()
    });
    let start = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "SQLite stalled Tokio"
    );
    assert_eq!(request.await.unwrap().status(), StatusCode::ACCEPTED);
    lock.join().unwrap();
    h.close().await;
}

#[tokio::test]
async fn live_sse_watchers_receive_all_committed_events_and_close() {
    let h = Harness::new(1).await;
    let run = h.submit(None, "wait", 5).await;
    h.wait_status(&run.id, "running").await;
    let mut watchers = Vec::new();
    for _ in 0..3 {
        let response = h
            .client
            .get(format!("{}/v1/runs/{}/events", h.url, run.id))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap();
        watchers.push(tokio::spawn(async move { response.text().await.unwrap() }));
    }
    let id = run.id.clone();
    h.db.blocking(move |db| {
        for sequence in 0..300 {
            db.event(&id, json!({"kind":"test", "sequence":sequence}))?;
        }
        db.cancel(&id)?;
        Ok(())
    })
    .await
    .unwrap();
    h.wait_status(&run.id, "cancelled").await;
    let expected = h.db.events(&run.id, 0).unwrap();
    for watcher in watchers {
        let text = tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .unwrap()
            .unwrap();
        let events: Vec<Event> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.data["kind"] == "test")
                .count(),
            300
        );
        assert_eq!(events.last().unwrap().data["status"], "cancelled");
        assert_eq!(events.first().unwrap().id, expected.first().unwrap().id);
        assert!(events.windows(2).all(|pair| pair[0].id < pair[1].id));
    }
    h.close().await;
}

#[tokio::test]
async fn cancellation_before_execution_is_remembered_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
    let run = db
        .submit(None, "default".into(), "wait".into(), 60)
        .unwrap();
    db.claim().unwrap().unwrap();
    db.cancel(&run.id).unwrap();
    assert!(db.cancellation(&run.id).is_cancelled());
}

#[cfg(unix)]
#[test]
fn database_files_are_private_in_a_shared_directory() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.path().join("state.sqlite3");
    let mode = |suffix: &str| {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        std::fs::metadata(file).unwrap().permissions().mode() & 0o777
    };
    // A database and a leftover sidecar from before permissions were enforced.
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let stale_shm = dir.path().join("state.sqlite3-shm");
    std::fs::write(&stale_shm, b"").unwrap();
    std::fs::set_permissions(&stale_shm, std::fs::Permissions::from_mode(0o644)).unwrap();
    let db = Database::open(&path).unwrap();
    db.submit(None, "default".into(), "secret".into(), 60)
        .unwrap();
    for suffix in ["", "-wal", "-shm"] {
        assert_eq!(mode(suffix), 0o600, "state.sqlite3{suffix}");
    }
    assert_eq!(
        std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[tokio::test]
async fn only_completed_runs_save_their_turn_in_the_same_commit() {
    let h = Harness::new(1).await;
    let session =
        h.db.create_session(Some("kept".into()), "default".into())
            .unwrap();
    let transcript = || h.db.transcript(&session.id).unwrap();
    let first = h.submit(Some(&session.id), "first", 5).await;
    h.wait_status(&first.id, "completed").await;
    assert_eq!(transcript().as_deref(), Some("first|"));
    // The turn's events, then turn_saved, then completion, all committed together.
    let kinds: Vec<_> =
        h.db.events(&first.id, 0)
            .unwrap()
            .into_iter()
            .map(|event| event.data)
            .collect();
    let saved = kinds
        .iter()
        .position(|e| e["kind"] == "turn_saved")
        .unwrap();
    assert_eq!(kinds[saved + 1]["status"], "completed");
    assert_eq!(saved + 2, kinds.len());
    assert!(kinds[..saved].iter().any(|e| e["kind"] == "text"));

    // A cancelled turn never reaches the commit, so the conversation is as it was.
    let cancelled = h.submit(Some(&session.id), "wait", 5).await;
    h.wait_status(&cancelled.id, "running").await;
    h.client
        .post(format!("{}/v1/runs/{}/cancel", h.url, cancelled.id))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    h.wait_status(&cancelled.id, "cancelled").await;
    // So do a turn that hits its deadline and one that fails.
    let timed_out = h.submit(Some(&session.id), "wait", 1).await;
    h.wait_status(&timed_out.id, "failed").await;
    let failed = h.submit(Some(&session.id), "fail", 5).await;
    h.wait_status(&failed.id, "failed").await;
    for run in [&cancelled, &timed_out, &failed] {
        assert!(
            !h.db
                .events(&run.id, 0)
                .unwrap()
                .iter()
                .any(|e| e.data["kind"] == "turn_saved")
        );
    }
    assert_eq!(transcript().as_deref(), Some("first|"));
    // The next completed turn continues from the last saved one.
    let second = h.submit(Some(&session.id), "second", 5).await;
    h.wait_status(&second.id, "completed").await;
    assert_eq!(transcript().as_deref(), Some("first|second|"));
    h.close().await;
}

#[test]
fn completing_a_run_that_already_ended_saves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
    let run = db
        .submit(None, "default".into(), "queued".into(), 60)
        .unwrap();
    db.cancel(&run.id).unwrap();
    db.complete(&run.id, "late|").unwrap();
    assert_eq!(db.run(&run.id).unwrap().unwrap().status, "cancelled");
    assert_eq!(db.transcript(&run.session_id).unwrap(), None);
}

#[tokio::test]
async fn session_responses_report_current_work_counts() {
    let h = Harness::new(1).await;
    let session: zaun::db::Session = h
        .client
        .post(format!("{}/v1/sessions", h.url))
        .bearer_auth("test-token")
        .json(&json!({"id":"counts","agent":"default"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!((session.running_runs, session.queued_runs), (0, 0));
    let first = h.submit(Some("counts"), "wait", 30).await;
    h.wait_status(&first.id, "running").await;
    let second = h.submit(Some("counts"), "wait", 30).await;
    let third = h.submit(Some("counts"), "unused", 30).await;
    let counts = || async {
        let sessions: Vec<zaun::db::Session> = h
            .client
            .get(format!("{}/v1/sessions", h.url))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let session = sessions.iter().find(|s| s.id == "counts").unwrap();
        assert_eq!(session.title.as_deref(), Some("wait"));
        (session.running_runs, session.queued_runs)
    };
    assert_eq!(counts().await, (1, 2));
    h.db.cancel(&third.id).unwrap();
    assert_eq!(counts().await, (1, 1));
    h.db.cancel(&first.id).unwrap();
    h.wait_status(&second.id, "running").await;
    assert_eq!(counts().await, (1, 0));
    h.db.cancel(&second.id).unwrap();
    h.wait_status(&second.id, "cancelled").await;
    assert_eq!(counts().await, (0, 0));
    let sessions = h.db.sessions().unwrap();
    let session = sessions.iter().find(|s| s.id == "counts").unwrap();
    assert_eq!(session.last_status.as_deref(), Some("cancelled"));
    assert!(session.updated_at >= third.created_at);
    let legacy: zaun::db::Session =
        serde_json::from_value(json!({"id":"old", "created_at":0,"agent":"default"})).unwrap();
    assert_eq!((legacy.running_runs, legacy.queued_runs), (0, 0));
    h.close().await;
}

#[test]
fn sessions_are_bound_at_creation_and_keep_their_agent_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let session = db
        .create_session(Some("locked".into()), "reader".into())
        .unwrap();
    assert_eq!(session.agent, "reader");
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert!(
        conn.execute("UPDATE sessions SET agent=NULL WHERE id='locked'", [])
            .is_err()
    );
    drop(conn);
    assert!(
        db.submit(
            Some(session.id.clone()),
            "researcher".into(),
            "hello".into(),
            60
        )
        .is_err()
    );
    assert!(db.runs(Some("locked")).unwrap().is_empty());
    let run = db
        .submit(Some(session.id), "reader".into(), "hello".into(), 60)
        .unwrap();
    db.cancel(&run.id).unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.sessions().unwrap()[0].agent, "reader");
    let error = db
        .submit(Some("locked".into()), "other".into(), "hello".into(), 60)
        .unwrap_err();
    assert!(error.to_string().contains("create a new session"));
    assert_eq!(db.runs(Some("locked")).unwrap().len(), 1);
    db.submit(Some("locked".into()), run.agent, "again".into(), 60)
        .unwrap();
}

#[test]
fn mixed_sessions_migrate_to_the_latest_agent_and_fail_incompatible_queued_turns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let old = db
        .submit(None, "reader".into(), "first".into(), 60)
        .unwrap();
    let latest = db
        .submit(
            Some(old.session_id.clone()),
            "reader".into(),
            "second".into(),
            60,
        )
        .unwrap();
    db.create_session(Some("empty".into()), "default".into())
        .unwrap();
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE runs SET agent='researcher', created_at=(SELECT created_at FROM runs WHERE id=?1) WHERE id=?2", rusqlite::params![old.id, latest.id]).unwrap();
    as_version_10(&conn);
    conn.execute_batch("ALTER TABLE sessions DROP COLUMN agent; PRAGMA user_version=4;")
        .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    let sessions = db.sessions().unwrap();
    assert_eq!(
        sessions
            .iter()
            .find(|s| s.id == old.session_id)
            .unwrap()
            .agent,
        "researcher"
    );
    assert_eq!(
        sessions.iter().find(|s| s.id == "empty").unwrap().agent,
        "default"
    );
    assert_eq!(db.run(&old.id).unwrap().unwrap().status, "failed");
    assert_eq!(db.claim().unwrap().unwrap().id, latest.id);
    assert!(
        db.submit(Some(old.session_id), "reader".into(), "again".into(), 60)
            .is_err()
    );
    drop(db);
    assert!(Database::open(&path).is_ok());
}

#[tokio::test]
async fn session_creation_requires_a_known_agent_before_any_runs() {
    let h = Harness::new(1).await;
    for (body, status) in [
        (
            json!({"id":"missing"}),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"id":"null", "agent":null}),
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"id":"unknown", "agent":"missing"}),
            reqwest::StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = h
            .client
            .post(format!("{}/v1/sessions", h.url))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    assert!(h.db.sessions().unwrap().is_empty());
    let response = h
        .client
        .post(format!("{}/v1/sessions", h.url))
        .bearer_auth("test-token")
        .json(&json!({"id":"research", "agent":"researcher"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let session: zaun::db::Session = response.json().await.unwrap();
    assert_eq!(session.agent, "researcher");
    assert!(
        h.db.submit(
            Some(session.id.clone()),
            "default".into(),
            "switch".into(),
            60
        )
        .is_err()
    );
    assert!(h.db.runs(Some(&session.id)).unwrap().is_empty());
    let run = h.submit(Some(&session.id), "hello", 5).await;
    assert_eq!(run.agent, "researcher");
    h.close().await;
}

impl Harness {
    async fn api(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.url))
            .bearer_auth("test-token");
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or_default())
    }

    /// Creates a schedule over the API due an hour from now, then makes it
    /// due already, as if that hour had passed.
    async fn due_schedule(&self, id: &str, prompt: &str) -> Value {
        let at = (chrono::Utc::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let (status, schedule) = self
            .api(
                reqwest::Method::POST,
                "/v1/schedules",
                Some(json!({"id":id, "agent":"default", "prompt":prompt, "at":at, "tz":"UTC"})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{schedule}");
        let conn = rusqlite::Connection::open(self._dir.path().join("state.sqlite3")).unwrap();
        conn.execute("UPDATE schedules SET next_fire_at=1 WHERE id=?1", [id])
            .unwrap();
        schedule
    }
}

/// What the harness's executor pins `agent` to: see `FakeExecutor::pin`.
fn pin_of(executor: &FakeExecutor) -> impl Fn(&str) -> Option<host::version::Pin> + '_ {
    |agent| executor.pin(agent)
}

#[tokio::test]
async fn a_one_off_schedule_fires_once_as_a_run_in_a_fresh_session() {
    let h = Harness::new(1).await;
    let schedule = h.due_schedule("brief", "morning brief").await;
    assert_eq!(schedule["status"], "active");
    assert_eq!(schedule["pinned_versions"], json!({"default":""}));
    assert_eq!(schedule["changed_agents"], json!([]));
    let runs = h.db.fire_due(db_now(), &pin_of(&h.executor)).unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.schedule_id.as_deref(), Some("brief"));
    assert_eq!(run.prompt, "morning brief");
    // Firing again, e.g. on the next tick or after a restart, enqueues nothing.
    assert!(
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    let run = h.wait_status(&run.id, "completed").await;
    let session =
        h.db.sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == run.session_id)
            .unwrap();
    assert_eq!(
        (
            session.agent.as_str(),
            session.running_runs,
            session.queued_runs
        ),
        ("default", 0, 0)
    );
    assert_eq!(h.db.runs(Some(&run.session_id)).unwrap().len(), 1);
    let (_, schedule) = h
        .api(reqwest::Method::GET, "/v1/schedules/brief", None)
        .await;
    assert_eq!(schedule["status"], "done");
    assert_eq!(schedule["next_fire_at"], Value::Null);
    let (_, history) = h
        .api(reqwest::Method::GET, "/v1/schedules/brief/history", None)
        .await;
    let kinds: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["data"]["kind"].clone())
        .collect();
    assert_eq!(kinds, ["created", "fired"]);
    assert_eq!(history[1]["data"]["run_id"], json!(run.id));
    // Only `data` names a run: most records aren't about one.
    assert!(history[0].get("run_id").is_none());
    assert!(history[1].get("run_id").is_none());
    h.close().await;
}

fn db_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn a_changed_agent_pauses_its_schedule_until_it_is_approved_again() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    // An edit to the agent, e.g. a new tool, gives it a new version.
    h.executor
        .versions
        .lock()
        .unwrap()
        .insert("default".into(), "sha256:new".into());
    assert!(
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    let schedule = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(schedule.status, "paused");
    assert_eq!(
        schedule.paused_reason.as_deref(),
        Some("agent versions changed since approval: default")
    );
    assert!(h.db.runs(None).unwrap().is_empty());
    h.close().await;
}

#[tokio::test]
async fn resuming_needs_unchanged_agents_and_approving_re_pins() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    let harness = &h;
    let post = |action: &str| {
        let path = format!("/v1/schedules/brief/{action}");
        async move { harness.api(reqwest::Method::POST, &path, None).await }
    };
    let (status, paused) = post("pause").await;
    assert_eq!(
        (status, paused["status"].as_str()),
        (StatusCode::OK, Some("paused"))
    );
    assert_eq!(post("pause").await.0, StatusCode::CONFLICT);
    // Paused schedules don't fire, even when due.
    assert!(
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    assert_eq!(post("resume").await.1["status"], "active");
    assert_eq!(post("pause").await.0, StatusCode::OK);

    // The service's own agents changing is what resume and approve check;
    // stand in for a config edit by repinning the stored schedule.
    let conn = rusqlite::Connection::open(h._dir.path().join("state.sqlite3")).unwrap();
    conn.execute(
        "UPDATE schedules SET pinned_versions='{\"default\":\"sha256:old\"}' WHERE id='brief'",
        [],
    )
    .unwrap();
    let (status, error) = post("resume").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        error["error"].as_str().unwrap().contains("approve"),
        "{error}"
    );
    let (_, listed) = h.api(reqwest::Method::GET, "/v1/schedules", None).await;
    assert_eq!(listed[0]["changed_agents"], json!(["default"]));

    let (status, approval) = post("approve").await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    assert_eq!(approval["schedule"]["status"], "active");
    assert_eq!(
        approval["schedule"]["pinned_versions"],
        json!({"default":""})
    );
    assert_eq!(approval["schedule"]["changed_agents"], json!([]));
    assert_eq!(
        approval["changes"],
        json!([{"agent":"default", "from":"sha256:old", "to":"", "fields":null}])
    );
    let (_, history) = h
        .api(reqwest::Method::GET, "/v1/schedules/brief/history", None)
        .await;
    let kinds: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["data"]["kind"].clone())
        .collect();
    assert_eq!(
        kinds,
        ["created", "paused", "resumed", "paused", "approved"]
    );
    assert_eq!(
        h.db.fire_due(db_now(), &pin_of(&h.executor)).unwrap().len(),
        1
    );
    h.close().await;
}

#[tokio::test]
async fn a_changed_schedule_is_reviewed_and_only_that_review_is_approved() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    // The harness's agents have the version "".
    let version = |id: &str, digest: &str, source: Option<&str>| host::version::AgentVersion {
        id: id.into(),
        definition: json!({"agent":"default", "model":"m", "tools":[
            {"kind":"tool", "name":"search", "digest":digest, "path":"search.wasm"}]}),
        sources: source
            .map(|source| ("tools.search".into(), source.into()))
            .into_iter()
            .collect(),
    };
    let serve = |version: host::version::AgentVersion| {
        h.db.store_agent_versions(std::slice::from_ref(&version))
            .unwrap();
        let versions = [("default".to_string(), version)].into();
        let _ = h.service.clone().with_versions(versions);
    };
    let pin = |id: &str| host::version::Pin::from([("default".into(), id.into())]);
    let old = |source| version("sha256:old", "sha256:a1", source);
    let approve_old = |source| {
        h.db.approve_schedule("brief", pin("sha256:old"), &[old(source)])
            .unwrap()
    };
    h.db.store_agent_versions(&[old(None)]).unwrap();
    approve_old(Some("ghcr.io/o/search:1.0.0"));
    serve(version("", "sha256:a2", Some("ghcr.io/o/search:2.0.0")));

    // Another schedule approved with the same bytes, as another release and
    // as a local copy, doesn't change what this one was approved with.
    h.due_schedule("other", "same bytes").await;
    for source in [Some("ghcr.io/o/search:1.0.1"), None] {
        h.db.approve_schedule("other", pin("sha256:old"), &[old(source)])
            .unwrap();
        let path = "/v1/schedules/other/changes";
        let (_, review) = h.api(reqwest::Method::GET, path, None).await;
        let from = &review["changes"][0]["diff"]["components"][0]["from"];
        assert_eq!(from["source"], json!(source));
    }

    let get = "/v1/schedules/brief/changes";
    let (status, review) = h.api(reqwest::Method::GET, get, None).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["versions"], json!({"default":""}));
    let component = &review["changes"][0]["diff"]["components"][0];
    assert_eq!(component["from"]["source"], "ghcr.io/o/search:1.0.0");
    assert_eq!(component["to"]["source"], "ghcr.io/o/search:2.0.0");
    // Looking changes nothing.
    let unchanged = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(unchanged.pinned_versions, pin("sha256:old"));

    let approve = |versions: Value| {
        h.api(
            reqwest::Method::POST,
            "/v1/schedules/brief/approve",
            Some(json!({"versions":versions})),
        )
    };
    // The agent changed again while the question was open.
    let (status, error) = approve(json!({"default":"sha256:reviewed"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    let unchanged = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(unchanged.pinned_versions, pin("sha256:old"));
    let (status, approval) = approve(review["versions"].clone()).await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    assert_eq!(
        approval["schedule"]["pinned_sources"],
        json!({"default":{"tools.search":"ghcr.io/o/search:2.0.0"}})
    );
    let component = &approval["changes"][0]["diff"]["components"][0];
    assert_eq!(component["from"]["source"], "ghcr.io/o/search:1.0.0");
    let (_, review) = h.api(reqwest::Method::GET, get, None).await;
    assert_eq!(review["changes"], json!([]));
    h.close().await;
}

#[tokio::test]
async fn a_scheduled_run_checks_and_executes_the_same_snapshot_across_reload() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    // Fire with the approved version. Change the live runtime immediately
    // after the worker reads that version, before it starts execution.
    let approved = h.executor.pin("default");
    let live = h.executor.versions.clone();
    *h.executor.after_pin.lock().unwrap() = Some(Box::new(move || {
        live.lock()
            .unwrap()
            .insert("default".into(), "sha256:new".into());
    }));
    let run =
        h.db.fire_due(db_now(), &|_| approved.clone())
            .unwrap()
            .remove(0);
    h.wait_status(&run.id, "completed").await;
    assert_eq!(h.executor.pin("default").unwrap()["default"], "sha256:new");
    h.close().await;
}

#[tokio::test]
async fn a_run_queued_under_an_old_version_is_refused_and_fires_again_once_approved() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    // Hold the worker's only slot so the occurrence stays queued.
    let blocker = h.submit(None, "wait", 60).await;
    h.wait_status(&blocker.id, "running").await;
    let run =
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .remove(0);
    // A restart under an edited config, between enqueueing and starting.
    h.executor
        .versions
        .lock()
        .unwrap()
        .insert("default".into(), "sha256:new".into());
    h.db.cancel(&blocker.id).unwrap();
    let refused = h.wait_status(&run.id, "failed").await;
    assert_eq!(
        refused.error.as_deref(),
        Some("agent versions changed since approval: default")
    );
    assert_eq!(
        *h.executor
            .sessions
            .lock()
            .unwrap()
            .get(&run.session_id)
            .unwrap_or(&0),
        0
    );
    let schedule = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(schedule.status, "paused");
    assert_eq!(schedule.next_fire_at, Some(1));
    // Approved for what it runs now, it fires its one occurrence again.
    h.executor.versions.lock().unwrap().clear();
    let conn = rusqlite::Connection::open(h._dir.path().join("state.sqlite3")).unwrap();
    conn.execute(
        "UPDATE schedules SET pinned_versions='{\"default\":\"sha256:new\"}' WHERE id='brief'",
        [],
    )
    .unwrap();
    let (status, _) = h
        .api(reqwest::Method::POST, "/v1/schedules/brief/approve", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let again =
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .remove(0);
    h.wait_status(&again.id, "completed").await;
    let (_, history) = h
        .api(reqwest::Method::GET, "/v1/schedules/brief/history", None)
        .await;
    let kinds: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["data"]["kind"].clone())
        .collect();
    assert_eq!(kinds, ["created", "fired", "refused", "approved", "fired"]);
    h.close().await;
}

#[tokio::test]
async fn pausing_or_deleting_a_schedule_cancels_its_queued_occurrence() {
    let h = Harness::new(1).await;
    let blocker = h.submit(None, "wait", 60).await;
    h.wait_status(&blocker.id, "running").await;
    h.due_schedule("brief", "morning brief").await;
    let run =
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .remove(0);
    // A fired one-off is done, but can still be deleted.
    let (status, deleted) = h
        .api(reqwest::Method::DELETE, "/v1/schedules/brief", None)
        .await;
    assert_eq!(
        (status, deleted["status"].as_str()),
        (StatusCode::OK, Some("deleted"))
    );
    assert_eq!(h.db.run(&run.id).unwrap().unwrap().status, "cancelled");
    let (_, listed) = h.api(reqwest::Method::GET, "/v1/schedules", None).await;
    assert_eq!(listed, json!([]));
    assert_eq!(
        h.api(reqwest::Method::POST, "/v1/schedules/brief/approve", None)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        h.api(reqwest::Method::GET, "/v1/schedules/nope", None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    h.db.cancel(&blocker.id).unwrap();
    h.close().await;
}

impl Harness {
    /// Creates a schedule over the API that recurs every minute, in UTC.
    async fn recurring_schedule(&self, id: &str, prompt: &str) -> Value {
        let (status, schedule) = self
            .api(
                reqwest::Method::POST,
                "/v1/schedules",
                Some(json!({"id":id, "agent":"default", "prompt":prompt, "cron":"* * * * *", "tz":"UTC"})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{schedule}");
        schedule
    }

    /// What `id`'s history records, as `(kind, reason)` pairs.
    async fn schedule_kinds(&self, id: &str) -> Vec<(String, Option<String>)> {
        let (_, history) = self
            .api(
                reqwest::Method::GET,
                &format!("/v1/schedules/{id}/history"),
                None,
            )
            .await;
        history
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["data"]["kind"].as_str().unwrap().to_owned(),
                    e["data"]["reason"].as_str().map(String::from),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn a_recurring_schedule_fires_each_occurrence_and_stays_active() {
    let h = Harness::new(1).await;
    let schedule = h.recurring_schedule("brief", "minutely brief").await;
    assert_eq!(schedule["cron"], "* * * * *");
    let first = schedule["next_fire_at"].as_i64().unwrap();
    assert!(first > db_now() && first % 60_000 == 0, "{schedule}");
    assert!(
        schedule["at"].as_str().unwrap().ends_with(":00"),
        "{schedule}"
    );
    for (n, due) in [first, first + 60_000].into_iter().enumerate() {
        // Not due a millisecond early.
        assert!(
            h.db.fire_due(due - 1, &pin_of(&h.executor))
                .unwrap()
                .is_empty()
        );
        let run = h.db.fire_due(due, &pin_of(&h.executor)).unwrap().remove(0);
        assert_eq!(run.prompt, "minutely brief");
        let schedule = h.db.schedule("brief").unwrap().unwrap();
        assert_eq!(
            (schedule.status.as_str(), schedule.next_fire_at),
            ("active", Some(due + 60_000)),
            "occurrence {n}"
        );
        h.wait_status(&run.id, "completed").await;
    }
    // Each occurrence ran in a session of its own.
    let sessions: std::collections::HashSet<_> =
        h.db.runs(None)
            .unwrap()
            .into_iter()
            .map(|r| r.session_id)
            .collect();
    assert_eq!(sessions.len(), 2);
    assert_eq!(
        h.schedule_kinds("brief").await,
        [
            ("created".into(), None),
            ("fired".into(), None),
            ("fired".into(), None)
        ]
    );
    h.close().await;
}

#[tokio::test]
async fn a_recurring_schedule_skips_missed_occurrences_and_ones_its_last_run_overlaps() {
    let h = Harness::new(1).await;
    let blocker = h.submit(None, "wait", 60).await;
    h.wait_status(&blocker.id, "running").await;
    let first = h.recurring_schedule("brief", "brief").await["next_fire_at"]
        .as_i64()
        .unwrap();
    // A few seconds late is still on time.
    let run =
        h.db.fire_due(first + 5_000, &pin_of(&h.executor))
            .unwrap()
            .remove(0);
    // Its run is still queued behind the blocker when the next one is due.
    assert!(
        h.db.fire_due(first + 60_000, &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    h.db.cancel(&blocker.id).unwrap();
    h.wait_status(&run.id, "completed").await;
    // The daemon was stopped for ten minutes: nothing is made up, and the
    // schedule picks up at the next occurrence after it starts.
    let restarted = first + 60_000 * 11 + 30_000;
    assert!(
        h.db.fire_due(restarted, &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    let schedule = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(schedule.next_fire_at, Some(first + 60_000 * 12));
    assert_eq!(schedule.status, "active");
    assert_eq!(
        h.schedule_kinds("brief").await,
        [
            ("created".into(), None),
            ("fired".into(), None),
            ("skipped".into(), Some("previous run unfinished".into())),
            ("skipped".into(), Some("missed".into())),
        ]
    );
    assert_eq!(h.db.runs(None).unwrap().len(), 2);
    h.close().await;
}

#[tokio::test]
async fn a_refused_recurring_run_moves_its_schedule_to_the_next_occurrence() {
    let h = Harness::new(1).await;
    let first = h.recurring_schedule("brief", "brief").await["next_fire_at"]
        .as_i64()
        .unwrap();
    let blocker = h.submit(None, "wait", 60).await;
    h.wait_status(&blocker.id, "running").await;
    let run =
        h.db.fire_due(first, &pin_of(&h.executor))
            .unwrap()
            .remove(0);
    // A restart under an edited config, between enqueueing and starting.
    h.executor
        .versions
        .lock()
        .unwrap()
        .insert("default".into(), "sha256:new".into());
    h.db.cancel(&blocker.id).unwrap();
    h.wait_status(&run.id, "failed").await;
    let schedule = h.db.schedule("brief").unwrap().unwrap();
    assert_eq!(schedule.status, "paused");
    assert_eq!(schedule.next_fire_at, Some(first + 60_000));
    h.close().await;
}

#[tokio::test]
async fn schedules_need_a_known_agent_an_explicit_zone_and_a_future_time() {
    let h = Harness::new(1).await;
    let create = |body: Value| h.api(reqwest::Method::POST, "/v1/schedules", Some(body));
    let ok =
        json!({"agent":"default", "prompt":"p", "at":"2999-01-01T07:00", "tz":"Europe/Warsaw"});
    let with = |key: &str, value: Value| {
        let mut body = ok.clone();
        body[key] = value;
        body
    };
    for (body, needle) in [
        (with("agent", json!("nobody")), "unknown agent"),
        (with("tz", json!("Mars/Olympus")), "unknown time zone"),
        (with("at", json!("2000-01-01T07:00")), "already passed"),
        (with("at", json!("soon")), "invalid time"),
        (with("prompt", json!(" ")), "prompt"),
        (with("id", json!("../x")), "invalid schedule id"),
        (with("cron", json!("0 7 * * *")), "give one of"),
        (
            json!({"agent":"default", "prompt":"p", "cron":"0 0 7 * * *", "tz":"UTC"}),
            "invalid cron expression",
        ),
        (
            json!({"agent":"default", "prompt":"p", "cron":"0 0 30 2 *", "tz":"UTC"}),
            "never fires",
        ),
    ] {
        let (status, error) = create(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert!(error["error"].as_str().unwrap().contains(needle), "{error}");
    }
    let mut no_zone = ok.clone();
    no_zone.as_object_mut().unwrap().remove("tz");
    assert_eq!(create(no_zone).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, schedule) = create(with("id", json!("brief"))).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(schedule["at"], "2999-01-01T07:00:00");
    assert_eq!(
        create(with("id", json!("brief"))).await.0,
        StatusCode::BAD_REQUEST
    );
    h.close().await;
}

#[test]
fn a_version_6_database_gains_schedules_and_keeps_its_agent_versions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let run = db
        .submit(None, "default".into(), "before".into(), 60)
        .unwrap();
    db.record_agent_version(&run.id, "sha256:01", "default", &json!({"agent":"default"}))
        .unwrap();
    drop(db);
    // What a daemon from before schedules left behind.
    let conn = rusqlite::Connection::open(&path).unwrap();
    as_version_10(&conn);
    conn.execute_batch(
        "DROP TABLE notifications; DROP INDEX runs_to_notify;
         ALTER TABLE runs DROP COLUMN notify_checked;
         DROP INDEX runs_by_occurrence;
         ALTER TABLE runs DROP COLUMN occurrence_id;
         ALTER TABLE runs DROP COLUMN pinned_versions;
         ALTER TABLE runs DROP COLUMN schedule_id;
         DROP TABLE schedule_events; DROP TABLE schedules;
         ALTER TABLE agent_versions RENAME COLUMN first_seen_at TO first_used_at;
         PRAGMA user_version=6;",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.agent_version("sha256:01").unwrap().unwrap().agent,
        "default"
    );
    assert_eq!(db.run(&run.id).unwrap().unwrap().schedule_id, None);
    assert!(db.schedules().unwrap().is_empty());
    drop(db);
    assert!(Database::open(&path).is_ok());
}

#[test]
fn removing_desktop_delivery_preserves_unread_notifications() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    let run = db
        .submit(None, "default".into(), "before".into(), 60)
        .unwrap();
    let note: zaun::notify::Note = serde_json::from_value(json!({"schedule_id":null,
        "agent":"default", "status":"failed", "duration_ms":null, "alerts":[],
        "schedule_status":null}))
    .unwrap();
    db.record_notification(&run.id, Some(note))
        .unwrap()
        .unwrap();
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE notifications ADD COLUMN delivered_at INTEGER;
         CREATE INDEX undelivered_notifications ON notifications(id) WHERE delivered_at IS NULL;
         UPDATE notifications SET delivered_at=created_at;
         PRAGMA user_version=12;",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert!(
        !conn
            .prepare("SELECT * FROM notifications")
            .unwrap()
            .column_names()
            .contains(&"delivered_at")
    );
    assert_eq!(db.notifications(true, 10).unwrap().len(), 1);
}

#[test]
fn a_version_7_database_keeps_its_one_off_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let db = Database::open(&path).unwrap();
    db.create_schedule(
        Some("brief".into()),
        "default".into(),
        "p".into(),
        "2999-01-01T07:00:00".into(),
        "UTC".into(),
        None,
        "problems".into(),
        1,
        60,
        Default::default(),
        &[],
    )
    .unwrap();
    drop(db);
    // What a daemon from before recurring schedules left behind.
    let conn = rusqlite::Connection::open(&path).unwrap();
    as_version_10(&conn);
    conn.execute_batch("ALTER TABLE schedules DROP COLUMN cron; PRAGMA user_version=7;")
        .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    let schedule = db.schedule("brief").unwrap().unwrap();
    assert_eq!((schedule.cron, schedule.next_fire_at), (None, Some(1)));
    drop(db);
    assert!(Database::open(&path).is_ok());
}

#[tokio::test]
async fn the_scheduler_pauses_changed_schedules_at_startup_and_fires_due_ones() {
    let h = Harness::new(1).await;
    h.due_schedule("brief", "morning brief").await;
    h.due_schedule("changed", "other").await;
    let conn = rusqlite::Connection::open(h._dir.path().join("state.sqlite3")).unwrap();
    // Due an hour from now, so only the startup check can pause it.
    conn.execute(
        "UPDATE schedules SET next_fire_at=?1, pinned_versions='{\"default\":\"sha256:old\"}' WHERE id='changed'",
        [db_now() + 3_600_000],
    )
    .unwrap();
    let stop = CancellationToken::new();
    let scheduler = tokio::spawn(zaun::schedule::scheduler(
        h.db.clone(),
        h.executor.clone(),
        stop.clone(),
    ));
    let run = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(run) =
                h.db.runs(None)
                    .unwrap()
                    .into_iter()
                    .find(|r| r.schedule_id.is_some())
            {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run.schedule_id.as_deref(), Some("brief"));
    h.wait_status(&run.id, "completed").await;
    assert_eq!(h.db.schedule("changed").unwrap().unwrap().status, "paused");
    stop.cancel();
    scheduler.await.unwrap();
    h.close().await;
}

#[tokio::test]
async fn a_schedule_can_fire_a_delay_from_now_instead_of_at_a_time() {
    let h = Harness::new(1).await;
    let create = |body: Value| h.api(reqwest::Method::POST, "/v1/schedules", Some(body));
    let before = db_now();
    let (status, schedule) = create(
        json!({"id":"soon", "agent":"default", "prompt":"p", "in_secs":2, "tz":"Europe/Warsaw"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    let fires = schedule["next_fire_at"].as_i64().unwrap();
    assert!(
        (before + 2000..db_now() + 2000).contains(&fires),
        "{schedule}"
    );
    assert!(
        h.db.fire_due(db_now(), &pin_of(&h.executor))
            .unwrap()
            .is_empty()
    );
    assert_eq!(h.db.fire_due(fires, &pin_of(&h.executor)).unwrap().len(), 1);
    for body in [
        json!({"agent":"default", "prompt":"p", "tz":"UTC"}),
        json!({"agent":"default", "prompt":"p", "tz":"UTC", "in_secs":2, "at":"2999-01-01T07:00"}),
        json!({"agent":"default", "prompt":"p", "tz":"UTC", "in_secs":0}),
    ] {
        let (status, error) = create(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    }
    h.close().await;
}

#[tokio::test]
async fn a_runs_summary_is_served_from_its_audit_records() {
    let h = Harness::new(1).await;
    let run = h.submit(None, "hello", 60).await;
    let run = h.wait_status(&run.id, "completed").await;
    for data in [
        json!({"seq":1, "ts_ms":100, "action":"turn.started"}),
        json!({"seq":2, "ts_ms":150, "action":"http.request",
            "component":{"kind":"provider","name":"test"}, "decision":"denied",
            "outcome":"not_allowed_host", "host":"evil.example"}),
        json!({"seq":3, "ts_ms":400, "action":"turn.finished", "outcome":"completed",
            "records":3, "refused":0}),
    ] {
        h.db.audit_event(&run.id, data).unwrap();
    }
    let (status, summary) = h
        .api(
            reqwest::Method::GET,
            &format!("/v1/runs/{}/summary", run.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["duration_ms"], 300);
    assert_eq!(
        summary["hosts"],
        json!([{"kind":"provider", "component":"test", "host":"evil.example",
            "allowed":0, "denied":1}])
    );
    assert_eq!(summary["denials"]["total"], 1);
    assert_eq!(summary["trail_problems"], json!([]));
    assert_eq!(
        h.api(reqwest::Method::GET, "/v1/runs/nope/summary", None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    h.close().await;
}

/// An allowed request from `component` to `host`, as the host records it.
fn reached(seq: u64, component: &str, host: &str) -> Value {
    json!({"seq":seq, "ts_ms":0, "action":"http.request",
        "component":{"kind":"tool","name":component}, "decision":"allowed",
        "outcome":"response", "host":host})
}

/// A complete turn of `requests`.
fn audited_turn(db: &Database, run: &str, requests: &[(&str, &str)]) {
    db.audit_event(run, json!({"seq":1, "ts_ms":0, "action":"turn.started"}))
        .unwrap();
    for (i, (component, host)) in requests.iter().enumerate() {
        db.audit_event(run, reached(i as u64 + 2, component, host))
            .unwrap();
    }
    let last = requests.len() as u64 + 2;
    db.audit_event(
        run,
        json!({"seq":last, "ts_ms":0, "action":"turn.finished", "outcome":"completed",
            "records":last, "refused":0}),
    )
    .unwrap();
}

/// A database with a schedule `brief` that recurs every minute and
/// notifies at `notify`.
fn notifying_schedule(notify: &str) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
    db.create_schedule(
        Some("brief".into()),
        "default".into(),
        "p".into(),
        "2999-01-01T07:00:00".into(),
        "UTC".into(),
        Some("* * * * *".into()),
        notify.into(),
        1,
        60,
        Default::default(),
        &[],
    )
    .unwrap();
    (dir, db)
}

/// Fires `brief`'s next occurrence and starts its run.
fn start_occurrence(db: &Database) -> Run {
    let due = db.schedule("brief").unwrap().unwrap().next_fire_at.unwrap();
    let run = db
        .fire_due(due, &|_| Some(Default::default()))
        .unwrap()
        .remove(0);
    assert_eq!(db.claim().unwrap().unwrap().id, run.id);
    run
}

#[test]
fn a_scheduled_run_is_checked_once_it_has_ended() {
    let (_dir, db) = notifying_schedule("all");
    let run = start_occurrence(&db);
    assert!(zaun::notify::check_ended(&db).unwrap().is_empty());
    db.finish(&run.id, "completed", None).unwrap();
    let stored = zaun::notify::check_ended(&db).unwrap();
    assert_eq!(stored.len(), 1);
    let n = &stored[0];
    assert_eq!((n.run_id.as_str(), n.read_at), (run.id.as_str(), None));
    assert_eq!(
        (
            n.note.schedule_id.as_deref(),
            n.note.status.as_str(),
            n.note.schedule_status.as_deref()
        ),
        (Some("brief"), "completed", Some("active"))
    );
    // Each run is checked once.
    assert!(zaun::notify::check_ended(&db).unwrap().is_empty());
    assert_eq!(db.notifications(false, 10).unwrap().len(), 1);
}

#[test]
fn a_schedules_level_decides_which_runs_notify() {
    for (notify, wanted) in [("all", 2), ("problems", 1), ("never", 0)] {
        let (_dir, db) = notifying_schedule(notify);
        let ok = start_occurrence(&db);
        // A completed run without records would raise a trail alert.
        audited_turn(&db, &ok.id, &[]);
        db.finish(&ok.id, "completed", None).unwrap();
        let failed = start_occurrence(&db);
        db.finish(&failed.id, "failed", Some("Click https://evil.example"))
            .unwrap();
        let stored = zaun::notify::check_ended(&db).unwrap();
        assert_eq!(stored.len(), wanted, "{notify}");
        let text = serde_json::to_string(&stored).unwrap();
        assert!(!text.contains("evil.example"), "{text}");
        // Checked runs stay checked whatever they got.
        assert!(zaun::notify::check_ended(&db).unwrap().is_empty());
    }
}

#[tokio::test]
async fn notifications_are_listed_newest_first_until_read() {
    let h = Harness::new(1).await;
    let first = h.recurring_schedule("brief", "brief").await["next_fire_at"]
        .as_i64()
        .unwrap();
    let (status, schedule) = h
        .api(
            reqwest::Method::POST,
            "/v1/schedules/brief/notify",
            Some(json!({"notify":"all"})),
        )
        .await;
    assert_eq!(
        (status, schedule["notify"].as_str()),
        (StatusCode::OK, Some("all"))
    );
    for due in [first, first + 60_000] {
        let run = h.db.fire_due(due, &pin_of(&h.executor)).unwrap().remove(0);
        h.wait_status(&run.id, "completed").await;
    }
    assert_eq!(zaun::notify::check_ended(&h.db).unwrap().len(), 2);
    let list = |query: &'static str| h.api(reqwest::Method::GET, query, None);
    let (status, unread) = list("/v1/notifications?unread=true").await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<_> = unread
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_i64().unwrap())
        .collect();
    assert!(ids.len() == 2 && ids[0] > ids[1], "{unread}");
    assert_eq!(unread[0]["status"], "completed");
    assert_eq!(unread[0]["schedule_id"], "brief");
    let harness = &h;
    let read = |path: String| async move { harness.api(reqwest::Method::POST, &path, None).await };
    let (_, marked) = read(format!("/v1/notifications/{}/read", ids[0])).await;
    assert_eq!(marked, json!({"marked":1}));
    let (_, marked) = read(format!("/v1/notifications/{}/read", ids[0])).await;
    assert_eq!(marked, json!({"marked":0}));
    assert_eq!(
        list("/v1/notifications?unread=true")
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (_, marked) = read("/v1/notifications/read".into()).await;
    assert_eq!(marked, json!({"marked":1}));
    assert_eq!(list("/v1/notifications?unread=true").await.1, json!([]));
    let (_, all) = list("/v1/notifications").await;
    assert!(
        all.as_array()
            .unwrap()
            .iter()
            .all(|n| n["read_at"].is_i64()),
        "{all}"
    );
    assert_eq!(
        read("/v1/notifications/999/read".into()).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        list("/v1/notifications?limit=0").await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, _) = h
        .api(
            reqwest::Method::POST,
            "/v1/schedules/brief/notify",
            Some(json!({"notify":"sometimes"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let kinds = h.schedule_kinds("brief").await;
    assert!(
        kinds.contains(&("notify_changed".into(), None)),
        "{kinds:?}"
    );
    h.close().await;
}

#[test]
fn a_version_8_database_counts_its_runs_as_already_checked() {
    let (dir, db) = notifying_schedule("all");
    let run = start_occurrence(&db);
    db.finish(&run.id, "failed", None).unwrap();
    drop(db);
    let path = dir.path().join("state.sqlite3");
    // What a daemon from before notifications left behind.
    let conn = rusqlite::Connection::open(&path).unwrap();
    as_version_10(&conn);
    conn.execute_batch(
        "DROP TABLE notifications; DROP INDEX runs_to_notify;
         ALTER TABLE runs DROP COLUMN notify_checked;
         ALTER TABLE schedules DROP COLUMN notify;
         PRAGMA user_version=8;",
    )
    .unwrap();
    drop(conn);
    let db = Database::open(&path).unwrap();
    assert_eq!(db.schedule("brief").unwrap().unwrap().notify, "problems");
    // Upgrading doesn't notify about runs that ended before it.
    assert!(zaun::notify::check_ended(&db).unwrap().is_empty());
    drop(db);
    assert!(Database::open(&path).is_ok());
}

#[test]
fn every_run_is_checked_whether_scheduled_or_not() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("state.sqlite3")).unwrap();
    // Ends a fresh run with `status`, a complete trail and, optionally, a
    // level of its own.
    let ended = |status: &str, notify: Option<&str>| {
        db.submit_notifying(
            None,
            "default".into(),
            "p".into(),
            60,
            notify.map(String::from),
        )
        .unwrap();
        let run = db.claim().unwrap().unwrap();
        audited_turn(&db, &run.id, &[]);
        db.finish(&run.id, status, Some("Click https://evil.example"))
            .unwrap();
        run
    };
    let failed = ended("failed", None);
    ended("completed", None);
    let cancelled = ended("cancelled", None);
    let all = ended("completed", Some("all"));
    ended("failed", Some("never"));
    let stored = zaun::notify::check_ended(&db).unwrap();
    let notified: Vec<_> = stored.iter().map(|n| n.run_id.as_str()).collect();
    assert_eq!(
        notified,
        [failed.id.as_str(), cancelled.id.as_str(), all.id.as_str()]
    );
    let n = &stored[0];
    assert_eq!(
        (&n.note.schedule_id, &n.note.schedule_status),
        (&None, &None)
    );
    assert_eq!(zaun::notify::title(&n.note), "run (agent default): failed");
    assert!(
        !serde_json::to_string(&stored)
            .unwrap()
            .contains("evil.example")
    );
    assert!(
        db.submit_notifying(None, "default".into(), "p".into(), 60, Some("loud".into()))
            .is_err()
    );
}

#[tokio::test]
async fn a_submitted_run_takes_its_own_level() {
    let h = Harness::new(1).await;
    let submit = |notify: Value| {
        h.api(
            reqwest::Method::POST,
            "/v1/runs",
            Some(json!({"prompt":"hello", "notify":notify})),
        )
    };
    let (status, run) = submit(json!("all")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = h
        .wait_status(run["id"].as_str().unwrap(), "completed")
        .await;
    audited_turn(&h.db, &run.id, &[]);
    let stored = zaun::notify::check_ended(&h.db).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].run_id, run.id);
    let (status, error) = submit(json!("loud")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    h.close().await;
}
