//! Manifest-driven integrations. Curated catalog TOML is compiled in and
//! checked at startup. Extra manifests load from `HUSK_MANIFESTS_DIR` without
//! a rebuild. The bot owner can onboard a custom manifest from Discord.

pub mod catalog;
pub mod command;
mod confirm;
mod diagnostic;
mod executor;
mod guards;
mod inspect;
mod manifest;
mod project;
pub mod registry;
mod ssrf;
mod store;
mod tool;
mod validate;
pub mod webhook;

#[cfg(test)]
mod flagship;

pub use crate::tools::OfferedTool;
pub use catalog::{check_manifests_with, load_runtime};
pub use confirm::{cancel_id, new_token, PendingRecord, RedisPending};
pub use executor::Executor;
pub use manifest::Manifest;
pub(crate) use project::label_untrusted;
pub use registry::{onboarded_dir_for_state, LiveRegistry};
pub use ssrf::Allowlist;
pub use store::{parse_secrets_key, IntegrationStore};
pub use tool::ManifestTool;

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
    admin: crate::discord_admin::actions::AdminDeps,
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
    crate::discord_admin::register_tools(&mut tools, cx, admin).await;
    tools
}
