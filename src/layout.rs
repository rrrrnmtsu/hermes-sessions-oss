//! Pure column-width geometry for the three-pane body (Sources/Sessions/
//! Preview). Kept free of any ratatui types so the width arithmetic can be
//! tested in isolation from rendering: the previous 30/35/35 percentage
//! split wasted ~45 columns on a short source/profile tree at wide (151col)
//! terminals and starved Sessions/Preview, while at narrow terminals all
//! three panes shrank proportionally into unreadable slivers instead of
//! some panes collapsing in favor of the others.

/// Runtime-adjustable layout knobs. Preferences persist widths and pane
/// visibility; the transient compact Preview overlay is never restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutState {
    /// Desired Sources column width in terminal cells, before clamping to
    /// what actually fits. Adjusted by `[`/`]`.
    pub sources_width: u16,
    /// Signed shift (in columns) of the Sessions/Preview split away from the
    /// bounded title width, positive meaning "more to Sessions". Adjusted
    /// by `{`/`}`.
    pub balance: i16,
    /// User-toggled visibility (`b`). Independent of whether the pane
    /// actually fits at the current width.
    pub show_sources: bool,
    /// User-toggled visibility (`v`) for the Preview *column*, used only
    /// once the terminal is wide enough ([`WIDE_THRESHOLD`]) to show it
    /// alongside Sources/Sessions without squeezing either into a sliver.
    pub show_preview: bool,
    /// Separate, narrower-width-only toggle (also `v`, but below
    /// [`WIDE_THRESHOLD`]): whether the ad-hoc full-frame Preview overlay
    /// is open. Compact terminals default this to closed so Sources and
    /// Sessions keep the room — three proportionally-shrunk panes were
    /// unreadable at 80/100 columns — and a deliberate `v` press opens a
    /// generously-sized overlay instead of a thin third column.
    pub preview_overlay: bool,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            sources_width: SOURCES_DEFAULT,
            balance: 0,
            show_sources: true,
            show_preview: true,
            preview_overlay: false,
        }
    }
}

pub const SOURCES_DEFAULT: u16 = 26;
pub const SOURCES_MIN: u16 = 16;
pub const SOURCES_MAX: u16 = 50;
pub const SOURCES_STEP: u16 = 2;

pub const SESSIONS_MIN: u16 = 30;
pub const SESSIONS_DEFAULT_MAX: u16 = 60;
pub const PREVIEW_MIN: u16 = 24;
const PREVIEW_SHARE_PERCENT: u16 = 60;

/// Below this width, Preview never renders as a third column — even if
/// `show_preview` is true — because proportionally splitting Sources,
/// Sessions, and Preview at 80/100 columns left all three too narrow to be
/// useful. Sessions gets the room instead; `v` opens an overlay there (see
/// [`LayoutState::preview_overlay`]) rather than a sliver column.
pub const WIDE_THRESHOLD: u16 = 120;

/// Width of the ad-hoc Preview overlay as a percentage of the full
/// viewport, shared between the geometry math here (so scroll bounds are
/// computed against the same width) and the actual popup rect in `ui.rs`.
pub const PREVIEW_OVERLAY_WIDTH_PERCENT: u16 = 90;

/// Height counterpart to [`PREVIEW_OVERLAY_WIDTH_PERCENT`], shared between
/// the scroll-bound math in `app.rs` and the actual overlay popup rect in
/// `ui.rs` for the same reason: both must agree on the real rendered size.
pub const PREVIEW_OVERLAY_HEIGHT_PERCENT: u16 = 90;

pub const BALANCE_STEP: i16 = 4;
pub const BALANCE_MAX: i16 = 60;

impl LayoutState {
    pub fn grow_sources(&mut self) {
        self.sources_width = (self.sources_width + SOURCES_STEP).min(SOURCES_MAX);
    }

    pub fn shrink_sources(&mut self) {
        self.sources_width = self
            .sources_width
            .saturating_sub(SOURCES_STEP)
            .max(SOURCES_MIN);
    }

    /// Shifts the Sessions/Preview split toward Sessions (`}`).
    pub fn shift_balance_toward_sessions(&mut self) {
        self.balance = (self.balance + BALANCE_STEP).clamp(-BALANCE_MAX, BALANCE_MAX);
    }

