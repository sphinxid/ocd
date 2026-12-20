//! Perplexity (`plugin/websearch/perplexity.ts`, 2.6.4): the Search API, listed only while a key is connected.

use super::http::{TIMEOUT, check_status, optional_string, required_string, transport_error};
use super::{ProviderError, ProviderInfo, SearchProvider, SearchResult, WebSearchStore, js_date_parse};
use async_trait::async_trait;
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::sync::Arc;

pub const ENDPOINT: &str = "https://api.perplexity.ai/search";

pub struct PerplexityProvider {
    pub endpoint: String,
    client: reqwest::Client,
    store: Arc<dyn WebSearchStore>,
    user_agent: Arc<RwLock<String>>,
}

impl PerplexityProvider {
    pub fn new(client: reqwest::Client, store: Arc<dyn WebSearchStore>, user_agent: Arc<RwLock<String>>) -> Self {
        PerplexityProvider { endpoint: ENDPOINT.into(), client, store, user_agent }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }
}

/// `opencode/<App.version>`: the version is the third part of `App.useragent` (`opencode/<channel>/<version>/<name>`).
fn integration_header(user_agent: &str) -> String {
    format!("opencode/{}", user_agent.split('/').nth(2).unwrap_or_default())
}

/// `schemaBodyJson(SearchResponse)` mapping: `{results: [{title, url, snippet, date?}]}`.
pub fn decode(body: &str) -> Result<Vec<SearchResult>, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| format!("SyntaxError: {e}"))?;
    let results = value
        .as_object()
        .and_then(|o| o.get("results"))
        .and_then(Value::as_array)
        .ok_or_else(|| "[\"results\"]\n  Expected array".to_string())?;
    results
        .iter()
        .map(|item| {
            let item = item.as_object().ok_or("[\"results\"]\n  Expected object")?;
            let title = required_string(item, "title")?;
            let url = required_string(item, "url")?;
            let snippet = required_string(item, "snippet")?;
            let date = optional_string(item, "date")?;
            Ok(SearchResult {
                url,
                title: Some(title),
                content: Some(snippet).filter(|c| !c.is_empty()),
                published: date.filter(|d| !d.is_empty()).and_then(|d| js_date_parse(&d)),
            })
        })
        .collect()
}

#[async_trait]
impl SearchProvider for PerplexityProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo { id: "perplexity".into(), name: "Perplexity".into() }
    }

    fn requires_key(&self) -> bool {
        true
    }

    async fn execute(&self, query: &str) -> Result<Vec<SearchResult>, ProviderError> {
        let Some(key) = self.store.api_key("perplexity").await.filter(|k| !k.is_empty()) else {
            return Err(ProviderError::new("Connect Perplexity with an API key to use web search"));
        };
        let url = self.endpoint.clone();
        let user_agent = self.user_agent.read().clone();
        let body = json!({ "query": query, "max_results": 8 });
        let mut request = self
            .client
            .post(&url)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("User-Agent", &user_agent)
            .header("X-Pplx-Integration", integration_header(&user_agent))
            .header("Authorization", format!("Bearer {key}"))
            .body(body.to_string());
        for (k, v) in oc_util::trace::headers() {
            request = request.header(k, v);
        }
        let run = async {
            let response = request.send().await.map_err(|e| transport_error("POST", &url, &e))?;
            check_status(&response, "POST", &url)?;
            let text = response.text().await.map_err(|e| transport_error("POST", &url, &e))?;
            decode(&text).map_err(ProviderError::new)
        };
        match tokio::time::timeout(TIMEOUT, run).await {
            Ok(result) => result,
            Err(_) => Err(ProviderError::new("Perplexity web search request timed out")),
        }
    }
}
