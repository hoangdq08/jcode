use super::AntigravityTokens;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const COCKPIT_DIR_ENV: &str = "JCODE_COCKPIT_DIR";
const COCKPIT_SYNC_ENV: &str = "JCODE_COCKPIT_SYNC";
const IMPORT_DIRS_ENV: &str = "JCODE_ANTIGRAVITY_IMPORT_DIRS";
const SCAN_DOWNLOADS_ENV: &str = "JCODE_ANTIGRAVITY_SCAN_DOWNLOADS";
const MAX_IMPORT_FILE_BYTES: u64 = 2 * 1024 * 1024;

type CandidateFileFingerprint = (PathBuf, Option<SystemTime>, u64);

struct AutoImportMissCache {
    email: String,
    fingerprint: Vec<CandidateFileFingerprint>,
}

static AUTO_IMPORT_MISS_CACHE: Mutex<Option<AutoImportMissCache>> = Mutex::new(None);

pub fn accounts_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("antigravity-accounts"))
}

pub fn imports_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("antigravity-imports"))
}

pub(super) fn normalize_email(email: &str) -> Option<String> {
    let trimmed = email.trim().to_ascii_lowercase();
    if trimmed.len() < 3 || trimmed.len() > 254 || !trimmed.contains('@') || trimmed.contains("..")
    {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-' | '+'))
    {
        return None;
    }
    Some(trimmed)
}

pub fn account_tokens_path(email: &str) -> Result<Option<PathBuf>> {
    let Some(normalized) = normalize_email(email) else {
        return Ok(None);
    };
    Ok(Some(accounts_dir()?.join(format!("{normalized}.json"))))
}

pub fn list_saved_account_emails() -> Vec<String> {
    let Ok(dir) = accounts_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut emails = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && let Some(normalized) = normalize_email(stem)
        {
            emails.push(normalized);
        }
    }
    emails.sort();
    emails.dedup();
    emails
}

pub(super) fn load_account_tokens(email: &str) -> Option<AntigravityTokens> {
    let path = account_tokens_path(email).ok().flatten()?;
    if !path.is_file() {
        return None;
    }
    crate::storage::harden_secret_file_permissions(&path);
    crate::storage::read_json(&path).ok()
}

pub(super) fn save_account_tokens(tokens: &AntigravityTokens) -> Result<()> {
    let Some(email) = tokens.email.as_deref() else {
        return Ok(());
    };
    let Some(path) = account_tokens_path(email)? else {
        return Ok(());
    };
    crate::storage::write_json_secret(&path, tokens)
}

/// If `antigravity_oauth.json` currently holds another email that isn't yet saved
/// under `antigravity-accounts/`, preserve it before overwriting.
pub(super) fn preserve_existing_default_account(
    default_path: &Path,
    new_email: Option<&str>,
) -> Result<()> {
    if !default_path.is_file() {
        return Ok(());
    }
    let Ok(existing) = crate::storage::read_json::<AntigravityTokens>(default_path) else {
        return Ok(());
    };
    let Some(existing_email) = existing.email.as_deref().and_then(normalize_email) else {
        return Ok(());
    };
    let incoming = new_email.and_then(normalize_email);
    if incoming.as_deref() == Some(existing_email.as_str()) {
        return Ok(());
    }
    if let Some(backup_path) = account_tokens_path(&existing_email)?
        && !backup_path.exists()
    {
        crate::storage::write_json_secret(&backup_path, &existing)?;
    }
    Ok(())
}

pub(super) fn should_update_default_on_refresh(
    default_path: &Path,
    refreshed_email: Option<&str>,
) -> bool {
    if !default_path.is_file() {
        return true;
    }
    let Ok(existing) = crate::storage::read_json::<AntigravityTokens>(default_path) else {
        return true;
    };
    match (
        existing.email.as_deref().and_then(normalize_email),
        refreshed_email.and_then(normalize_email),
    ) {
        (None, _) => true,
        (Some(a), Some(b)) => a == b,
        (Some(_), None) => true,
    }
}

