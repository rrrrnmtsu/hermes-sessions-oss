//! Typed render-only view models for round3 full-screen library panels.
use ratatui::text::Text;

#[derive(Debug, Clone, Default)]
pub struct PanelRow {
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct PanelField {
    pub label: String,
    pub value: String,
    pub focused: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PanelView {
    pub title: String,
    pub summary: String,
    pub rows: Vec<PanelRow>,
    pub selected: Option<usize>,
    pub fields: Vec<PanelField>,
    pub footer: String,
    pub text: Option<Text<'static>>,
    pub scroll: u16,
}
