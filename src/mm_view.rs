//! Mattermost metadata lines for the details (Preview) pane and the row's
//! unread badge. Every text value comes from the mm-sync database through
//! the bridge and is sanitized here before it reaches a frame.

use crate::model::{MmSyncStatus, SessionRow};
use crate::sanitize::sanitize_for_display;

/// `5m 前`, or `今` within the first minute (compact_age's `now`).
fn ago(at: f64, now: f64) -> Option<String> {
    match crate::ui::compact_age(at, now).as_str() {
        "" => None,
        "now" => Some("今".to_string()),
        age => Some(format!("{age} 前")),
    }
}

/// Lines shown above the preview body for a Mattermost session; empty for
/// any other session, and for a Mattermost one when nothing is known.
pub fn mm_detail_lines(row: &SessionRow, status: &MmSyncStatus, now: f64) -> Vec<String> {
    let Some(mm) = row.mm.as_ref() else {
        return match (&status.error, row.source == "mattermost") {
            (Some(error), true) => vec![sanitize_for_display(&format!(
                "Mattermost: 読めません ({error})"
            ))],
            _ => Vec::new(),
        };
    };
    let text = |v: &Option<String>| v.as_deref().map(sanitize_for_display);
    let place = if mm.deleted {
        "削除済み".to_string()
    } else {
        let channel = text(&mm.channel).unwrap_or_else(|| "(名前不明)".into());
        match (mm.channel_type.as_deref(), text(&mm.team)) {
            (Some("D"), _) => format!("DM {channel}"),
            (Some("G"), _) => format!("グループ {channel}"),
            (_, Some(team)) => format!("{team} / {channel}"),
            (_, None) => channel,
        }
    };
    let mut header = format!("Mattermost: {place}");
    if status.stale {
        let synced = status
            .synced_at
            .and_then(|at| ago(at, now))
            .map_or_else(|| "同期時刻不明".to_string(), |age| format!("同期 {age}"));
        header.push_str(&format!(" · ! 古い ({synced})"));
    }
    let mut lines = vec![header];
    if mm.thread_root_id.is_some() {
        lines.push(match text(&mm.root_title) {
            Some(title) => format!("スレッド: {title}"),
            None => "スレッド".to_string(),
        });
    }
    let mut state = Vec::new();
    match mm.following {
        Some(true) => state.push("フォロー中".to_string()),
        Some(false) => state.push("フォローなし".to_string()),
        None => {}
    }
    if let Some(n) = mm.unread_replies {
        state.push(format!("未読の返信 {n}"));
    }
    if let Some(n) = mm.unread_mentions.filter(|n| *n > 0) {
        state.push(format!("メンション {n}"));
    }
    if let Some(age) = mm.last_mm_activity_at.and_then(|at| ago(at, now)) {
        state.push(format!("最終 {age}"));
    }
    if !state.is_empty() {
        lines.push(state.join(" · "));
    }
    lines
}

/// `✉N` for a followed thread with unread replies; nothing when the count is
/// zero or unknown.
pub fn unread_badge(row: &SessionRow) -> Option<String> {
    let n = row.mm.as_ref()?.unread_replies.filter(|n| *n > 0)?;
    Some(format!("✉{n}"))
}
