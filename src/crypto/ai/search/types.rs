use std::sync::atomic::AtomicU8;
use std::sync::Arc;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query: String,
    pub max_results: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchProvider {
    Brave,
    DuckDuckGo,
    Bing,
    BingNews,
    GoogleNews,
    JinaDdg,
    Tavily,
    Exa,
    Local,
}

#[derive(Debug, Clone)]
pub struct SearchBudget {
    pub brave_used: Arc<AtomicU8>,
    pub duckduckgo_used: Arc<AtomicU8>,
    pub bing_used: Arc<AtomicU8>,
    pub bing_news_used: Arc<AtomicU8>,
    pub google_news_used: Arc<AtomicU8>,
    pub jina_ddg_used: Arc<AtomicU8>,
    pub tavily_used: Arc<AtomicU8>,
    pub exa_used: Arc<AtomicU8>,
    pub local_used: Arc<AtomicU8>,
}

impl SearchBudget {
    pub fn new() -> Self {
        Self {
            brave_used: Arc::new(AtomicU8::new(0)),
            duckduckgo_used: Arc::new(AtomicU8::new(0)),
            bing_used: Arc::new(AtomicU8::new(0)),
            bing_news_used: Arc::new(AtomicU8::new(0)),
            google_news_used: Arc::new(AtomicU8::new(0)),
            jina_ddg_used: Arc::new(AtomicU8::new(0)),
            tavily_used: Arc::new(AtomicU8::new(0)),
            exa_used: Arc::new(AtomicU8::new(0)),
            local_used: Arc::new(AtomicU8::new(0)),
        }
    }
}
