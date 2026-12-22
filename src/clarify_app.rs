//! Round 11 (input slice): Hermes Desktop's clarify behaviour in the box.
//!
//! - Several clarify questions pending for one thread show as one card. A
//!   picked or typed answer is only staged here; one confirm
//!   (`確定して続ける`, Ctrl-Enter, Ctrl-X Enter) sends every answer in
//!   arrival order, unanswered ones as スキップ (decline). Approvals never
//!   join the card: they wait in arrival order (or jump ahead of a parked
//!   clarify) and keep their own allow_once / reject_once modal.
//! - Ctrl-X A parks a clarify that accepts free text: the input box is
//!   usable again, and plain text sent from it answers the parked question
//!   (a slash command or a prompt with images is not an answer). Ctrl-X A
//!   again brings the question back. A letter typed on a clarify goes into
//!   its free-text row. Typing never answers an approval.
//!
//! Nothing is sent but what the user picked or typed, exactly as before.
use super::*;
use serde_json::{Value, json};

/// The bridge's cap on one free-text answer (`MAX_ANSWER_CHARS`).
pub const MAX_ANSWER_CHARS: usize = 4_000;

pub const CARD_CONFIRM_LABEL: &str = "確定して続ける";
pub const CARD_HINT: &str = "Tab/←→ 質問を移動 · Enter 決定 · Esc スキップ · Ctrl-Enter / Ctrl-X Enter 確定 · Ctrl-X A 入力欄で答える";
pub const CARD_CONFIRM_HINT: &str =
    "Enter で送信 · Tab/↑ 質問に戻る · Ctrl-B あとで (何も送らない)";

/// What the card shows: its questions in arrival order and the focus
/// (`None`: the confirm row).
pub struct ClarifyCard<'a> {
    pub questions: Vec<&'a AskState>,
    pub focus: Option<usize>,
    pub staged: usize,
    pub approvals_waiting: usize,
}

impl TurnThread {
    /// Every pending question goes away with the turn (or the connection).
    pub fn clear_asks(&mut self) {
        self.ask = None;
        self.more_asks.clear();
        self.card_confirm = false;
        self.clarify_parked = false;
    }

    /// A new question from the agent. It never replaces one already
    /// pending (the bridge still waits for that one's answer).
    pub(super) fn push_ask(&mut self, mut ask: AskState) {
        self.ask_seq += 1;
        ask.seq = self.ask_seq;
        let front_parked = self.clarify_parked
            && self
                .ask
                .as_ref()
                .is_some_and(|a| a.kind == AskKind::Clarify);
        match self.ask.as_mut() {
            None => self.ask = Some(ask),
            Some(front) if front_parked && ask.kind == AskKind::Approval => {
                // A parked clarify must not hide an approval.
                let old = std::mem::replace(front, ask);
                self.more_asks.push(old);
            }
            Some(_) => self.more_asks.push(ask),
        }
    }

    /// After the front question was answered: the next one in arrival
    /// order (an approval first while a clarify is parked).
    pub(super) fn next_front(&mut self) {
        self.card_confirm = false;
        if self.ask.is_some() || self.more_asks.is_empty() {
            if self.ask.is_none() {
                self.clarify_parked = false;
            }
            return;
        }
        let pick = self
            .more_asks
            .iter()
            .enumerate()
            .filter(|(_, a)| !self.clarify_parked || a.kind == AskKind::Approval)
            .min_by_key(|(_, a)| a.seq)
            .or_else(|| self.more_asks.iter().enumerate().min_by_key(|(_, a)| a.seq))
            .map(|(i, _)| i);
        if let Some(i) = pick {
            self.ask = Some(self.more_asks.remove(i));
        }
    }

    /// The card's question sequence numbers, in arrival order; empty unless
    /// the front is a clarify and at least one more clarify waits.
    fn card_seqs(&self) -> Vec<u64> {
        let Some(front) = self.ask.as_ref().filter(|a| a.kind == AskKind::Clarify) else {
            return Vec::new();
        };
        let mut seqs: Vec<u64> = self
            .more_asks
            .iter()
            .filter(|a| a.kind == AskKind::Clarify)
            .map(|a| a.seq)
            .collect();
        if seqs.is_empty() {
            return seqs;
        }
        seqs.push(front.seq);
        seqs.sort_unstable();
        seqs
    }

