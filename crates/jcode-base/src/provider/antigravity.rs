//! Antigravity pure protocol types plus the credentialed catalog fetch
//! (compatibility shim).
//!
//! The Antigravity provider *runtime* (`AntigravityProvider`) now lives in the
//! downstream `jcode-provider-antigravity-runtime` crate so provider edits do
//! not rebuild the base -> app-core -> tui spine. The binary's composition
//! root registers it via [`crate::provider::external`].
//!
//! Base keeps two things here:
//! - re-exports of the pure request/response types and helpers (from
//!   `jcode-provider-antigravity`) at their historical paths, and
//! - the credentialed `fetchAvailableModels` catalog snapshot, because base's
//!   `/usage` report needs per-model quota data without a runtime instance.

use crate::auth::antigravity as antigravity_auth;
use anyhow::{Context, Result};
use chrono::Utc;

pub use jcode_provider_antigravity::is_known_model;
pub use jcode_provider_antigravity::{
    AVAILABLE_MODELS, CatalogModel, CatalogSnapshot, DEFAULT_FALLBACK_MODEL,
    FetchAvailableModelsResponse, PersistedCatalog, X_GOOG_API_CLIENT,
    antigravity_compatible_schema, antigravity_user_agent, catalog_is_stale, catalog_model_detail,
    client_metadata_header, fetch_models_api_url, is_retryable_empty_turn,
    merge_antigravity_model_ids, parse_fetch_available_models_response, remap_unsupported_model,
};

/// Path of the persisted warm-catalog cache shared by the runtime crate and
/// base's `/usage` report.
pub fn persisted_catalog_path() -> Result<std::path::PathBuf> {
    catalog_path_for(
        antigravity_auth::load_tokens()
            .ok()
            .and_then(|t| t.normalized_email()),
    )
}

fn catalog_path_for(email: Option<String>) -> Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    // Never reuse the legacy unscoped file, even for an anonymous login.
    // Hash the address because the path may appear in diagnostics.
    let key = email.map_or_else(
        || "anonymous".into(),
        |email| format!("{:x}", Sha256::digest(email)),
    );
    Ok(crate::storage::app_config_dir()?.join(format!("antigravity_models_cache_{key}.json")))
}

/// Load the persisted warm catalog, if present, non-empty, and fetched from
/// the currently resolved Cloud Code endpoint. A catalog cached from a
/// different endpoint (e.g. after an endpoint default change or a new
/// `JCODE_ANTIGRAVITY_ENDPOINT`) is discarded rather than served stale: the
/// set of models an endpoint serves is endpoint-specific, so reusing it could
/// offer a model id the current endpoint cannot actually serve.
pub fn load_persisted_catalog() -> Option<PersistedCatalog> {
    read_catalog(persisted_catalog_path().ok()?)
}

/// Read quotas for the same credential the header is about to display.
pub fn load_catalog_for_account(
    tokens: &antigravity_auth::AntigravityTokens,
) -> Option<PersistedCatalog> {
    read_catalog(catalog_path_for(tokens.normalized_email()).ok()?)
}

fn read_catalog(path: std::path::PathBuf) -> Option<PersistedCatalog> {
    crate::storage::read_json(&path)
        .ok()
        .filter(|catalog: &PersistedCatalog| {
            !catalog.models.is_empty()
                && jcode_provider_antigravity::catalog_matches_current_endpoint(catalog)
        })
}

// Keep field order and omission rules identical to PersistedCatalog.
#[derive(serde::Serialize)]
struct PersistedCatalogRef<'a> {
    models: &'a [CatalogModel],
    fetched_at_rfc3339: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
}

#[derive(serde::Serialize)]
struct FetchAvailableModelsRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
}

impl<'a> FetchAvailableModelsRequest<'a> {
    fn new(project_id: Option<&'a str>) -> Self {
        Self {
            project: project_id.filter(|value| !value.trim().is_empty()),
        }
    }
}

/// Persist the warm catalog so later processes skip the cold fetch.
pub fn persist_catalog(snapshot: &CatalogSnapshot) {
    persist_catalog_at(snapshot, persisted_catalog_path());
}

fn persist_catalog_at(snapshot: &CatalogSnapshot, path: Result<std::path::PathBuf>) {
    if snapshot.models.is_empty() {
        return;
    }
    let Ok(path) = path else {
        return;
    };
    let payload = PersistedCatalogRef {
        models: &snapshot.models,
        fetched_at_rfc3339: Utc::now().to_rfc3339(),
        default_model_id: snapshot.default_model_id.as_deref(),
        endpoint: Some(jcode_provider_antigravity::antigravity_endpoint()),
    };
    if let Err(error) = crate::storage::write_json(&path, &payload) {
        crate::logging::warn(&format!(
            "Failed to persist Antigravity model catalog {}: {}",
            path.display(),
            error
        ));
    }
}