pub fn active_cockpit_email() -> Option<String> {
    let dir = cockpit_dir()?;
    active_cockpit_email_in_dir(&dir)
}

fn cockpit_dir() -> Option<PathBuf> {
    if let Some(flag) = jcode_env::var(COCKPIT_SYNC_ENV).ok() {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return None;
        }
    }
    if let Some(override_dir) = jcode_env::var_os(COCKPIT_DIR_ENV) {
        let path = PathBuf::from(override_dir);
        return (!path.as_os_str().is_empty() && path.is_dir()).then_some(path);
    }
    if cfg!(test)
        || jcode_env::var_os("JCODE_HOME").is_some()
        || jcode_env::var_os("JCODE_TEST_SESSION").is_some()
    {
        return None;
    }
    crate::storage::user_home_path(".cockpit_tools")
        .ok()
        .filter(|path| path.is_dir())
}

fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(50));
    Some(conn)
}

fn lookup_summary_email(ag_db: &Path, account_id: &str) -> Option<String> {
    let conn = open_readonly_sqlite(ag_db)?;
    let email: String = conn
        .query_row(
            "SELECT email FROM summaries WHERE account_id = ?1 LIMIT 1",
            [account_id],
            |row| row.get(0),
        )
        .ok()?;
    normalize_email(&email)
}

