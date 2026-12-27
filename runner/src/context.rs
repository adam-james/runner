//! What the service lends a run's host tools: tool searches.
use host::context::{Reply, RunContext};
use host::review::Installed;

pub struct ExecutionContext;

impl RunContext for ExecutionContext {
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