    fn card_question(&self, seq: u64) -> Option<&AskState> {
        self.ask
            .iter()
            .chain(self.more_asks.iter())
            .find(|a| a.seq == seq)
    }

    /// Puts question `seq` in front (where the per-question keys act).
    fn focus_seq(&mut self, seq: u64) {
        self.card_confirm = false;
        let Some(front) = self.ask.as_mut() else {
            return;
        };
        if front.seq == seq {
            return;
        }
        if let Some(i) = self.more_asks.iter().position(|a| a.seq == seq) {
            std::mem::swap(front, &mut self.more_asks[i]);
        }
    }

    /// After staging: the next unanswered question after the focus, or the
    /// confirm row when every question has an answer.
    fn advance_card(&mut self) {
        let seqs = self.card_seqs();
        let cur = self.ask.as_ref().map(|a| a.seq).unwrap_or_default();
        let at = seqs.iter().position(|s| *s == cur).unwrap_or(0);
        let next = (1..=seqs.len())
            .map(|k| seqs[(at + k) % seqs.len()])
            .find(|s| self.card_question(*s).is_some_and(|q| q.staged.is_none()));
        match next {
            Some(s) => self.focus_seq(s),
            None => self.card_confirm = true,
        }
    }

    /// The answers of every card question, in arrival order; `None` when
    /// nothing is staged yet. Removes the card's questions.
    fn take_card_answers(&mut self) -> Option<Vec<Value>> {
        let seqs = self.card_seqs();
        if !seqs
            .iter()
            .any(|s| self.card_question(*s).is_some_and(|q| q.staged.is_some()))
        {
            return None;
        }
        let mut out = Vec::new();
        for s in &seqs {
            if let Some(q) = self.card_question(*s) {
                let mut a = q.staged.clone().unwrap_or_else(|| json!({"decline": true}));
                a["op"] = json!("answer");
                a["rid"] = q.rid.clone();
                out.push(a);
            }
        }
        self.ask = None;
        self.more_asks.retain(|a| !seqs.contains(&a.seq));
        self.clarify_parked = false;
        self.next_front();
        Some(out)
    }
}

