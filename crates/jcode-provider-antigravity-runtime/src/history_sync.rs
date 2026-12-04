use jcode_base::session::{Session, StoredMessage, session_journal_path, session_path};
use jcode_message_types::{ContentBlock, Role};
use serde_json::{Value, json};

const MAX_COMPACTION_SUMMARY_CHARS: usize = 12_000;
const MAX_UNSEEN_MESSAGES: usize = 30;
const MAX_UNSEEN_TOTAL_CHARS: usize = 24_000;
const MAX_SINGLE_MESSAGE_CHARS: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HistorySyncPlan {
    pub prefix_text: Option<String>,
    pub next_synced_visible_messages: usize,
}

pub(super) fn extract_task_text(task: &[Value]) -> String {
    task.iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn apply_history_sync_prefix(task: &[Value], prefix: &str) -> Vec<Value> {
    let mut blocks = task.to_vec();
    if let Some(first) = blocks.first_mut()
        && first["type"] == "text"
        && let Some(existing) = first["text"].as_str()
    {
        first["text"] = json!(format!("{prefix}\n\n{existing}"));
        return blocks;
    }
    blocks.insert(0, json!({"type": "text", "text": prefix}));
    blocks
}

pub(super) fn build_history_sync_plan(
    app_session: &str,
    synced_visible_messages: usize,
    current_user_text: &str,
) -> Option<HistorySyncPlan> {
    if app_session.trim().is_empty() {
        return None;
    }
    let session = match Session::load(app_session) {
        Ok(session) => session,
        Err(error) => {
            jcode_base::logging::debug(&format!(
                "Antigravity ACP history sync skipped for {app_session}: {error}"
            ));
            return None;
        }
    };
    let snapshot_path = session_path(app_session).ok();
    let journal_path = session_journal_path(app_session)
        .ok()
        .filter(|path| path.exists());
    Some(build_history_sync_plan_from_session(
        &session,
        synced_visible_messages,
        current_user_text,
        snapshot_path.as_deref(),
        journal_path.as_deref(),
    ))
}

pub(super) fn build_history_sync_plan_from_session(
    session: &Session,
    synced_visible_messages: usize,
    current_user_text: &str,
    snapshot_path: Option<&std::path::Path>,
    journal_path: Option<&std::path::Path>,
) -> HistorySyncPlan {
    let visible = session.visible_conversation_messages();
    let prior_len = compute_prior_visible_len(&visible, current_user_text);
    let next_synced_visible_messages = prior_len.saturating_add(2);

    if prior_len == 0 || prior_len <= synced_visible_messages {
        return HistorySyncPlan {
            prefix_text: None,
            next_synced_visible_messages,
        };
    }

    let mut sections = Vec::new();
    let mut header = vec![
        "[jcode session history sync]".to_string(),
        if synced_visible_messages == 0 {
            "This conversation is continuing an existing jcode session whose earlier turns were not yet present in this Antigravity ACP session.".to_string()
        } else {
            "New turns occurred in this jcode session outside this Antigravity ACP session since the last Antigravity turn.".to_string()
        },
        format!("Session ID: {}", session.id),
    ];
    if synced_visible_messages == 0
        && let Some(title) = session
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
    {
        header.push(format!("Session title: {title}"));
    }
    if let Some(snapshot) = snapshot_path {
        header.push(format!(
            "Full session transcript on disk (inspect if you need details older than the excerpt below): {}",
            snapshot.display()
        ));
    }
    if let Some(journal) = journal_path {
        header.push(format!("Session journal on disk: {}", journal.display()));
    }
    sections.push(header.join("\n"));

    if synced_visible_messages == 0
        && let Some(compaction) = session.compaction.as_deref()
    {
        let summary = compaction.summary_text.trim();
        if !summary.is_empty() {
            sections.push(format!(
                "### Compacted earlier summary\n{}",
                truncate_chars(summary, MAX_COMPACTION_SUMMARY_CHARS)
            ));
        }
    }

    let unseen = &visible[synced_visible_messages..prior_len];
    let mut entries = Vec::new();
    let mut total_chars = 0usize;
    for message in unseen.iter().rev() {
        let Some(formatted) = format_stored_message(message) else {
            continue;
        };
        let entry_chars = formatted.chars().count();
        if !entries.is_empty()
            && (entries.len() >= MAX_UNSEEN_MESSAGES
                || total_chars.saturating_add(entry_chars) > MAX_UNSEEN_TOTAL_CHARS)
        {
            break;
        }
        total_chars = total_chars.saturating_add(entry_chars);
        entries.push(formatted);
    }
    entries.reverse();

    if !entries.is_empty() {
        let heading = if entries.len() < unseen.len() {
            format!(
                "### Recent unseen messages (showing latest {} of {} unseen; {} total prior messages)",
                entries.len(),
                unseen.len(),
                prior_len
            )
        } else {
            format!("### Unseen prior messages ({} messages)", entries.len())
        };
        sections.push(format!("{heading}\n\n{}", entries.join("\n\n")));
    }

    sections.push(
        "[End of jcode session history sync. Continue seamlessly from this prior context and respond to the user's latest message below.]"
            .to_string(),
    );

    HistorySyncPlan {
        prefix_text: Some(sections.join("\n\n")),
        next_synced_visible_messages,
    }
}

fn compute_prior_visible_len(visible: &[&StoredMessage], current_user_text: &str) -> usize {
    let Some(last) = visible.last() else {
        return 0;
    };
    if last.role != Role::User {
        return visible.len();
    }
    let current_trimmed = current_user_text.trim();
    if current_trimmed.is_empty() {
        return visible.len() - 1;
    }
    if stored_message_text(last).trim() == current_trimmed {
        visible.len() - 1
    } else {
        visible.len()
    }
}

fn stored_message_text(message: &StoredMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_stored_message(message: &StoredMessage) -> Option<String> {
    let role = match message.role {
        Role::User => "User",
        Role::Assistant => "Assistant",
    };
    let text = stored_message_text(message);
    let mut tools = Vec::new();
    let mut image_count = 0usize;
    for block in &message.content {
        match block {
            ContentBlock::ToolUse { name, .. } => {
                if !tools.iter().any(|existing: &String| existing == name) {
                    tools.push(name.clone());
                }
            }
            ContentBlock::Image { .. } => {
                image_count += 1;
            }
            _ => {}
        }
    }
    if text.is_empty() && tools.is_empty() && image_count == 0 {
        return None;
    }

    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(truncate_chars(&text, MAX_SINGLE_MESSAGE_CHARS));
    }
    if !tools.is_empty() {
        parts.push(format!("[Tools used: {}]", tools.join(", ")));
    }
    if image_count > 0 {
        let noun = if image_count == 1 { "image" } else { "images" };
        parts.push(format!("[{image_count} {noun} attached]"));
    }
    Some(format!("{role}: {}", parts.join("\n")))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…[truncated]")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_base::session::{Session, StoredCompactionState};
    use std::path::Path;
    use std::sync::Arc;

    fn text_blocks(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: text.to_string(),
            cache_control: None,
        }]
    }

    #[test]
    fn fresh_session_with_only_current_prompt_skips_handover() {
        let mut session = Session::create(None, Some("Fresh".into()));
        session.add_message(Role::User, text_blocks("hello"));

        let plan = build_history_sync_plan_from_session(&session, 0, "hello", None, None);
        assert_eq!(plan.prefix_text, None);
        assert_eq!(plan.next_synced_visible_messages, 2);
    }

    #[test]
    fn old_session_with_compaction_and_turns_builds_handover_once() {
        let mut session = Session::create(None, Some("Old Work".into()));
        session.compaction = Some(Arc::new(StoredCompactionState {
            summary_text: "Implemented OAuth header forwarding and fixed tests.".into(),
            openai_encrypted_content: None,
            covers_up_to_turn: 20,
            original_turn_count: 20,
            compacted_count: 1,
        }));
        session.add_message(Role::User, text_blocks("Check auth.rs"));
        session.add_message(
            Role::Assistant,
            vec![
                ContentBlock::Text {
                    text: "Updated auth.rs to forward custom headers.".into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "tool_1".into(),
                    name: "edit_file".into(),
                    input: json!({"path": "auth.rs"}),
                    thought_signature: None,
                },
            ],
        );
        session.add_message(Role::User, text_blocks("What did we just change?"));

        let plan = build_history_sync_plan_from_session(
            &session,
            0,
            "What did we just change?",
            Some(Path::new("/tmp/session.json")),
            Some(Path::new("/tmp/session.journal.jsonl")),
        );
        let prefix = plan.prefix_text.expect("handover prefix must be built");
        assert!(prefix.contains("[jcode session history sync]"));
        assert!(prefix.contains("/tmp/session.json"));
        assert!(prefix.contains("/tmp/session.journal.jsonl"));
        assert!(prefix.contains("Implemented OAuth header forwarding"));
        assert!(prefix.contains("User: Check auth.rs"));
        assert!(prefix.contains("Assistant: Updated auth.rs"));
        assert!(prefix.contains("[Tools used: edit_file]"));
        assert!(!prefix.contains("What did we just change?"));
        assert_eq!(plan.next_synced_visible_messages, 4);

        // Next consecutive Antigravity turn should NOT re-inject history.
        session.add_message(Role::Assistant, text_blocks("We updated auth.rs."));
        session.add_message(Role::User, text_blocks("Now run tests"));
        let next_plan = build_history_sync_plan_from_session(
            &session,
            plan.next_synced_visible_messages,
            "Now run tests",
            Some(Path::new("/tmp/session.json")),
            None,
        );
        assert_eq!(next_plan.prefix_text, None);
        assert_eq!(next_plan.next_synced_visible_messages, 6);
    }

    #[test]
    fn switching_to_another_provider_and_back_syncs_only_unseen_delta() {
        let mut session = Session::create(None, None);
        session.add_message(Role::User, text_blocks("turn 1 on antigravity"));
        session.add_message(Role::Assistant, text_blocks("reply 1 on antigravity"));
        // Two turns happened on another provider (e.g. xingchi):
        session.add_message(Role::User, text_blocks("turn 2 on other provider"));
        session.add_message(Role::Assistant, text_blocks("reply 2 on other provider"));
        // Back to Antigravity:
        session.add_message(Role::User, text_blocks("turn 3 back on antigravity"));

        let plan = build_history_sync_plan_from_session(
            &session,
            2,
            "turn 3 back on antigravity",
            None,
            None,
        );
        let prefix = plan.prefix_text.expect("delta handover must be built");
        assert!(!prefix.contains("User: turn 1 on antigravity"));
        assert!(!prefix.contains("reply 1 on antigravity"));
        assert!(prefix.contains("User: turn 2 on other provider"));
        assert!(prefix.contains("Assistant: reply 2 on other provider"));
        assert!(!prefix.contains("turn 3 back on antigravity"));
        assert_eq!(plan.next_synced_visible_messages, 6);
    }

    #[test]
    fn apply_history_sync_prefix_merges_into_leading_text_block() {
        let task = vec![
            json!({"type": "text", "text": "actual prompt"}),
            json!({"type": "image", "mimeType": "image/png", "data": "abc"}),
        ];
        let merged = apply_history_sync_prefix(&task, "[sync]");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["text"], "[sync]\n\nactual prompt");
        assert_eq!(merged[1]["type"], "image");
    }
}