    /// Shifts the Sessions/Preview split toward Preview (`{`).
    pub fn shift_balance_toward_preview(&mut self) {
        self.balance = (self.balance - BALANCE_STEP).clamp(-BALANCE_MAX, BALANCE_MAX);
    }

    /// Resets width/balance to defaults (`=`). Deliberately leaves
    /// show_sources/show_preview alone: visibility toggles are a separate
    /// concern from sizing.
    pub fn reset_sizes(&mut self) {
        self.sources_width = SOURCES_DEFAULT;
        self.balance = 0;
    }

    pub fn toggle_sources(&mut self) {
        self.show_sources = !self.show_sources;
    }

    pub fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
    }

    pub fn toggle_preview_overlay(&mut self) {
        self.preview_overlay = !self.preview_overlay;
    }
}

/// The widths/visibility actually produced for one frame. `sources_width`
/// and `preview_width` are 0 when that pane is not visible (either toggled
/// off, or auto-collapsed because the terminal is too narrow to fit it
/// alongside Sessions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyGeometry {
    pub sources_width: u16,
    pub sessions_width: u16,
    pub preview_width: u16,
    pub sources_visible: bool,
    pub preview_visible: bool,
}

/// Computes pane widths for `total_width` columns. Sessions is never
/// hidden — it always gets whatever is left — and is the last thing to
/// shrink: Preview collapses before Sources, and Sources collapses before
/// Sessions is allowed to go below [`SESSIONS_MIN`].
pub fn compute_body_geometry(total_width: u16, state: &LayoutState) -> BodyGeometry {
    let sources_desired = state.sources_width.clamp(SOURCES_MIN, SOURCES_MAX);
    let sources_visible =
        state.show_sources && total_width >= sources_desired.saturating_add(SESSIONS_MIN);
    let sources_width = if sources_visible { sources_desired } else { 0 };
    let remaining = total_width.saturating_sub(sources_width);

    let preview_visible = state.show_preview
        && total_width >= WIDE_THRESHOLD
        && remaining >= SESSIONS_MIN.saturating_add(PREVIEW_MIN);
    if !preview_visible {
        return BodyGeometry {
            sources_width,
            sessions_width: remaining,
            preview_width: 0,
            sources_visible,
            preview_visible: false,
        };
    }

    let preview_share = (remaining as u32 * PREVIEW_SHARE_PERCENT as u32 / 100) as u16;
    // Titles need a readable bound, not ever-growing space on wide terminals.
    // The cap applies before manual balance so explicit user sizing still wins.
    let base_sessions = (remaining - preview_share).min(SESSIONS_DEFAULT_MAX);
    let base_preview = (remaining - base_sessions) as i32;
    let balance = state.balance.clamp(-BALANCE_MAX, BALANCE_MAX) as i32;
    let upper_bound = (remaining - SESSIONS_MIN) as i32;
    let preview_width = (base_preview - balance).clamp(PREVIEW_MIN as i32, upper_bound) as u16;
    let sessions_width = remaining - preview_width;

    BodyGeometry {
        sources_width,
        sessions_width,
        preview_width,
        sources_visible,
        preview_visible: true,
    }
}

/// Uses the renderer's own word wrapper, including odd-width CJK cells;
/// an independent approximation can leave the final wrapped row unreachable.
pub fn wrapped_row_count(text: &str, width: u16) -> usize {
    use ratatui::widgets::{Paragraph, Wrap};
    if text.is_empty() {
        return 0;
    }
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width)
}