impl App {
    /// The card, while it is on screen.
    pub fn clarify_card(&self) -> Option<ClarifyCard<'_>> {
        self.compose_ask()?;
        let t = self.compose_thread()?;
        let seqs = t.card_seqs();
        if seqs.is_empty() {
            return None;
        }
        let questions: Vec<&AskState> = seqs.iter().filter_map(|s| t.card_question(*s)).collect();
        let front = t.ask.as_ref()?.seq;
        Some(ClarifyCard {
            focus: (!t.card_confirm)
                .then(|| questions.iter().position(|q| q.seq == front))
                .flatten(),
            staged: questions.iter().filter(|q| q.staged.is_some()).count(),
            approvals_waiting: t
                .more_asks
                .iter()
                .filter(|a| a.kind == AskKind::Approval)
                .count(),
            questions,
        })
    }

    /// A clarify waits while the box is in use: plain text answers it.
    pub fn clarify_parked(&self) -> bool {
        self.compose_thread().is_some_and(|t| {
            t.clarify_parked && t.ask.as_ref().is_some_and(|a| a.kind == AskKind::Clarify)
        })
    }

    /// The line above the input while a clarify is parked.
    pub fn clarify_parked_note(&self) -> Option<String> {
        if self.mode != Mode::Compose || !self.clarify_parked() {
            return None;
        }
        let t = self.compose_thread()?;
        let n = t.card_seqs().len().max(1);
        let q: String = crate::sanitize::sanitize_for_display(&t.ask.as_ref()?.question)
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(40)
            .collect();
        let count = if n > 1 {
            format!(" (ほか {} 問)", n - 1)
        } else {
            String::new()
        };
        Some(format!(
            "? 回答待ちの質問: {q}{count} · 入力して Enter で回答 · Ctrl-X A で選択肢に戻る"
        ))
    }

    /// The request id that names what is in view: the card's first
    /// question while the card shows (moving inside it is not a new
    /// question), else the front question.
    pub(super) fn visible_question_rid(&self) -> Option<String> {
        self.compose_ask()?;
        let t = self.compose_thread()?;
        match t.card_seqs().first() {
            Some(s) => Some(t.card_question(*s)?.rid.to_string()),
            None => Some(t.ask.as_ref()?.rid.to_string()),
        }
    }

    /// Keys while the card is in front. `None`: not a card (or a key the
    /// ordinary question handler takes, its answer staged by the caller).
    pub(super) fn card_key(&mut self, key: KeyCode) -> Option<Vec<Effect>> {
        let id = self.compose_thread_id()?;
        let t = self.thread_mut(id)?;
        let seqs = t.card_seqs();
        if seqs.is_empty() {
            return None;
        }
        let editing = t.ask.as_ref().is_some_and(|a| a.editing.is_some());
        if editing {
            return None;
        }
        let cur = t.ask.as_ref().map(|a| a.seq).unwrap_or_default();
        let at = seqs.iter().position(|s| *s == cur).unwrap_or(0);
        let n = seqs.len();
        if t.card_confirm {
            match key {
                KeyCode::Enter => return Some(self.confirm_card()),
                KeyCode::Up | KeyCode::BackTab | KeyCode::Left | KeyCode::Esc => {
                    t.focus_seq(seqs[n - 1])
                }
                KeyCode::Tab | KeyCode::Right | KeyCode::Down => t.focus_seq(seqs[0]),
                _ => {}
            }
            return Some(Vec::new());
        }
        match key {
            KeyCode::Tab | KeyCode::Right => {
                if at + 1 == n {
                    t.card_confirm = true;
                } else {
                    t.focus_seq(seqs[at + 1]);
                }
            }
            KeyCode::BackTab | KeyCode::Left => {
                if at > 0 {
                    t.focus_seq(seqs[at - 1]);
                }
            }
            KeyCode::Esc => {
                let ask = t.ask.as_mut()?;
                if ask.staged.take().is_none() {
                    ask.staged = Some(json!({"decline": true}));
                    t.advance_card();
                }
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// The ordinary question handler produced `answer` for the front
    /// question: in a card it is staged, not sent. `true`: staged.
    pub(super) fn stage_card_answer(&mut self, id: u64, answer: &Value) -> bool {
        let Some(t) = self.thread_mut(id) else {
            return false;
        };
        if t.card_seqs().is_empty() {
            return false;
        }
        if let Some(ask) = t.ask.as_mut() {
            ask.staged = Some(answer.clone());
            ask.editing = None;
        }
        t.advance_card();
        true
    }

    /// `確定して続ける` / Ctrl-Enter / Ctrl-X Enter on the card.
    pub(super) fn confirm_card(&mut self) -> Vec<Effect> {
        let Some(id) = self.compose_thread_id() else {
            return Vec::new();
        };
        let Some(t) = self.thread_mut(id) else {
            return Vec::new();
        };
        let epoch = t.epoch;
        match t.take_card_answers() {
            Some(answers) => answers
                .into_iter()
                .map(|a| Effect::AcpSend(id, epoch, a))
                .collect(),
            None => {
                self.status = StatusMessage::Error(
                    "まだ回答がありません (選ぶか Esc でスキップしてから確定してください)".into(),
                );
                Vec::new()
            }
        }
    }

    /// Ctrl-Enter over a question: confirms a card (nothing else).
    pub(super) fn card_ctrl_enter(&mut self) -> Option<Vec<Effect>> {
        self.clarify_card()?;
        Some(self.confirm_card())
    }

    /// Ctrl-X A on a clarify: back to the input box, the question kept pending.
    pub(super) fn park_clarify(&mut self) {
        let Some(id) = self.compose_thread_id() else {
            return;
        };
        let Some(t) = self.thread_mut(id) else {
            return;
        };
        let Some(front) = t.ask.as_ref().filter(|a| a.kind == AskKind::Clarify) else {
            return;
        };
        let mut seqs = t.card_seqs();
        if seqs.is_empty() {
            seqs.push(front.seq);
        }
        if !seqs
            .iter()
            .any(|s| t.card_question(*s).is_some_and(AskState::has_other))
        {
            self.status = StatusMessage::Error(
                "この質問は選択肢から選んでください (入力欄の文章では答えられません)".into(),
            );
            return;
        }
        let carried = t.ask.as_mut().and_then(|a| a.editing.take());
        t.clarify_parked = true;
        t.card_confirm = false;
        if let Some(text) = carried.filter(|s| !s.trim().is_empty())
            && self.compose.input.is_empty()
        {
            self.compose.input.set(&text);
        }
        self.status = StatusMessage::Info(
            "質問は保留中です: 入力して Enter で回答 · Ctrl-X A で選択肢に戻る".into(),
        );
    }

    /// Ctrl-X A.
    pub(super) fn unpark_clarify(&mut self) {
        let parked = self.clarify_parked();
        match self.compose_thread_id().and_then(|id| self.thread_mut(id)) {
            Some(t) if parked => t.clarify_parked = false,
            _ => {
                self.status = StatusMessage::Info("保留中の質問はありません".into());
            }
        }
    }

    /// Enter in the box while a clarify is parked: plain text answers it.
    /// `None`: not an answer (no parked clarify, a slash command, images,
    /// an empty box), so the send goes on as usual.
    pub(super) fn answer_parked_with_input(&mut self) -> Option<Vec<Effect>> {
        if !self.clarify_parked() {
            return None;
        }
        let raw = self.compose.input.to_string();
        if raw.trim().is_empty() || raw.trim_start().starts_with('/') {
            return None;
        }
        let text = self.expand_pills(&raw);
        if !self.images_in_text(&text).is_empty() {
            return None;
        }
        if text.chars().count() > MAX_ANSWER_CHARS {
            self.status = StatusMessage::Error(format!(
                "回答は {MAX_ANSWER_CHARS} 文字までです (いま {} 文字)",
                text.chars().count()
            ));
            return Some(Vec::new());
        }
        let id = self.compose_thread_id()?;
        let t = self.thread_mut(id)?;
        let epoch = t.epoch;
        let mut seqs = t.card_seqs();
        let card = !seqs.is_empty();
        let cur = t.ask.as_ref()?.seq;
        if !card {
            seqs.push(cur);
        }
        let at = seqs.iter().position(|s| *s == cur).unwrap_or(0);
        let target = (0..seqs.len())
            .map(|k| seqs[(at + k) % seqs.len()])
            .find(|s| {
                t.card_question(*s)
                    .is_some_and(|q| q.has_other() && q.staged.is_none())
            });
        let Some(target) = target else {
            self.status = StatusMessage::Error(
                "残りの質問は選択肢から選んでください (Ctrl-X A で戻る)".into(),
            );
            return Some(Vec::new());
        };
        let effects = if card {
            t.focus_seq(target);
            if let Some(q) = t.ask.as_mut() {
                q.staged = Some(json!({"value": text}));
            }
            t.advance_card();
            if t.card_confirm {
                t.take_card_answers()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| Effect::AcpSend(id, epoch, a))
                    .collect()
            } else {
                // The card comes back on the next unanswered question.
                t.clarify_parked = false;
                Vec::new()
            }
        } else {
            let rid = t.ask.take()?.rid;
            t.clarify_parked = false;
            t.next_front();
            vec![Effect::AcpSend(
                id,
                epoch,
                json!({"op": "answer", "rid": rid, "value": text}),
            )]
        };
        self.compose.input.clear();
        self.input_changed();
        self.status = StatusMessage::Info(if effects.is_empty() {
            "回答を控えました (まだ送っていません · 残りの質問へ)".into()
        } else {
            "回答を送りました".into()
        });
        Some(effects)
    }
}
