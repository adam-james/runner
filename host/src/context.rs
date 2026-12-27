//! Service-backed host capabilities. Guests never receive scheduler or database handles.
use std::{future::Future, pin::Pin};

pub type Reply<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

/// What the service lends a run's host tools.
pub trait RunContext: Send + Sync {
    /// The tools matching `query`, as text: among `installed`, the config's
    /// own, then in the catalog.
    fn search_tools(&self, query: String, installed: Vec<crate::review::Installed>) -> Reply<'_> {
        let _ = (query, installed);
        Box::pin(async { Err("searching for tools isn't available here".into()) })
    }
}
