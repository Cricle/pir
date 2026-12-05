//! The JSON API the SPA reads.
//!
//! Every docs endpoint takes a `lang` query parameter (`en` or `zh`); an absent
//! or unknown value falls back to `en`.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::state::{AppState, DocMeta, SearchEntry};

#[derive(Debug, Serialize)]
struct SiteInfo {
    name: &'static str,
    description: &'static str,
    version: String,
    license: &'static str,
    protocol_version: i64,
    repository: String,
    docs_url: &'static str,
    crates_url: &'static str,
    langs: [&'static str; 2],
    /// Provider and model counts read from the embedded catalog at startup.
    catalog: crate::stats::CatalogStats,
    /// Providers with a built-in OAuth flow.
    oauth_providers: usize,
}

async fn site_info(State(state): State<AppState>) -> Json<SiteInfo> {
    Json(SiteInfo {
        name: "pir",
        description: "Pi coding agent, reimagined in Rust",
        version: state.config.version.clone(),
        license: "MIT OR Apache-2.0",
        protocol_version: state.config.protocol_version,
        repository: state.config.repo_url.clone(),
        docs_url: "https://docs.rs/pir-sdk",
        crates_url: "https://crates.io/crates/pir-sdk",
        langs: crate::state::LANGS,
        catalog: state.config.catalog.clone(),
        oauth_providers: crate::stats::oauth_providers(),
    })
}

#[derive(Debug, Deserialize)]
struct LangQuery {
    #[serde(default)]
    lang: Option<String>,
}

fn lang_of(query: &LangQuery) -> &str {
    query
        .lang
        .as_deref()
        .filter(|lang| crate::state::is_lang(lang))
        .unwrap_or("en")
}

async fn doc_list(
    State(state): State<AppState>,
    Query(query): Query<LangQuery>,
) -> Json<Vec<DocMeta>> {
    Json(state.doc_list(lang_of(&query)).await)
}

async fn doc_index(
    State(state): State<AppState>,
    Query(query): Query<LangQuery>,
) -> Json<Vec<SearchEntry>> {
    Json(state.search_entries(lang_of(&query)).await)
}

async fn doc_page(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Query(query): Query<LangQuery>,
) -> Response {
    match state.doc_page(lang_of(&query), &slug).await {
        Some(page) => Json(page).into_response(),
        None => (StatusCode::NOT_FOUND, "no such document").into_response(),
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/site", get(site_info))
        .route("/api/docs", get(doc_list))
        .route("/api/docs/index", get(doc_index))
        .route("/api/docs/{slug}", get(doc_page))
}
