//! Round 10 (slice B) item 7: the recovery view (`Ctrl-X R`) after a
//! connection dropped mid-turn (the ACP process died, ssh dropped, a
//! one-shot turn failed). Per interrupted prompt it shows the last receipt
//! stage and the prompt that was in flight, and offers exactly three
//! things: put the text back into its own box (never sent), a read-only
//! live history read to see whether the prompt was saved (保存 / 不明), or
//! dismiss. Nothing here resends, retries, takes a lease or restarts
//! anything; the queue's held state is only shown.
use super::*;
use crate::model::PreviewMessage;
use crossterm::event::KeyModifiers;
use std::collections::{HashMap, HashSet};

/// What a reconciliation found for one prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileNote {
    /// The live read is out.
    Checking,
    /// The prompt is in the session history.
    Found,
    /// The live read succeeded and the prompt is not there.
    NotFound,
    /// The read failed (sanitized reason); no stage changed.
    Failed(String),
}

impl ReconcileNote {
    pub fn text(&self) -> String {
        match self {
            ReconcileNote::Checking => "照合中… (履歴を読むだけ)".into(),
            ReconcileNote::Found => "履歴で確認しました (保存済み)".into(),
            ReconcileNote::NotFound => "履歴に見つかりません (不明のまま)".into(),
            ReconcileNote::Failed(e) => format!("照合できませんでした: {e}"),
        }
    }
}

/// One interrupted prompt as the view lists it.
#[derive(Debug, Clone)]
pub struct RecoveryItem {
    pub thread: u64,
    pub turn: usize,
    /// `connection/profile/id`, or `connection/profile/新規` before the
    /// session id was known.
    pub owner_label: String,
    pub prompt: String,
    pub receipt: Receipt,
    pub error: String,
    pub note: Option<ReconcileNote>,
    /// The thread's queue, when it is held behind this failure.
    pub held: usize,
}

/// Recovery state kept across openings.
#[derive(Debug, Clone, Default)]
pub struct RecoveryState {
    /// The view is open, with the selected row.
    pub open: Option<usize>,
    /// (thread, turn) the user dismissed.
    pub dismissed: HashSet<(u64, usize)>,
    pub notes: HashMap<(u64, usize), ReconcileNote>,
    /// Live reads out, by owner: (generation, the items they answer).
    pub inflight: HashMap<OwnerKey, (u64, Vec<(u64, usize)>)>,
    pub generation: u64,
}

pub const RECOVERY_TITLE: &str = "復旧 (接続が途中で切れた送信)";
pub const RECOVERY_EMPTY: &str = "復旧が必要な発言はありません (Esc で閉じる)";
pub const RECOVERY_HINT: &str = "↑↓ 選択 · Enter/r 入力欄に戻す (送りません) · s/g 照合 (履歴を読むだけ) · d 一覧から外す · Esc 閉じる";

/// A finished prompt whose end is not known: it failed (an error, a dead
/// process) before the agent finished it. Cancelled and clean turns are
/// not interrupted.
pub fn turn_interrupted(turn: &Turn) -> bool {
    turn.done && turn.error.is_some() && turn.receipt != Receipt::Done
}

fn owner_label(t: &TurnThread) -> String {
    match &t.owner {
        Some(o) => format!("{}/{}/{}", o.connection_id, o.profile, o.id),
        None => format!("{}/{}/新規", t.connection_id, t.profile),
    }
}

impl App {
    /// Every interrupted prompt across the open boxes, the box in front first.
    pub fn recovery_items(&self) -> Vec<RecoveryItem> {
        let front = self.compose_thread_id();
        let mut out: Vec<RecoveryItem> = Vec::new();
        for t in &self.compose.threads {
            for (i, turn) in t.turns.iter().enumerate() {
                if !turn_interrupted(turn) || self.compose.recovery.dismissed.contains(&(t.id, i)) {
                    continue;
                }
                let last = i + 1 == t.turns.len();
                out.push(RecoveryItem {
                    thread: t.id,
                    turn: i,
                    owner_label: owner_label(t),
                    prompt: turn.prompt.clone(),
                    receipt: turn.receipt,
                    error: turn.error.clone().unwrap_or_default(),
                    note: self.compose.recovery.notes.get(&(t.id, i)).cloned(),
                    held: if last && t.queue_held {
                        t.queued.len()
                    } else {
                        0
                    },
                });
            }
        }
        out.sort_by_key(|x| Some(x.thread) != front);
        out
    }

