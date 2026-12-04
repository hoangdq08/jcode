use super::AntigravityTokens;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::Duration;

const COCKPIT_DIR_ENV: &str = "JCODE_COCKPIT_DIR";
const COCKPIT_SYNC_ENV: &str = "JCODE_COCKPIT_SYNC";

pub fn accounts_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("antigravity-accounts"))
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
    if let Some(flag) = std::env::var(COCKPIT_SYNC_ENV).ok() {
        let lower = flag.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "no") {
            return None;
        }
    }
    if let Some(override_dir) = std::env::var_os(COCKPIT_DIR_ENV) {
        let path = PathBuf::from(override_dir);
        return (!path.as_os_str().is_empty() && path.is_dir()).then_some(path);
    }
    if cfg!(test)
        || std::env::var_os("JCODE_HOME").is_some()
        || std::env::var_os("JCODE_TEST_SESSION").is_some()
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
        let prev_home = std::env::var_os("JCODE_HOME");
        let prev_cockpit = std::env::var_os(COCKPIT_DIR_ENV);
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
}
