use async_trait::async_trait;
use serde_json::json;

use super::{Tool, ToolContext, ToolOutcome};

/// SearXNG search. Uses the shared HTTP client, which is allowed to reach the LAN.
pub struct WebSearchTool {
    pub base_url: String,
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn definition(&self) -> serde_json::Value {
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search the web for current information. Results are short snippets. To read a result page, call fetch_url with its URL.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "The search query"}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }
        })
    }

    async fn call(&self, cx: &ToolContext, args: serde_json::Value) -> ToolOutcome {
        let Some(query) = args
            .get("query")
            .and_then(|v| v.as_str())
            .filter(|q| !q.trim().is_empty())
        else {
            return ToolOutcome::Result(
                "error: web_search tool call missing query argument".to_string(),
            );
        };
        tracing::info!(query, "web_search");
        match crate::search::web_search(&cx.http, &self.base_url, query).await {
            Ok(text) => ToolOutcome::Result(text),
            Err(e) => ToolOutcome::Result(format!("error: web_search failed: {e}")),
        }
    }
}
