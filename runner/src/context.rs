//! What the service lends a run's host tools: audit-trail reads and tool
//! searches.
use crate::audit;
use crate::db::{Database, Run};
use host::context::{Reply, RunContext};
use host::review::Installed;
use host::trails::Trail;

pub struct ExecutionContext {
    db: Database,
    run: Run,
}

impl ExecutionContext {
    pub(crate) fn new(db: Database, run: Run) -> Self {
        Self { db, run }
    }
}

impl RunContext for ExecutionContext {
    /// Never this run's own trail, or its session's: a reviewer that could
    /// read its own run could be steered by what that run's tools did.
    fn audit_trail(&self, trail: Trail) -> Reply<'_> {
        Box::pin(async move {
            let own_run = self.run.id.clone();
            let own_session = self.run.session_id.clone();
            let review = self
                .db
                .blocking(move |db| {
                    Ok(match trail {
                        Trail::Run(id) => match db.run(&id)? {
                            None => Err("no run with that id".to_string()),
                            Some(run) if run.id == own_run => {
                                Err("that's this run, so it can't review it".to_string())
                            }
                            Some(_) => {
                                let records = db.audit(&id)?;
                                let versions = db.versions_in(&records)?;
                                Ok(audit::review(&format!("run {id}"), &records, &versions))
                            }
                        },
                        Trail::Session(id) => {
                            if id == own_session {
                                Err("that's this run's session, so it can't review it".to_string())
                            } else {
                                match db.session_audit(&id)? {
                                    None => Err("no session with that id".to_string()),
                                    Some(records) => {
                                        let versions = db.versions_in(&records)?;
                                        Ok(audit::review(
                                            &format!("session {id}"),
                                            &records,
                                            &versions,
                                        ))
                                    }
                                }
                            }
                        }
                    })
                })
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "could not read an audit trail");
                    "could not read the audit trail".to_string()
                })??;
            tracing::info!("read an audit trail for review");
            Ok(review)
        })
    }

    /// Always the built-in catalog, never a file the agent names.
    fn search_tools(&self, query: String, installed: Vec<Installed>) -> Reply<'_> {
        Box::pin(async move {
            crate::catalog::answer(&query, installed).map_err(|error| {
                tracing::warn!(%error, "could not search for tools");
                "could not read the tool catalog".to_string()
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(seq: u64, action: &str) -> serde_json::Value {
        json!({"kind":"audit", "v":1, "seq":seq, "ts_ms":0, "action":action})
    }

    #[tokio::test]
    async fn audit_trails_are_readable_except_this_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("db")).unwrap();
        let other = db
            .submit(None, "default".into(), "other".into(), 30)
            .unwrap();
        db.claim().unwrap().unwrap();
        for (seq, action) in [(1, "turn.started"), (2, "turn.finished")] {
            db.audit_event(&other.id, record(seq, action)).unwrap();
        }
        db.submit(None, "run_auditor".into(), "review".into(), 30)
            .unwrap();
        let reviewer = db.claim().unwrap().unwrap();

        let context = ExecutionContext::new(db.clone(), reviewer.clone());

        let review = context
            .audit_trail(Trail::Run(other.id.clone()))
            .await
            .unwrap();
        assert!(review.starts_with(&format!("Audit trail of run {}: 2 records", other.id)));
        let review = context
            .audit_trail(Trail::Session(other.session_id.clone()))
            .await
            .unwrap();
        assert!(
            review.contains("\nTrail problems:\n- the turn reports"),
            "{review}"
        );

        for trail in [
            Trail::Run(reviewer.id.clone()),
            Trail::Session(reviewer.session_id.clone()),
        ] {
            let error = context.audit_trail(trail.clone()).await.unwrap_err();
            assert!(error.starts_with("that's this run"), "{trail:?}: {error}");
        }
        for trail in [Trail::Run("nope".into()), Trail::Session("nope".into())] {
            assert!(
                context
                    .audit_trail(trail)
                    .await
                    .unwrap_err()
                    .starts_with("no ")
            );
        }
    }
}
