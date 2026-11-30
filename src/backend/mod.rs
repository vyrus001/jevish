pub mod cdp;
pub mod process;

use crate::contracts::{ActionPlan, ExecutionResult, RawSnapshot};
use anyhow::Result;
use serde::Serialize;

/// Wall-clock time spent in one named sub-stage, for profiling only.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StageTiming {
    pub stage: String,
    pub ms: f64,
}

pub trait BrowserBackend {
    fn snapshot(&mut self) -> Result<RawSnapshot>;
    fn execute(&mut self, plan: &ActionPlan) -> Result<ExecutionResult>;
    /// Sub-stage timings recorded since the last call. Backends may return none.
    fn take_timings(&mut self) -> Vec<StageTiming> {
        Vec::new()
    }
    /// Read the given http(s) pages in background tabs of the same browser without
    /// touching the active page. One summary per URL, in order. `page_timeout_ms`
    /// bounds each page; the whole call is bounded by `page_timeout_ms` plus a small
    /// fixed overhead. Backends without support return an error.
    fn explore_pages(
        &mut self,
        _urls: &[String],
        _page_timeout_ms: u64,
    ) -> Result<Vec<crate::explore::PageSummary>> {
        anyhow::bail!("EXPLORE_UNSUPPORTED: backend cannot open background pages")
    }
}