pub fn preview_overlay_size(width: u16, height: u16) -> (u16, u16) {
    (
        (width as u32 * PREVIEW_OVERLAY_WIDTH_PERCENT as u32 / 100) as u16,
        (height as u32 * PREVIEW_OVERLAY_HEIGHT_PERCENT as u32 / 100) as u16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_geometry_at_151x50_favors_preview_over_short_titles() {
        let g = compute_body_geometry(151, &LayoutState::default());
        assert_eq!(g.sources_width, 26);
        assert_eq!(g.sessions_width, 50);
        assert_eq!(g.preview_width, 75);
        assert_eq!(g.sources_width + g.sessions_width + g.preview_width, 151);
        assert!(g.sources_visible && g.preview_visible);
    }

    #[test]
    fn default_geometry_at_120x32_prioritizes_preview_over_short_titles() {
        let g = compute_body_geometry(120, &LayoutState::default());
        assert_eq!(g.sources_width, 26);
        assert_eq!(g.sessions_width, 38);
        assert_eq!(g.preview_width, 56);
        assert!(g.preview_width > g.sessions_width);
        assert_eq!(g.sources_width + g.sessions_width + g.preview_width, 120);
    }

    #[test]
    fn default_geometry_at_100x30_also_hides_the_preview_column() {
        let g = compute_body_geometry(100, &LayoutState::default());
        assert!(
            !g.preview_visible,
            "100 columns is still below WIDE_THRESHOLD"
        );
        assert_eq!(g.sources_width, 26);
        assert_eq!(g.sessions_width, 74);
        assert_eq!(g.preview_width, 0);
        assert_eq!(g.sources_width + g.sessions_width, 100);
    }

    #[test]
    fn default_geometry_at_80x24_hides_the_preview_column_and_gives_sessions_the_room() {
        // Squeezing three panes into 80 columns (26/30/24) left Sessions
        // too narrow for a readable two-line title/metadata entry. Below
        // WIDE_THRESHOLD, Preview never renders as a column — Sources and
        // Sessions get the width instead; `v` opens an overlay for Preview.
        let g = compute_body_geometry(80, &LayoutState::default());
        assert!(g.sources_visible, "80 columns must still fit Sources");
        assert!(
            !g.preview_visible,
            "below WIDE_THRESHOLD, Preview must not take a column"
        );
        assert_eq!(g.sources_width, 26);
        assert_eq!(g.sessions_width, 54, "Sessions absorbs all of the rest");
        assert_eq!(g.preview_width, 0);
        assert_eq!(g.sources_width + g.sessions_width, 80);
    }

    #[test]
    fn wide_threshold_is_the_exact_cutoff_for_the_preview_column() {
        let below = compute_body_geometry(WIDE_THRESHOLD - 1, &LayoutState::default());
        assert!(!below.preview_visible);
        let at = compute_body_geometry(WIDE_THRESHOLD, &LayoutState::default());
        assert!(at.preview_visible);
    }

    #[test]
    fn tiny_width_collapses_to_sessions_only_without_underflow() {
        for w in [1u16, 5, 10, 20] {
            let g = compute_body_geometry(w, &LayoutState::default());
            assert!(!g.sources_visible, "width {w}: sources must auto-hide");
            assert!(!g.preview_visible, "width {w}: preview must auto-hide");
            assert_eq!(g.sessions_width, w, "width {w}: sessions takes it all");
            assert_eq!(g.sources_width, 0);
            assert_eq!(g.preview_width, 0);
        }
    }

    #[test]
    fn zero_width_never_panics() {
        let g = compute_body_geometry(0, &LayoutState::default());
        assert_eq!(g.sessions_width, 0);
        assert_eq!(g.sources_width, 0);
        assert_eq!(g.preview_width, 0);
    }

    #[test]
    fn explicit_toggle_off_hides_the_pane_regardless_of_width() {
        let state = LayoutState {
            show_sources: false,
            ..LayoutState::default()
        };
        let g = compute_body_geometry(151, &state);
        assert!(!g.sources_visible);
        assert_eq!(g.sources_width, 0);
        assert_eq!(g.sessions_width + g.preview_width, 151);

        let state = LayoutState {
            show_preview: false,
            ..LayoutState::default()
        };
        let g = compute_body_geometry(151, &state);
        assert!(!g.preview_visible);
        assert_eq!(g.preview_width, 0);
        assert_eq!(g.sources_width + g.sessions_width, 151);
    }

    #[test]
    fn grow_and_shrink_sources_are_clamped() {
        let mut state = LayoutState::default();
        for _ in 0..100 {
            state.grow_sources();
        }
        assert_eq!(state.sources_width, SOURCES_MAX);
        for _ in 0..100 {
            state.shrink_sources();
        }
        assert_eq!(state.sources_width, SOURCES_MIN);
    }

    #[test]
    fn balance_shift_is_clamped_and_moves_width_between_sessions_and_preview() {
        let mut state = LayoutState::default();
        for _ in 0..100 {
            state.shift_balance_toward_sessions();
        }
        assert_eq!(state.balance, BALANCE_MAX);
        let g = compute_body_geometry(151, &state);
        assert_eq!(g.preview_width, PREVIEW_MIN, "pushed to the preview floor");

        for _ in 0..100 {
            state.shift_balance_toward_preview();
        }
        assert_eq!(state.balance, -BALANCE_MAX);
        let g = compute_body_geometry(151, &state);
        assert_eq!(
            g.sessions_width, SESSIONS_MIN,
            "pushed to the sessions floor"
        );
    }

    #[test]
    fn wrapped_row_count_counts_one_row_per_short_line() {
        assert_eq!(wrapped_row_count("hello\nworld\n", 20), 2);
    }

    #[test]
    fn wrapped_row_count_counts_a_blank_line_as_one_row() {
        assert_eq!(wrapped_row_count("a\n\nb", 20), 3);
    }

    #[test]
    fn wrapped_row_count_wraps_a_single_long_line_across_multiple_rows() {
        // 11 words of 4 chars + spaces at width 10 cannot fit on one row.
        let line = "aaaa bbbb cccc dddd eeee ffff gggg hhhh";
        let rows = wrapped_row_count(line, 10);
        assert!(
            rows > 1,
            "a line far longer than the width must wrap to more than one row"
        );
    }

    #[test]
    fn wrapped_row_count_hard_wraps_one_long_cjk_run_with_no_spaces() {
        // 100 full-width characters (width 2 each = 200 cells) with no
        // whitespace at all: must hard-wrap by display cell, not get
        // stuck as "one unbreakable row" the way a naive word-wrap would.
        let line = "あ".repeat(100);
        let rows = wrapped_row_count(&line, 20);
        // 200 display cells / 20 per row = exactly 10 rows.
        assert_eq!(rows, 10);
    }

    #[test]
    fn wrapped_row_count_splits_embedded_newlines_within_one_logical_entry_first() {
        // A single preview "line" (e.g. one message's body) can itself
        // contain embedded newlines; those must each become their own row
        // before wrapping, exactly like `Text::from::<&str>` splits on
        // `\n` before handing lines to `Paragraph`/`Wrap`.
        let embedded_multiline_message = (0..30)
            .map(|i| format!("body line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rows = wrapped_row_count(&embedded_multiline_message, 40);
        assert_eq!(
            rows, 30,
            "each embedded newline must become its own row, not collapse into one"
        );
    }

    #[test]
    fn wrapped_row_count_sums_across_a_multiline_body_so_scroll_can_reach_the_true_end() {
        let lines: Vec<String> = (0..50).map(|i| format!("line {i}")).collect();
        let rows = wrapped_row_count(&lines.join("\n"), 40);
        assert_eq!(
            rows, 50,
            "every short line fits on its own single row at width 40"
        );

        // Now make one of those 50 lines long enough to wrap to 3 rows;
        // the total must grow accordingly, not stay pinned at the raw
        // string count.
        let mut lines = lines;
        lines[25] = "x".repeat(100);
        let rows_with_long_line = wrapped_row_count(&lines.join("\n"), 40);
        assert!(
            rows_with_long_line > 50,
            "a wrapped long line must add extra rows beyond the raw line count"
        );
    }

    #[test]
    fn wrapped_row_count_is_zero_width_safe() {
        assert_eq!(wrapped_row_count("anything", 0), 0);
        assert_eq!(wrapped_row_count("", 40), 0);
    }

    #[test]
    fn reset_sizes_restores_defaults_but_leaves_visibility_toggles_alone() {
        let mut state = LayoutState::default();
        state.grow_sources();
        state.shift_balance_toward_sessions();
        state.show_preview = false;
        state.reset_sizes();
        assert_eq!(state.sources_width, SOURCES_DEFAULT);
        assert_eq!(state.balance, 0);
        assert!(!state.show_preview, "reset must not touch visibility");
    }
}
