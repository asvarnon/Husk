//! Manifest-driven integrations. Built-in TOML is compiled in and checked at
//! startup. Guilds enable an integration; they cannot upload a manifest.

pub mod command;
mod confirm;
mod executor;
mod guards;
mod manifest;
mod project;
mod store;
mod tool;
mod validate;
pub mod webhook;

pub use confirm::{cancel_id, new_token, PendingRecord, RedisPending};
pub use executor::Executor;
pub use manifest::Manifest;
pub use store::{parse_secrets_key, IntegrationStore};
pub use tool::{ManifestTool, OfferedTool};
pub use validate::load_builtin;

use crate::tools::{FetchUrlTool, ToolContext, ToolSet, WebSearchTool};
use std::sync::Arc;

/// Tools for one turn. Manifest tools the invoker cannot use are still present
/// so a call is refused in `call`, not treated as an unknown name.
pub async fn tools_for(
    cx: &ToolContext,
    searxng_url: Option<&str>,
    fetch_tool: Arc<FetchUrlTool>,
    manifests: &[Arc<Manifest>],
    executor: &Arc<Executor>,
    store: &Arc<IntegrationStore>,
) -> ToolSet {
    let mut tools = ToolSet::new();
    if let Some(url) = searxng_url {
        tools.push(Arc::new(WebSearchTool {
            base_url: url.to_string(),
        }));
    }
    tools.push(fetch_tool);
    for manifest in manifests {
        for op_name in manifest.ops.keys() {
            let inner = Arc::new(ManifestTool {
                llm_name: manifest.tool_name(op_name),
                manifest: manifest.clone(),
                op_name: op_name.clone(),
                executor: executor.clone(),
                store: store.clone(),
            });
            let show = inner.visible(cx).await;
            tools.push(Arc::new(OfferedTool { inner, show }));
        }
    }
    tools
}