async fn fetch_available_models_with_project(
    client: &reqwest::Client,
    access_token: &str,
    project_id: Option<&str>,
) -> Result<CatalogSnapshot> {
    let request = FetchAvailableModelsRequest::new(project_id);

    let response = client
        .post(fetch_models_api_url())
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", access_token),
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, antigravity_user_agent())
        .header(
            reqwest::header::HeaderName::from_static("x-goog-api-client"),
            X_GOOG_API_CLIENT,
        )
        .header(
            reqwest::header::HeaderName::from_static("client-metadata"),
            client_metadata_header(),
        )
        .json(&request)
        .send()
        .await
        .context("Failed to fetch Antigravity model catalog")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = crate::util::http_error_body(response, "HTTP error").await;
        anyhow::bail!(
            "Antigravity model catalog request failed ({}): {}",
            status,
            body.trim()
        );
    }

    let parsed: FetchAvailableModelsResponse = response
        .json()
        .await
        .context("Failed to decode Antigravity model catalog response")?;
    Ok(parse_fetch_available_models_response(&parsed))
}

/// Fetch the live Antigravity model catalog using the resolved Google OAuth
/// credential, trying the stored project id, then a freshly-resolved project
/// id, then no project.
///
/// Shared by the runtime crate's prefetch/doctor paths and base's `/usage`
/// report (per-model `remaining_fraction` quota + reset times).
pub async fn fetch_catalog_snapshot(client: &reqwest::Client) -> Result<CatalogSnapshot> {
    fetch_catalog_for_account(client, antigravity_auth::load_tokens()?).await
}

pub(crate) async fn fetch_catalog_for_account(
    client: &reqwest::Client,
    tokens: antigravity_auth::AntigravityTokens,
) -> Result<CatalogSnapshot> {
    // Cockpit can switch accounts while a request is in flight.
    let account = tokens.normalized_email();
    let tokens = antigravity_auth::refresh_if_expired(tokens).await?;
    let refreshed = tokens.normalized_email();
    if account.is_some() && refreshed != account {
        anyhow::bail!("Antigravity account changed during refresh");
    }
    let path = catalog_path_for(refreshed);
    let snapshot = fetch_with_tokens(client, tokens).await?;
    persist_catalog_at(&snapshot, path);
    Ok(snapshot)
}

async fn fetch_with_tokens(
    client: &reqwest::Client,
    mut tokens: antigravity_auth::AntigravityTokens,
) -> Result<CatalogSnapshot> {
    if let Some(project_id) = tokens
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && let Ok(snapshot) =
            fetch_available_models_with_project(client, &tokens.access_token, Some(project_id))
                .await
        && !snapshot.models.is_empty()
    {
        return Ok(snapshot);
    }

    if let Ok(project_id) = antigravity_auth::fetch_project_id(&tokens.access_token).await {
        tokens.project_id = Some(project_id.clone());
        let _ = antigravity_auth::save_refreshed_tokens(&tokens);
        if let Ok(snapshot) =
            fetch_available_models_with_project(client, &tokens.access_token, Some(&project_id))
                .await
            && !snapshot.models.is_empty()
        {
            return Ok(snapshot);
        }
    }

    fetch_available_models_with_project(client, &tokens.access_token, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_catalog_matches_legacy_bytes() {
        let model: CatalogModel = serde_json::from_value(serde_json::json!({
            "id": "arbitrary-future-model-2099",
            "display_name": "Future 模型",
            "recommended": true,
            "available": true,
            "remaining_fraction_milli": 731
        }))
        .unwrap();
        for models in [vec![], vec![model]] {
            for default_model_id in [None, Some("arbitrary-future-model-2099".to_owned())] {
                for endpoint in [None, Some("https://future.example/模型".to_owned())] {
                    let legacy = PersistedCatalog {
                        models: models.clone(),
                        fetched_at_rfc3339: "2026-11-16T06:17:27.222+00:00".to_owned(),
                        default_model_id: default_model_id.clone(),
                        endpoint,
                    };
                    let borrowed = PersistedCatalogRef {
                        models: &legacy.models,
                        fetched_at_rfc3339: legacy.fetched_at_rfc3339.clone(),
                        default_model_id: legacy.default_model_id.as_deref(),
                        endpoint: legacy.endpoint.clone(),
                    };
                    assert_eq!(
                        serde_json::to_vec(&borrowed).unwrap(),
                        serde_json::to_vec(&legacy).unwrap()
                    );
                    assert_eq!(
                        serde_json::to_vec_pretty(&borrowed).unwrap(),
                        serde_json::to_vec_pretty(&legacy).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn borrowed_project_matches_legacy_bytes_and_builder_owns_body() {
        let client = reqwest::Client::new();
        for project in [
            None,
            Some(""),
            Some(" \t\n"),
            Some("project"),
            Some("  project  "),
            Some(" 项目🦀 "),
        ] {
            let legacy = match project.filter(|value| !value.trim().is_empty()) {
                Some(value) => serde_json::json!({ "project": value }),
                None => serde_json::json!({}),
            };
            let expected = serde_json::to_vec(&legacy).unwrap();
            let builder = {
                let owned_project = project.map(str::to_owned);
                let borrowed = FetchAvailableModelsRequest::new(owned_project.as_deref());
                assert_eq!(serde_json::to_vec(&borrowed).unwrap(), expected);
                client
                    .post("https://example.invalid/catalog")
                    .json(&borrowed)
            };
            let request = builder.build().unwrap();
            assert_eq!(request.body().unwrap().as_bytes().unwrap(), expected);
        }
    }
}