    pub fn recovery_view_open(&self) -> bool {
        self.compose.recovery.open.is_some() && self.mode == Mode::Compose
    }

    /// The selected row, clamped.
    pub fn recovery_selected(&self) -> usize {
        let n = self.recovery_items().len();
        self.compose
            .recovery
            .open
            .unwrap_or(0)
            .min(n.saturating_sub(1))
    }

    /// Ctrl-X R.
    /// Always opens, on an empty state when nothing needs recovery: a key
    /// pressed after the chord (Enter above all) must never fall through to
    /// the box and send its draft.
    pub(super) fn open_recovery_view(&mut self) {
        self.compose.recovery.open = Some(0);
        self.status = StatusMessage::Info(RECOVERY_HINT.into());
    }

    /// Every key while the view is in front. `None`: not open.
    pub fn recovery_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Option<Vec<Effect>> {
        self.compose.recovery.open?;
        if self.mode != Mode::Compose {
            self.compose.recovery.open = None;
            return None;
        }
        let items = self.recovery_items();
        let sel = self.recovery_selected();
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let mut effects = Vec::new();
        match code {
            KeyCode::Char('c') if ctrl => self.compose.recovery.open = None,
            _ if ctrl || mods.contains(KeyModifiers::ALT) => {}
            KeyCode::Esc | KeyCode::Char('q') => self.compose.recovery.open = None,
            // The empty state takes every other key and does nothing.
            _ if items.is_empty() => {}
            KeyCode::Up | KeyCode::Char('k') => {
                self.compose.recovery.open = Some(sel.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.compose.recovery.open = Some((sel + 1).min(items.len() - 1))
            }
            KeyCode::Enter | KeyCode::Char('r') => self.restore_recovered(&items[sel]),
            // `g` as in hsm's view.
            KeyCode::Char('s' | 'g') => effects = self.reconcile(&items[sel]),
            KeyCode::Char('d') | KeyCode::Delete => {
                let it = &items[sel];
                self.compose.recovery.dismissed.insert((it.thread, it.turn));
                self.compose.recovery.notes.remove(&(it.thread, it.turn));
                self.status =
                    StatusMessage::Info("復旧の一覧から外しました (会話の記録はそのまま)".into());
            }
            _ => {}
        }
        Some(effects)
    }

    /// Puts the prompt back into its own box: focus moves to the prompt's
    /// exact owner first, and a draft there is never overwritten.
    fn restore_recovered(&mut self, item: &RecoveryItem) {
        if self.compose_thread_id() != Some(item.thread) {
            self.open_thread_box(item.thread);
        }
        if !self.compose.input.is_empty() {
            self.status = StatusMessage::Error(
                "入力欄に下書きがあります: 送るか Ctrl-C で消してから戻してください".into(),
            );
            return;
        }
        self.compose.input.set(&item.prompt);
        self.compose.history_pos = None;
        self.compose.recovery.open = None;
        self.status = StatusMessage::Info(if item.receipt == Receipt::Saved {
            "入力欄に戻しました (まだ送っていません) · 履歴に保存済みなので、送ると二重になります"
                .into()
        } else {
            "入力欄に戻しました (まだ送っていません) · 送るときは Enter".into()
        });
    }

    /// `s`: one live, read-only `preview` read of the exact owner.
    fn reconcile(&mut self, item: &RecoveryItem) -> Vec<Effect> {
        let Some(owner) = self
            .compose
            .threads
            .iter()
            .find(|t| t.id == item.thread)
            .and_then(|t| t.owner.clone())
        else {
            self.status = StatusMessage::Error(
                "セッション ID が分からないため照合できません (入力欄に戻すか外してください)"
                    .into(),
            );
            return Vec::new();
        };
        if self.compose.recovery.inflight.contains_key(&owner) {
            return Vec::new();
        }
        let keys: Vec<(u64, usize)> = self
            .recovery_items()
            .into_iter()
            .filter(|x| {
                self.compose
                    .threads
                    .iter()
                    .any(|t| t.id == x.thread && t.owner.as_ref() == Some(&owner))
            })
            .map(|x| (x.thread, x.turn))
            .collect();
        for k in &keys {
            self.compose
                .recovery
                .notes
                .insert(*k, ReconcileNote::Checking);
        }
        self.compose.recovery.generation += 1;
        let generation = self.compose.recovery.generation;
        self.compose
            .recovery
            .inflight
            .insert(owner.clone(), (generation, keys));
        let mut request = bridge::preview_request(&owner, self.config_path.as_deref());
        request["include_archived"] = serde_json::json!(self.include_archived);
        vec![Effect::Submit(BridgeJob {
            generation,
            kind: JobKind::Reconcile(owner),
            request,
        })]
    }

    /// The reconciliation read's answer. A prompt counts as saved only when
    /// the history holds more copies of it than were there before it was
    /// sent (the send-time snapshot plus earlier turns with the same text).
    pub(super) fn apply_reconcile(
        &mut self,
        owner: OwnerKey,
        generation: u64,
        result: Result<serde_json::Value, String>,
    ) {
        let Some((g, keys)) = self.compose.recovery.inflight.get(&owner).cloned() else {
            return;
        };
        if g != generation {
            return;
        }
        self.compose.recovery.inflight.remove(&owner);
        let messages = match result.map(serde_json::from_value::<model::PreviewResponse>) {
            Ok(Ok(p)) if p.ok => Ok(p.messages),
            Ok(Ok(p)) => Err(p.error.unwrap_or_else(|| "履歴を読めませんでした".into())),
            Ok(Err(e)) => Err(format!("malformed preview response: {e}")),
            Err(e) => Err(e),
        };
        let messages = match messages {
            Ok(m) => m,
            Err(e) => {
                let e = sanitize_for_display(&e);
                for k in keys {
                    self.compose
                        .recovery
                        .notes
                        .insert(k, ReconcileNote::Failed(e.clone()));
                }
                return;
            }
        };
        for (thread, turn) in keys {
            let Some(t) = self.compose.threads.iter_mut().find(|t| t.id == thread) else {
                continue;
            };
            if t.owner.as_ref() != Some(&owner) || turn >= t.turns.len() {
                continue;
            }
            let prompt = t.turns[turn].prompt.trim().to_string();
            let count = |ms: &[PreviewMessage]| {
                ms.iter()
                    .filter(|m| m.role == "user" && m.content.trim() == prompt)
                    .count()
            };
            let before = count(&t.base)
                + t.turns[..turn]
                    .iter()
                    .filter(|x| x.prompt.trim() == prompt)
                    .count();
            let found = count(&messages) > before;
            let x = &mut t.turns[turn];
            let note = if found {
                x.receipt = Receipt::Saved;
                ReconcileNote::Found
            } else {
                if x.receipt != Receipt::Saved {
                    x.receipt = Receipt::Unknown;
                }
                ReconcileNote::NotFound
            };
            self.compose.recovery.notes.insert((thread, turn), note);
        }
    }

    /// Rows for the view: (text, emphasis) pairs, already sanitized.
    pub fn recovery_lines(&self) -> Vec<(String, bool)> {
        let items = self.recovery_items();
        let sel = self.recovery_selected();
        let mut out = vec![
            (
                "自動では再送しません。リースの取得や gateway の再起動もしません。".to_string(),
                false,
            ),
            (String::new(), false),
        ];
        if items.is_empty() {
            out.push((RECOVERY_EMPTY.to_string(), false));
        }
        for (i, it) in items.iter().enumerate() {
            let mark = if i == sel { "›" } else { " " };
            out.push((
                format!(
                    "{mark} {} · {}",
                    sanitize_for_display(&it.owner_label),
                    it.receipt.trail()
                ),
                i == sel,
            ));
            let first: String = sanitize_for_display(&it.prompt)
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            let more = it.prompt.lines().count().saturating_sub(1);
            out.push((
                if more > 0 {
                    format!("    送信内容: {first} (ほか {more} 行)")
                } else {
                    format!("    送信内容: {first}")
                },
                false,
            ));
            out.push((
                format!("    理由: {}", sanitize_for_display(&it.error)),
                false,
            ));
            if let Some(note) = &it.note {
                out.push((format!("    {}", note.text()), false));
            }
            if it.held > 0 {
                out.push((
                    format!("    予約 {} 件は保留中 (入力欄の Enter で再開)", it.held),
                    false,
                ));
            }
        }
        out
    }
}