pub(super) fn active_cockpit_email_in_dir(dir: &Path) -> Option<String> {
    let ag_db = dir.join("antigravity_accounts.sqlite");

    // 1. Primary: antigravity_accounts.sqlite -> account_index_state.current_id -> summaries.email
    if let Some(conn) = open_readonly_sqlite(&ag_db)
        && let Ok(state_json) = conn.query_row::<String, _, _>(
            "SELECT state FROM account_index_state LIMIT 1",
            [],
            |r| r.get(0),
        )
        && let Ok(state) = serde_json::from_str::<serde_json::Value>(&state_json)
        && let Some(current_id) = state
            .get("current_id")
            .or_else(|| state.get("current_account_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && let Some(email) = lookup_summary_email(&ag_db, current_id)
    {
        return Some(email);
    }

    // 2. Secondary: provider_current_accounts.sqlite -> current_refs(platform='antigravity')
    let provider_db = dir.join("provider_current_accounts.sqlite");
    if let Some(conn) = open_readonly_sqlite(&provider_db)
        && let Ok(account_id) = conn.query_row::<String, _, _>(
            "SELECT account_id FROM current_refs WHERE lower(platform) = 'antigravity' LIMIT 1",
            [],
            |r| r.get(0),
        )
        && !account_id.trim().is_empty()
        && let Some(email) = lookup_summary_email(&ag_db, account_id.trim())
    {
        return Some(email);
    }

    // 3. Fallback: current_account.json -> { "email": "..." }
    let current_json = dir.join("current_account.json");
    if let Ok(bytes) = std::fs::read(&current_json)
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(email) = value.get("email").and_then(|v| v.as_str())
        && let Some(normalized) = normalize_email(email)
    {
        return Some(normalized);
    }

    None
}

fn downloads_scan_enabled() -> bool {
    if let Ok(flag) = jcode_env::var(SCAN_DOWNLOADS_ENV) {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
        if matches!(lower.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
    }
    !(cfg!(test)
        || jcode_env::var_os("JCODE_HOME").is_some()
        || jcode_env::var_os("JCODE_TEST_SESSION").is_some())
}

fn auto_import_sources() -> Vec<PathBuf> {
    let mut sources = Vec::new();
    if let Some(raw) = jcode_env::var_os(IMPORT_DIRS_ENV) {
        for path in std::env::split_paths(&raw) {
            if !path.as_os_str().is_empty() && !sources.contains(&path) {
                sources.push(path);
            }
        }
    }
    if let Ok(dir) = imports_dir()
        && !sources.contains(&dir)
    {
        sources.push(dir);
    }
    if downloads_scan_enabled()
        && let Ok(downloads) = crate::storage::user_home_path("Downloads")
        && !sources.contains(&downloads)
    {
        sources.push(downloads);
    }
    sources
}

fn collect_candidate_json_files(sources: &[PathBuf]) -> Vec<CandidateFileFingerprint> {
    let mut files = Vec::new();
    for source in sources {
        if source.is_file() {
            if let Ok(meta) = std::fs::metadata(source) {
                let size = meta.len();
                if (1..=MAX_IMPORT_FILE_BYTES).contains(&size) {
                    files.push((source.clone(), meta.modified().ok(), size));
                }
            }
            continue;
        }
        if !source.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(source) else {
            continue;
        };
        let mut dir_files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_json = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if !is_json {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            if !(1..=MAX_IMPORT_FILE_BYTES).contains(&size) {
                continue;
            }
            dir_files.push((path, meta.modified().ok(), size));
        }
        // Newest JSON files first within each source directory.
        dir_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        files.extend(dir_files);
    }
    files
}

fn first_non_empty_str<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_i64(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|key| {
        let value = obj.get(*key)?;
        value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

fn normalize_expires_at_ms(raw: Option<i64>, access_token: &str) -> i64 {
    if access_token.is_empty() {
        return 0;
    }
    match raw {
        Some(ts) if ts > 0 && ts < 1_000_000_000_000 => ts.saturating_mul(1000),
        Some(ts) if ts > 0 => ts,
        _ => 0,
    }
}

fn parse_import_entry(value: &serde_json::Value) -> Option<AntigravityTokens> {
    let obj = value.as_object()?;
    let token_obj = obj.get("token").and_then(|v| v.as_object());

    let email = first_non_empty_str(
        obj,
        &[
            "email",
            "account_email",
            "accountEmail",
            "user_email",
            "userEmail",
        ],
    )
    .or_else(|| {
        token_obj.and_then(|t| {
            first_non_empty_str(
                t,
                &[
                    "email",
                    "account_email",
                    "accountEmail",
                    "user_email",
                    "userEmail",
                ],
            )
        })
    })
    .and_then(normalize_email)?;

    let refresh_token = first_non_empty_str(obj, &["refresh_token", "refreshToken"])
        .or_else(|| {
            token_obj.and_then(|t| first_non_empty_str(t, &["refresh_token", "refreshToken"]))
        })?
        .to_string();

    let access_token = first_non_empty_str(obj, &["access_token", "accessToken"])
        .or_else(|| {
            token_obj.and_then(|t| first_non_empty_str(t, &["access_token", "accessToken"]))
        })
        .unwrap_or("")
        .to_string();

    let raw_expires = first_i64(
        obj,
        &[
            "expires_at",
            "expiresAt",
            "expiry_timestamp",
            "expiryTimestamp",
        ],
    )
    .or_else(|| {
        token_obj.and_then(|t| {
            first_i64(
                t,
                &[
                    "expires_at",
                    "expiresAt",
                    "expiry_timestamp",
                    "expiryTimestamp",
                ],
            )
        })
    });
    let expires_at = normalize_expires_at_ms(raw_expires, &access_token);

    let project_id = first_non_empty_str(obj, &["project_id", "projectId"])
        .or_else(|| token_obj.and_then(|t| first_non_empty_str(t, &["project_id", "projectId"])))
        .map(str::to_string);

    Some(AntigravityTokens {
        access_token,
        refresh_token,
        expires_at,
        email: Some(email),
        project_id,
    })
}

fn extract_import_entries(value: &serde_json::Value) -> Vec<AntigravityTokens> {
    if let Some(items) = value.as_array() {
        return items.iter().filter_map(parse_import_entry).collect();
    }
    if let Some(obj) = value.as_object() {
        for key in ["accounts", "items", "data", "entries"] {
            if let Some(items) = obj.get(key).and_then(|v| v.as_array()) {
                let parsed: Vec<AntigravityTokens> =
                    items.iter().filter_map(parse_import_entry).collect();
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
        if let Some(single) = parse_import_entry(value) {
            return vec![single];
        }
    }
    Vec::new()
}

fn raw_text_might_contain_target(text: &str, target_email: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains(target_email)
        && (lower.contains("refresh_token") || lower.contains("refreshtoken"))
}

fn auto_import_message(normalized_target: &str, path: &Path) -> String {
    format!(
        "Auto-imported Antigravity account {} from {}",
        crate::auth::account_store::masked_account_name(Some(normalized_target)),
        path.display()
    )
}

pub(super) fn try_auto_import_account(target_email: &str) -> Option<AntigravityTokens> {
    let normalized_target = normalize_email(target_email)?;
    let sources = auto_import_sources();
    let candidates = collect_candidate_json_files(&sources);
    if candidates.is_empty() {
        return None;
    }

    if let Ok(guard) = AUTO_IMPORT_MISS_CACHE.lock()
        && let Some(cached) = guard.as_ref()
        && cached.email == normalized_target
        && cached.fingerprint == candidates
    {
        return None;
    }

    for (path, _, _) in &candidates {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        if !raw_text_might_contain_target(&text, &normalized_target) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let entries = extract_import_entries(&value);
        let Some(matched) = entries
            .iter()
            .find(|entry| entry.email.as_deref() == Some(normalized_target.as_str()))
            .cloned()
        else {
            continue;
        };

        let _ = save_account_tokens(&matched);
        // Opportunistically import any sibling accounts from the same file without
        // overwriting accounts already saved under ~/.jcode/antigravity-accounts/.
        for sibling in &entries {
            if let Some(email) = sibling.email.as_deref()
                && email != normalized_target
                && load_account_tokens(email).is_none()
            {
                let _ = save_account_tokens(sibling);
            }
        }
        if let Ok(mut guard) = AUTO_IMPORT_MISS_CACHE.lock() {
            *guard = None;
        }
        crate::logging::info(&auto_import_message(&normalized_target, path));
        return Some(matched);
    }

    if let Ok(mut guard) = AUTO_IMPORT_MISS_CACHE.lock() {
        *guard = Some(AutoImportMissCache {
            email: normalized_target,
            fingerprint: candidates,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::antigravity::{AntigravityTokens, load_tokens, save_tokens};
    use crate::storage::lock_test_env;

    fn sample_tokens(email: &str, access: &str) -> AntigravityTokens {
        AntigravityTokens {
            access_token: access.to_string(),
            refresh_token: format!("refresh-{access}"),
            expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
            email: Some(email.to_string()),
            project_id: Some(format!("proj-{access}")),
        }
    }

    #[test]
    fn auto_import_log_masks_the_target_email() {
        let message = auto_import_message("alice@example.com", Path::new("export.json"));
        assert!(message.contains("a***e@example.com"));
        assert!(!message.contains("alice@example.com"));
        assert!(message.contains("export.json"));
    }

    #[test]
    fn project_lookup_preserves_default_and_scopes_catalog_to_fetch_account() {
        use crate::provider::antigravity::{fetch_catalog_snapshot, load_persisted_catalog};
        use jcode_env::EnvVarGuard;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _lock = lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("JCODE_HOME", home.path());
        let _dir = EnvVarGuard::set(COCKPIT_DIR_ENV, home.path());
        let _sync = EnvVarGuard::set(COCKPIT_SYNC_ENV, "1");
        let current = home.path().join("current_account.json");
        let mut alpha = sample_tokens("Alpha@Example.com", "a");
        alpha.project_id = None;
        save_account_tokens(&alpha).unwrap();
        save_tokens(&sample_tokens("beta@example.com", "b")).unwrap();
        let default = crate::auth::antigravity::tokens_path().unwrap();
        let before = std::fs::read(&default).unwrap();
        std::fs::write(&current, r#"{"email":"alpha@example.com"}"#).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let _endpoint = EnvVarGuard::set("JCODE_ANTIGRAVITY_ENDPOINT", endpoint);
            let serve = async {
                for body in [
                    r#"{"cloudaicompanionProject":"resolved-a"}"#,
                    r#"{"models":{"future-model-2099":{"quotaInfo":{"remainingFraction":0.73}}}}"#,
                ] {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
                    std::fs::write(&current, r#"{"email":"beta@example.com"}"#).unwrap();
                    let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}");
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            };
            let client = reqwest::Client::new();
            let (snapshot, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(fetch_catalog_snapshot(&client), serve)
            })
            .await
            .unwrap();
            let snapshot = snapshot.unwrap();
            assert_eq!(std::fs::read(default).unwrap(), before);
            let saved = load_account_tokens("alpha@example.com").unwrap();
            assert_eq!(saved.project_id.as_deref(), Some("resolved-a"));
            assert!(load_persisted_catalog().is_none());
            std::fs::write(&current, r#"{"email":" ALPHA@example.com "}"#).unwrap();
            let cached = load_persisted_catalog().unwrap();
            assert_eq!(cached.models, snapshot.models);
            assert!(
                cached
                    .models
                    .iter()
                    .any(|model| model.id == "future-model-2099")
            );
            let legacy = crate::storage::app_config_dir()
                .unwrap()
                .join("antigravity_models_cache.json");
            crate::storage::write_json(&legacy, &cached).unwrap();
            let mut anonymous = saved;
            anonymous.email = None;
            assert!(crate::provider::antigravity::load_catalog_for_account(&anonymous).is_none());
        });
        assert!(load_persisted_catalog().is_none(), "endpoint changed");
    }

    #[test]
    fn cockpit_sqlite_takes_precedence_over_current_account_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("current_account.json"),
            r#"{"email":"legacy@example.com","updated_at":1}"#,
        )
        .unwrap();

        let conn = Connection::open(dir.path().join("antigravity_accounts.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE account_index_state (singleton INTEGER PRIMARY KEY, state TEXT);
             CREATE TABLE summaries (account_id TEXT, email TEXT);
             INSERT INTO account_index_state VALUES (1, '{\"current_id\":\"ag_2\"}');
             INSERT INTO summaries VALUES ('ag_1', 'first@example.com');
             INSERT INTO summaries VALUES ('ag_2', 'Second@Example.com');",
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            active_cockpit_email_in_dir(dir.path()).as_deref(),
            Some("second@example.com")
        );
    }

    #[test]
    fn cockpit_falls_back_to_current_account_json_when_sqlite_has_no_current_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("current_account.json"),
            r#"{"email":"Active@Example.com","updated_at":1}"#,
        )
        .unwrap();

        let conn = Connection::open(dir.path().join("antigravity_accounts.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE account_index_state (singleton INTEGER PRIMARY KEY, state TEXT);
             CREATE TABLE summaries (account_id TEXT, email TEXT);
             INSERT INTO account_index_state VALUES (1, '{\"current_id\":null}');",
        )
        .unwrap();
        drop(conn);

        assert_eq!(
            active_cockpit_email_in_dir(dir.path()).as_deref(),
            Some("active@example.com")
        );
    }

    #[test]
    fn load_tokens_follows_cockpit_active_email_and_preserves_prior_accounts() {
        let _guard = lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let cockpit = tempfile::tempdir().unwrap();
        let prev_home = jcode_env::var_os("JCODE_HOME");
        let prev_cockpit = jcode_env::var_os(COCKPIT_DIR_ENV);
        crate::env::set_var("JCODE_HOME", home.path());
        crate::env::set_var(COCKPIT_DIR_ENV, cockpit.path());

        // Login account A, then login account B: both must be saved in antigravity-accounts/.
        save_tokens(&sample_tokens("alpha@example.com", "tok-a")).unwrap();
        save_tokens(&sample_tokens("beta@example.com", "tok-b")).unwrap();
        assert_eq!(
            list_saved_account_emails(),
            vec![
                "alpha@example.com".to_string(),
                "beta@example.com".to_string()
            ]
        );

        // Switch Cockpit to alpha -> jcode immediately loads alpha without restart.
        std::fs::write(
            cockpit.path().join("current_account.json"),
            r#"{"email":"alpha@example.com"}"#,
        )
        .unwrap();
        let loaded = load_tokens().unwrap();
        assert_eq!(loaded.access_token, "tok-a");
        assert_eq!(loaded.email.as_deref(), Some("alpha@example.com"));

        // Switch Cockpit to beta -> jcode immediately loads beta.
        std::fs::write(
            cockpit.path().join("current_account.json"),
            r#"{"email":"beta@example.com"}"#,
        )
        .unwrap();
        let loaded = load_tokens().unwrap();
        assert_eq!(loaded.access_token, "tok-b");
        assert_eq!(loaded.email.as_deref(), Some("beta@example.com"));

        // Switch Cockpit to an unknown email -> jcode gracefully falls back to default (beta).
        std::fs::write(
            cockpit.path().join("current_account.json"),
            r#"{"email":"unregistered@example.com"}"#,
        )
        .unwrap();
        let loaded = load_tokens().unwrap();
        assert_eq!(loaded.access_token, "tok-b");

        match prev_home {
            Some(v) => crate::env::set_var("JCODE_HOME", v),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        match prev_cockpit {
            Some(v) => crate::env::set_var(COCKPIT_DIR_ENV, v),
            None => crate::env::remove_var(COCKPIT_DIR_ENV),
        }
    }

    #[test]
    fn load_tokens_auto_imports_missing_cockpit_account_from_imports_dir() {
        let _guard = lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let cockpit = tempfile::tempdir().unwrap();
        let prev_home = jcode_env::var_os("JCODE_HOME");
        let prev_cockpit = jcode_env::var_os(COCKPIT_DIR_ENV);
        let prev_imports = jcode_env::var_os(IMPORT_DIRS_ENV);
        crate::env::set_var("JCODE_HOME", home.path());
        crate::env::set_var(COCKPIT_DIR_ENV, cockpit.path());
        crate::env::remove_var(IMPORT_DIRS_ENV);

        // Save an existing default account so we confirm sibling import does not overwrite it.
        save_tokens(&sample_tokens("alpha@example.com", "tok-existing")).unwrap();

        let drop_dir = home.path().join("antigravity-imports");
        std::fs::create_dir_all(&drop_dir).unwrap();
        std::fs::write(
            drop_dir.join("batch.json"),
            r#"[
              {"email": "alpha@example.com", "refresh_token": "should-not-overwrite"},
              {"email": "Cdudu.Con.Vn@gmail.com", "refresh_token": "1//refresh-cdudu"},
              {"email": "extra@example.com", "refresh_token": "1//refresh-extra"}
            ]"#,
        )
        .unwrap();

        std::fs::write(
            cockpit.path().join("current_account.json"),
            r#"{"email":"cdudu.con.vn@gmail.com"}"#,
        )
        .unwrap();

        let loaded = load_tokens().unwrap();
        assert_eq!(loaded.email.as_deref(), Some("cdudu.con.vn@gmail.com"));
        assert_eq!(loaded.refresh_token, "1//refresh-cdudu");
        assert_eq!(loaded.access_token, "");
        assert_eq!(loaded.expires_at, 0);
        assert!(loaded.is_expired());

        // Persisted under antigravity-accounts/, sibling imported, existing account untouched.
        assert_eq!(
            load_account_tokens("cdudu.con.vn@gmail.com")
                .unwrap()
                .refresh_token,
            "1//refresh-cdudu"
        );
        assert_eq!(
            load_account_tokens("extra@example.com")
                .unwrap()
                .refresh_token,
            "1//refresh-extra"
        );
        assert_eq!(
            load_account_tokens("alpha@example.com")
                .unwrap()
                .refresh_token,
            "refresh-tok-existing"
        );

        match prev_home {
            Some(v) => crate::env::set_var("JCODE_HOME", v),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        match prev_cockpit {
            Some(v) => crate::env::set_var(COCKPIT_DIR_ENV, v),
            None => crate::env::remove_var(COCKPIT_DIR_ENV),
        }
        match prev_imports {
            Some(v) => crate::env::set_var(IMPORT_DIRS_ENV, v),
            None => crate::env::remove_var(IMPORT_DIRS_ENV),
        }
    }

    #[test]
    fn auto_import_supports_nested_and_wrapped_json_formats() {
        let wrapped: serde_json::Value = serde_json::from_str(
            r#"{
              "accounts": [
                {
                  "email": "Nested@Example.com",
                  "token": {
                    "access_token": "ya29.abc",
                    "refresh_token": "1//nested",
                    "expiry_timestamp": 1800000000,
                    "project_id": "proj-1"
                  }
                }
              ]
            }"#,
        )
        .unwrap();
        let entries = extract_import_entries(&wrapped);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].email.as_deref(), Some("nested@example.com"));
        assert_eq!(entries[0].access_token, "ya29.abc");
        assert_eq!(entries[0].refresh_token, "1//nested");
        assert_eq!(entries[0].expires_at, 1_800_000_000_000);
        assert_eq!(entries[0].project_id.as_deref(), Some("proj-1"));

        let single: serde_json::Value = serde_json::from_str(
            r#"{"accountEmail": "Single@Example.com", "refreshToken": "1//single"}"#,
        )
        .unwrap();
        let entries = extract_import_entries(&single);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].email.as_deref(), Some("single@example.com"));
        assert_eq!(entries[0].refresh_token, "1//single");
        assert_eq!(entries[0].expires_at, 0);
    }

    #[test]
    fn auto_import_miss_cache_invalidates_when_new_json_arrives() {
        let _guard = lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let cockpit = tempfile::tempdir().unwrap();
        let custom_dir = tempfile::tempdir().unwrap();
        let prev_home = jcode_env::var_os("JCODE_HOME");
        let prev_cockpit = jcode_env::var_os(COCKPIT_DIR_ENV);
        let prev_imports = jcode_env::var_os(IMPORT_DIRS_ENV);
        crate::env::set_var("JCODE_HOME", home.path());
        crate::env::set_var(COCKPIT_DIR_ENV, cockpit.path());
        crate::env::set_var(IMPORT_DIRS_ENV, custom_dir.path());

        save_tokens(&sample_tokens("fallback@example.com", "tok-fallback")).unwrap();
        std::fs::write(
            cockpit.path().join("current_account.json"),
            r#"{"email":"fresh@example.com"}"#,
        )
        .unwrap();

        // First call: no matching file yet -> falls back and populates miss cache.
        assert_eq!(
            load_tokens().unwrap().email.as_deref(),
            Some("fallback@example.com")
        );

        // Drop a new matching JSON file -> miss cache invalidates immediately.
        std::fs::write(
            custom_dir.path().join("fresh.json"),
            r#"[{"email":"fresh@example.com","refresh_token":"1//fresh-tok"}]"#,
        )
        .unwrap();
        let loaded = load_tokens().unwrap();
        assert_eq!(loaded.email.as_deref(), Some("fresh@example.com"));
        assert_eq!(loaded.refresh_token, "1//fresh-tok");

        match prev_home {
            Some(v) => crate::env::set_var("JCODE_HOME", v),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        match prev_cockpit {
            Some(v) => crate::env::set_var(COCKPIT_DIR_ENV, v),
            None => crate::env::remove_var(COCKPIT_DIR_ENV),
        }
        match prev_imports {
            Some(v) => crate::env::set_var(IMPORT_DIRS_ENV, v),
            None => crate::env::remove_var(IMPORT_DIRS_ENV),
        }
    }
}
