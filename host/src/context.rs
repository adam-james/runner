//! Service-backed host capabilities. Guests never receive scheduler or database handles.
use std::{future::Future, pin::Pin};

pub type Reply<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

/// What the service lends a run's host tools.
pub trait RunContext: Send + Sync {
    /// `trail`'s audit records as text for a reviewing agent, or why the
    /// caller may not read them.
    fn audit_trail(&self, trail: crate::trails::Trail) -> Reply<'_> {
        let _ = trail;
        Box::pin(async { Err("audit trails aren't available here".into()) })
    }
    /// The tools matching `query`, as text: among `installed`, the config's
    /// own, then in the catalog.
    fn search_tools(&self, query: String, installed: Vec<crate::review::Installed>) -> Reply<'_> {
        let _ = (query, installed);
        Box::pin(async { Err("searching for tools isn't available here".into()) })
    }
}
