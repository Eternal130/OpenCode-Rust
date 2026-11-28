//! TUI-16 — mouse text selection → clipboard (util/selection.ts:44-98
//! with app.tsx:546-571): a left-drag over screen cells captures a
//! selection; on release `terminal.copy = "select"` (the non-win32
//! default) writes the selected text to the clipboard with a
//! `Copied to clipboard` toast. `"manual"` (the win32 default) keeps
//! the selection for an explicit copy: ctrl+y (the renderer console's
//! `copy-selection` binding, app.tsx:243) or ctrl+c
//! (selection.ts:82-91), and any other stroke clears it.

use crate::render::{CellColor, Frame};

/// `SelectionBehavior` (types.d.ts:35): `"cell" | "word" | "line"` —
/// the drag model's endpoint extension mode. Cell is the plain anchor
/// → focus rect; word/line extend EACH endpoint through the
/// renderer's native `selectWord`/`selectLine` (the union model of
/// `expandSelectionRange`, text-buffer-view.zig:871-891): the anchor
/// endpoint expands at press, the focus endpoint on every drag, and
/// the selection is the union of the two expanded endpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelectionBehavior {
    #[default]
    Cell,
    Word,
    Line,
}

/// `nextClickBehavior` (renderer.ts:4975-4986): the click-count →
/// behavior mapping. The ref's counter clamps the running count at 3
/// (`Math.min(last.count + 1, 3)`, renderer.ts:4983): 1 = cell,
/// 2 = word, 3 = line, and every press past the third STAYS on line —
/// there is no cell/word cycle restart.
#[must_use]
pub fn behavior_for_click_count(count: u32) -> SelectionBehavior {
    match count {
        1 => SelectionBehavior::Cell,
        2 => SelectionBehavior::Word,
        _ => SelectionBehavior::Line,
    }
}

/// G-601 — the ref's `default_word_boundaries` (opentui 0.5.14
/// `text-buffer-view.zig:65-83`), the nineteen codepoints
/// `selectWord`'s boundary CLASS walks over: NO hyphen, slash or
/// dot (its own doc: "`/` is not a boundary"), so hyphenated
/// identifiers, paths and host-paths select WHOLE, and a space or
/// punctuation run is selectable in its own right ("space and tab
/// runs are selectable instead of mapping to an adjacent word",
/// `:60-64`). Selection does not split on CJK/ASCII transitions.
const WORD_BOUNDARIES: [char; 19] = [
    ' ', '\t', '\'', '"', '│', '`', '|', ':', ';', ',', '(', ')', '[', ']', '{', '}', '<', '>', '$',
];

/// G-601 — `isWordBoundary` (text-buffer-view.zig:1072-1074): the
/// boundary class of a grapheme's first codepoint.
fn is_word_boundary(ch: char) -> bool {
    WORD_BOUNDARIES.contains(&ch)
}

/// G-601 — the boundary class of the grapheme owning cell `x`: a
/// wide-cluster CONTINUATION cell belongs to the preceding grapheme
/// (never a boundary of its own) — walk back to the owner.
fn cell_is_boundary(row: &[crate::render::Cell], x: usize) -> bool {
    let mut at = x;
    while row.get(at).is_some_and(|cell| cell.ch == crate::render::CONTINUATION) {
        if at == 0 {
            // A malformed row-leading continuation: no owner.
            return false;
        }
        at -= 1;
    }
    row.get(at).is_some_and(|cell| is_word_boundary(cell.ch))
}

/// `isWordCodepoint` (utf8.zig:270-272 via editor.rs:1387): ASCII
/// word bytes AND CJK word codepoints — the EDITOR's word-MOTION
/// rule (`selectWord`'s boundary-class rule lives in
/// [`is_word_boundary`] above; the old code wrongly used this one
/// for selection — G-601).
#[allow(dead_code)] // G-601: word_at no longer consults it; kept for the editor-motion parity readers
fn is_word_codepoint(ch: char) -> bool {
    if (ch as u32) <= 0x7F {
        return ch.is_ascii_lowercase()
            || ch.is_ascii_uppercase()
            || ch.is_ascii_digit()
            || ch == '_';
    }
    opentui_core::text_buffer::is_cjk_word_codepoint(ch as u32)
}

/// The row's text extent: one past the last non-blank cell (the
/// char-range model's line end — `coordsToCharOffset`'s clamp).
fn row_extent(row: &[crate::render::Cell]) -> usize {
    row.iter().rposition(|cell| cell.ch != ' ').map_or(0, |at| at + 1)
}

/// G-601 — `selectWord` (text-buffer-view.zig:902-926) as the port's
/// cell model walks it: the press cell's CLASS (boundary vs
/// non-boundary, [`is_word_boundary`] over the grapheme's first
/// codepoint) decides the run — extend both directions while the
/// neighbouring grapheme carries the SAME class; a boundary-class
/// press takes the contiguous boundary run (spaces, tabs, quotes,
/// brackets … mixed — "space and tab runs are selectable instead of
/// mapping to an adjacent word"), and a word-class press takes the
/// whole word run (hyphens, slashes and dots are NOT boundaries:
/// hyphenated identifiers, paths and host-paths select WHOLE).
/// A wide grapheme's CONTINUATION cells belong to the preceding
/// grapheme and never form a boundary of their own.
/// `None` only when the press is past the row's text extent (the
/// ref's newline / end-of-buffer null).
fn word_at(frame: &Frame, x: usize, y: usize) -> Option<(usize, usize)> {
    let row = frame.cells.get(y)?;
    let x = x.min(row.len().saturating_sub(1));
    let extent = row_extent(row);
    if x >= extent {
        return None;
    }
    let expect_boundary = cell_is_boundary(row, x);
    let same_class = |at: usize| cell_is_boundary(row, at) == expect_boundary;
    let mut start = x;
    while start > 0 && same_class(start - 1) {
        start -= 1;
    }
    let mut end = x + 1;
    while end < extent && same_class(end) {
        end += 1;
    }
    Some((start, end))
}

/// A resolved selection: the bounding rect plus the per-endpoint
/// row clamps (the first row's highlight starts at `first_row_start`,
/// the last row's ends at `last_row_end` — interior rows span the
/// full rect width; `usize::MAX` = to the row's text extent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedSelection {
    pub rect: SelectionRect,
    pub first_row_start: usize,
    pub last_row_end: usize,
}

/// A normalized cell rect (inclusive corners).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl SelectionRect {
    fn new(anchor: (usize, usize), head: (usize, usize)) -> Self {
        let x0 = anchor.0.min(head.0);
        let x1 = anchor.0.max(head.0);
        let y0 = anchor.1.min(head.1);
        let y1 = anchor.1.max(head.1);
        Self { x: x0, y: y0, width: x1 - x0 + 1, height: y1 - y0 + 1 }
    }

    /// Whether `cell` sits inside the rect.
    #[must_use]
    pub fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// The drag state machine (`renderer.getSelection()`'s cell model):
/// press arms the anchor, a drag that crosses cells marks the
/// selection, the release resolves it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenSelection {
    anchor: Option<(usize, usize)>,
    head: Option<(usize, usize)>,
    dragged: bool,
    /// Whether the release KEPT the selection (manual copy mode —
    /// v2's renderer keeps the painted selection until the next
    /// stroke).
    retained: bool,
    /// The drag's endpoint-extension mode (`SelectionBehavior`,
    /// types.d.ts:35) — set at press from the click count.
    behavior: SelectionBehavior,
    /// The release-resolved selection manual mode keeps (the
    /// renderer's painted selection until the next stroke).
    retained_selection: Option<ResolvedSelection>,
    /// The resolved selection's press origin — the ctrl+click extend's
    /// anchor. The ref's renderer keeps `currentSelection` (anchor
    /// included) after `finishSelection` (renderer.ts:5046-5052); only
    /// `clearSelection` drops it (renderer.ts:4943-4946). A press that
    /// resolved nothing does NOT keep its origin: the port has no
    /// selectable-renderable model (every press arms), so retaining
    /// bare-click origins would let a later ctrl+click extend from an
    /// arbitrary chrome press — a phantom range the ref never draws.
    retained_anchor: Option<(usize, usize)>,
}

impl ScreenSelection {
    /// A left press arms the anchor (every press starts a potential
    /// selection; the release only resolves one when the pointer
    /// crossed cells). `click_count` picks the behavior
    /// ([`behavior_for_click_count`]): the plain press keeps the
    /// cell model; a double press selects the WORD at the anchor, a
    /// triple the LINE (the renderer's `nextClickBehavior` cycle).
    pub fn press(&mut self, x: usize, y: usize, click_count: u32) {
        self.anchor = Some((x, y));
        self.head = None;
        self.dragged = false;
        self.retained = false;
        self.behavior = behavior_for_click_count(click_count);
        // A press REPLACES the kept selection (the ref's
        // `startSelection` clears the selection state first,
        // renderer.ts:4967, and a press that skips the start gate
        // still clears through the dispatch tail's
        // `clearSelection` — renderer.ts:3807-3814): the old resolved
        // rect and the ctrl-extend anchor drop with it.
        self.retained_selection = None;
        self.retained_anchor = None;
        if self.behavior != SelectionBehavior::Cell {
            // word/line selections arm on the press itself: the
            // expanded anchor endpoint already spans cells (a
            // double-click with no drag move still selects).
            self.head = Some((x, y));
            self.dragged = true;
        }
    }

    /// A left drag extends the head; the first crossing of the anchor
    /// cell marks the drag.
    pub fn drag(&mut self, x: usize, y: usize) {
        if let Some(anchor) = self.anchor {
            self.head = Some((x, y));
            if (x, y) != anchor || self.behavior != SelectionBehavior::Cell {
                // word/line selections arm on the press itself (the
                // expanded anchor endpoint already spans cells).
                self.dragged = true;
            }
        }
    }

    /// The drag's behavior mode.
    #[must_use]
    pub fn behavior(&self) -> SelectionBehavior {
        self.behavior
    }

    /// The release resolves the drag against `frame` (word/line
    /// endpoints expand over its rows; `None` resolves the cell model
    /// only): `Some(resolved)` when a real selection exists. The
    /// state machine resets its drag arm either way; `retained` keeps
    /// the RESOLVED selection queryable for the manual-mode copy
    /// (ctrl+c/ctrl+y over a kept selection — selection.ts:78-84), and
    /// `copy` NEVER clears it (selection.ts:61 — the ref's
    /// `finishSelection` leaves `currentSelection` standing,
    /// renderer.ts:5046-5052): the resolved press origin stays
    /// queryable for the ctrl+click extend.
    pub fn release(&mut self, frame: Option<&Frame>) -> Option<ResolvedSelection> {
        let resolved = self.resolve(frame);
        let origin = self.anchor;
        self.anchor = None;
        self.head = None;
        self.dragged = false;
        self.retained = resolved.is_some();
        self.retained_selection = resolved;
        self.retained_anchor = if resolved.is_some() { origin } else { None };
        resolved
    }

    /// The ctrl+left press over an EXISTING selection extends it: the
    /// focus endpoint moves to the pressed cell (renderer.ts:3734-3740
    /// — `isDragging = true; updateSelection(x, y)`), the anchor and
    /// the drag's behavior mode stay the kept selection's. `false`
    /// when nothing is kept (the press is not consumed: ref falls
    /// through to the normal dispatch — ctrl presses never START a
    /// selection, renderer.ts:3686).
    pub fn extend(&mut self, x: usize, y: usize) -> bool {
        let Some(anchor) = self.retained_anchor else { return false };
        self.anchor = Some(anchor);
        self.head = Some((x, y));
        self.dragged = true;
        self.retained = false;
        self.retained_selection = None;
        true
    }

    /// The current selection resolved against `frame` (drag in flight
    /// or retained) — `expandSelectionRange`'s union model
    /// (text-buffer-view.zig:871-891): cell = the plain rect; word =
    /// the union of the anchor/focus word spans; line = the whole
    /// anchor→focus rows.
    #[must_use]
    pub fn resolve(&self, frame: Option<&Frame>) -> Option<ResolvedSelection> {
        if !self.dragged {
            return self.retained_selection;
        }
        let anchor = self.anchor?;
        let head = self.head.or(self.anchor)?;
        match self.behavior {
            SelectionBehavior::Cell => {
                if anchor == head {
                    return None;
                }
                let rect = SelectionRect::new(anchor, head);
                Some(ResolvedSelection {
                    rect,
                    first_row_start: rect.x,
                    last_row_end: rect.x + rect.width,
                })
            }
            SelectionBehavior::Line => {
                let frame = frame?;
                let y0 = anchor.1.min(head.1);
                let y1 = anchor.1.max(head.1);
                let height = y1 - y0 + 1;
                let width = frame.width.max(1);
                Some(ResolvedSelection {
                    rect: SelectionRect { x: 0, y: y0, width, height },
                    first_row_start: 0,
                    last_row_end: usize::MAX,
                })
            }
            SelectionBehavior::Word => {
                let frame = frame?;
                let (ax0, ax1) = word_at(frame, anchor.0, anchor.1)?;
                let (hx0, hx1) = word_at(frame, head.0, head.1)?;
                if anchor.1 == head.1 {
                    let (start, end) = (ax0.min(hx0), ax1.max(hx1));
                    if start == end {
                        return None;
                    }
                    Some(ResolvedSelection {
                        rect: SelectionRect {
                            x: start,
                            y: anchor.1,
                            width: end - start,
                            height: 1,
                        },
                        first_row_start: start,
                        last_row_end: end,
                    })
                } else {
                    let (top, bottom) =
                        if anchor.1 < head.1 { (anchor, head) } else { (head, anchor) };
                    let (top_start, _) = word_at(frame, top.0, top.1)?;
                    let (_, bottom_end) = word_at(frame, bottom.0, bottom.1)?;
                    let width = frame.width.max(1);
                    Some(ResolvedSelection {
                        rect: SelectionRect { x: 0, y: top.1, width, height: bottom.1 - top.1 + 1 },
                        first_row_start: top_start,
                        last_row_end: bottom_end,
                    })
                }
            }
        }
    }

    /// The current selection rect (cell model; drag in flight or
    /// retained).
    #[must_use]
    pub fn rect(&self) -> Option<SelectionRect> {
        if !self.dragged {
            return None;
        }
        let anchor = self.anchor?;
        let head = self.head?;
        if anchor == head {
            return None;
        }
        Some(SelectionRect::new(anchor, head))
    }

    /// Whether a selection is live (dragged or retained).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.dragged || self.retained
    }

    /// Clear the selection (`renderer.clearSelection()`). Does NOT
    /// reset the multi-click history — that lives in the App
    /// (`selection_last_press` / `selection_click_count`; the ref's
    /// renderer keeps its `lastClick` state just as separate), and
    /// `copy` never clears the selection at all (selection.ts:60).
    pub fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragged = false;
        self.retained = false;
        self.retained_selection = None;
        self.retained_anchor = None;
    }
}

/// The selected cells' text (`getSelectedText`): each row's run
/// right-trimmed, rows joined with `\n` — trailing blank rows drop.
#[must_use]
pub fn selected_text(frame: &Frame, rect: SelectionRect) -> String {
    let resolved =
        ResolvedSelection { rect, first_row_start: rect.x, last_row_end: rect.x + rect.width };
    selected_text_resolved(frame, &resolved)
}

/// [`selected_text`] over a fully resolved selection (word/line rows
/// take their endpoint clamps — the first row starts at the anchor
/// word's start, the last ends at the focus word's end / the row's
/// text extent).
#[must_use]
pub fn selected_text_resolved(frame: &Frame, resolved: &ResolvedSelection) -> String {
    let rect = resolved.rect;
    let mut lines: Vec<String> = Vec::new();
    for y in rect.y..rect.y.saturating_add(rect.height).min(frame.cells.len()) {
        let Some(row) = frame.cells.get(y) else { continue };
        let last_row = y + 1 == rect.y + rect.height;
        let first_row = y == rect.y;
        let start = if first_row { resolved.first_row_start } else { rect.x }.max(rect.x);
        // G-601 — every row's slice clamps to the row's TEXT EXTENT
        // (the grid padding beyond it is not buffer content): the
        // ref's `getSelectedText` is the raw char range
        // (`getTextRange`, text-buffer-view.zig:1219-1223 — NO trim),
        // so a boundary-class run's SPACES are content and must
        // survive the copy (the old per-row `trim_end` ate them: a
        // space-run word selection copied EMPTY while the ref copied
        // the spaces and toasted).
        let end = if last_row {
            resolved.last_row_end.min(row_extent(row))
        } else {
            (rect.x + rect.width).min(row_extent(row))
        };
        let mut text = String::new();
        for x in start..end {
            let ch = row.get(x).map_or(' ', |cell| cell.ch);
            // G-601 — a wide grapheme's CONTINUATION cells belong to
            // the preceding grapheme: the lead cell already carries
            // the character, the continuation contributes nothing to
            // the copied payload (the ref's char-range copy emits the
            // wide grapheme exactly once).
            if ch != crate::render::CONTINUATION {
                text.push(ch);
            }
        }
        lines.push(text);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// W6 symptom ⑧ / real-machine ⑧ residue — paint the live selection's highlight over
/// the final frame: opentui's selection is a CHARACTER-offset range
/// over the text renderables (`TextBufferRenderable.onSelectionChanged`
/// → text-buffer-view.zig `setLocalSelectionStyle`: anchor/focus cell
/// coordinates convert through `coordsToCharOffset` and the highlighted
/// cells are exactly those the range's characters occupy — a drag past
/// a line's text end never paints the trailing background blanks, the
/// notepad-like extent real-machine ⑧ observed). The frame-level port clamps
/// each row's highlight to that row's text extent (the last non-blank
/// cell), so the rect's background-blank tail stays unselected.
/// Selected cells render as REVERSE VIDEO — each cell's fg and bg swap
/// (a `Default` side resolves against the terminal's own default
/// pair, exactly like the renderer's unresolved cells). Called from
/// [`crate::app::App::frame`] AFTER every tree layer composited, so
/// the highlight rides above the whole screen (the renderer's own
/// post-grid pass z).
pub fn paint_highlight(frame: &mut Frame, rect: SelectionRect) {
    let resolved =
        ResolvedSelection { rect, first_row_start: rect.x, last_row_end: rect.x + rect.width };
    paint_resolved(frame, &resolved);
}

/// [`paint_highlight`] over a fully resolved selection: word/line
/// rows take their endpoint clamps (the first row's highlight starts
/// at the anchor word's start; the last ends at the focus word's end
/// or the row's text extent).
pub fn paint_resolved(frame: &mut Frame, resolved: &ResolvedSelection) {
    let rect = resolved.rect;
    for y in rect.y..rect.y.saturating_add(rect.height).min(frame.cells.len()) {
        let Some(row) = frame.cells.get_mut(y) else { continue };
        // real-machine ⑧ — the row's text extent: one past the last non-blank
        // cell of the whole row (the char-range model's line end).
        let extent = row.iter().rposition(|cell| cell.ch != ' ').map_or(0, |at| at + 1);
        let first_row = y == rect.y;
        let last_row = y + 1 == rect.y + rect.height;
        let start = if first_row { resolved.first_row_start } else { rect.x }.max(rect.x);
        let last = if last_row {
            resolved.last_row_end.min(extent)
        } else {
            (rect.x + rect.width).min(extent)
        };
        for x in start..last {
            if let Some(cell) = row.get_mut(x) {
                // W7 Minor ② (W6 review): a Default bg is the emitter's
                // TRANSPARENT black; swapped into the fg slot it renders
                // with an edge color diff vs ref's opaque resolution —
                // materialize it as opaque black first (one line, the
                // ref drawText swap's own default-pair resolution).
                if cell.bg == CellColor::Default {
                    cell.bg = CellColor::Rgb(0, 0, 0);
                }
                std::mem::swap(&mut cell.fg, &mut cell.bg);
            }
        }
    }
}

/// `handleSelectionKey` (selection.ts:62-98) — the priority-101
/// intercept's verdict for one stroke over a live selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKeyAction {
    /// Copy the selection (`ctrl+y`, or `ctrl+c` in manual mode) and
    /// consume the stroke.
    CopyAndConsume,
    /// Clear the selection and consume the stroke (`escape` with
    /// text).
    ClearAndConsume,
    /// Clear the selection, let the stroke through (any other key —
    /// selection.ts:96-98 clears then falls through).
    ClearAndPass,
    /// The stroke does not concern the selection.
    Pass,
}

/// Resolve one stroke over a live selection (`handleSelectionKey`):
/// `ctrl+c` (with the Kitty `baseCode` C variants) copies or clears
/// per the copy mode, `escape` clears (consumed when text was held),
/// every other stroke clears and passes through.
#[must_use]
pub fn selection_key_action(spec: &str, copy_on_select: bool) -> SelectionKeyAction {
    match spec {
        "ctrl+c" | "ctrl+C" | "ctrl+c:99" | "ctrl+c:67" => {
            if copy_on_select {
                // The release already copied: the stroke only clears
                // and FALLS THROUGH (selection.ts:76-79's first arm —
                // no preventDefault, so ctrl+c still reaches the app
                // bindings and interrupts).
                SelectionKeyAction::ClearAndPass
            } else {
                // Manual mode: the copy consumed the stroke
                // (selection.ts:80-84's preventDefault).
                SelectionKeyAction::CopyAndConsume
            }
        }
        "ctrl+y" | "ctrl+Y" => SelectionKeyAction::CopyAndConsume,
        "escape" => SelectionKeyAction::ClearAndConsume,
        _ => SelectionKeyAction::ClearAndPass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(rows: &[&str]) -> Frame {
        let width = rows.iter().map(|row| row.chars().count()).max().unwrap_or(0);
        let mut cells = Vec::with_capacity(rows.len());
        for row in rows {
            let mut line: Vec<crate::render::Cell> = row
                .chars()
                .map(|ch| crate::render::Cell { ch, ..crate::render::Cell::default() })
                .collect();
            line.resize(width, crate::render::Cell::default());
            cells.push(line);
        }
        Frame { width, height: rows.len(), cells, clusters: None }
    }

    #[test]
    fn drag_state_machine_resolves_crossed_cells_only() {
        let mut selection = ScreenSelection::default();
        // A bare click (press + release on the same cell) never
        // selects.
        selection.press(5, 2, 1);
        assert_eq!(selection.release(None), None);
        // A crossing drag resolves the normalized rect.
        selection.press(8, 1, 1);
        selection.drag(9, 1);
        selection.drag(5, 3);
        let resolved = selection.release(None).expect("the drag rect");
        assert_eq!(resolved.rect, SelectionRect { x: 5, y: 1, width: 4, height: 3 });
        // The release retained it (manual mode's copy window).
        assert!(selection.is_active());
        assert_eq!(
            selection.resolve(None).map(|r| r.rect),
            Some(SelectionRect { x: 5, y: 1, width: 4, height: 3 })
        );
        selection.clear();
        assert!(!selection.is_active());
    }

    #[test]
    fn selected_text_trims_rows_and_tail() {
        let frame = frame_of(&["let a = 1;", "  let b = 2;  ", ""]);
        let rect = SelectionRect { x: 0, y: 0, width: 13, height: 3 };
        assert_eq!(selected_text(&frame, rect), "let a = 1;\n  let b = 2;");
        // A column slice takes the run's cells (row 1's col 4 is 't').
        let rect = SelectionRect { x: 4, y: 0, width: 1, height: 2 };
        assert_eq!(selected_text(&frame, rect), "a\nt");
    }

    /// W6 symptom ⑧ — the highlight paints reverse video over exactly the
    /// selected rect (opentui's post-grid selection pass).
    #[test]
    fn highlight_swaps_fg_bg_inside_the_rect_only() {
        #![allow(clippy::cast_possible_truncation, clippy::similar_names, clippy::redundant_clone)]
        let mut frame = frame_of(&["abcdef", "ghijkl"]);
        for (row_y, row) in frame.cells.iter_mut().enumerate() {
            for (col_x, cell) in row.iter_mut().enumerate() {
                cell.fg = crate::render::CellColor::Rgb(
                    (200 + col_x).min(255) as u8,
                    10,
                    (10 + row_y).min(255) as u8,
                );
                cell.bg = crate::render::CellColor::Rgb(1, 2, 3);
            }
        }
        let expected_fg_at = |col_x: usize, row_y: usize, inside: bool| {
            if inside {
                crate::render::CellColor::Rgb(1, 2, 3)
            } else {
                crate::render::CellColor::Rgb(
                    (200 + col_x).min(255) as u8,
                    10,
                    (10 + row_y).min(255) as u8,
                )
            }
        };
        paint_highlight(&mut frame, SelectionRect { x: 2, y: 0, width: 2, height: 2 });
        for (row_y, row) in frame.cells.iter().enumerate().take(2) {
            for (col_x, cell) in row.iter().enumerate().take(6) {
                let inside = (2..4).contains(&col_x);
                assert_eq!(
                    cell.fg,
                    expected_fg_at(col_x, row_y, inside),
                    "fg at ({col_x},{row_y})"
                );
                assert_eq!(
                    cell.bg,
                    crate::render::CellColor::Rgb(
                        if inside { (200 + col_x).min(255) as u8 } else { 1 },
                        if inside { 10 } else { 2 },
                        if inside { (10 + row_y).min(255) as u8 } else { 3 },
                    ),
                    "bg at ({col_x},{row_y})"
                );
            }
        }
    }

    /// G-457 — the click-count mapping (`nextClickBehavior`,
    /// renderer.ts:4983-4985): the ref's counter clamps at
    /// `Math.min(last.count + 1, 3)` — the FOURTH press stays on line
    /// (the old port's `count % 3` cycled back to cell, a divergence).
    #[test]
    fn click_count_caps_at_line() {
        assert_eq!(behavior_for_click_count(1), SelectionBehavior::Cell);
        assert_eq!(behavior_for_click_count(2), SelectionBehavior::Word);
        assert_eq!(behavior_for_click_count(3), SelectionBehavior::Line);
        assert_eq!(behavior_for_click_count(4), SelectionBehavior::Line);
        assert_eq!(behavior_for_click_count(9), SelectionBehavior::Line);
    }

    /// ctrl+press over a kept selection extends it (renderer.ts:
    /// 3734-3740): the kept anchor stays, the focus moves to the
    /// pressed cell, and the release re-resolves over the union.
    #[test]
    fn ctrl_press_extends_the_kept_selection() {
        let frame = frame_of(&["let a = 1;", "  let b = 2;", ""]);
        let mut selection = ScreenSelection::default();
        selection.press(2, 0, 1);
        selection.drag(6, 0);
        let resolved = selection.release(Some(&frame)).expect("the drag selection");
        assert_eq!(resolved.rect, SelectionRect { x: 2, y: 0, width: 5, height: 1 });
        // The ctrl press extends to row 1; the release resolves the
        // two-row rect and keeps it (copy never clears,
        // selection.ts:61).
        assert!(selection.extend(8, 1), "the kept selection extends");
        let resolved = selection.release(Some(&frame)).expect("the extended selection");
        assert_eq!(resolved.rect, SelectionRect { x: 2, y: 0, width: 7, height: 2 });
        assert!(selection.is_active(), "copy never clears the selection");
        // A plain press REPLACES it (startSelection's clear,
        // renderer.ts:4967): the extend dies with it.
        selection.press(0, 0, 1);
        assert!(!selection.extend(3, 0), "a press drops the extend anchor");
        assert_eq!(selection.release(None), None, "a bare press resolves nothing");
        // clear() drops everything.
        selection.press(0, 0, 1);
        selection.drag(3, 0);
        assert!(selection.release(Some(&frame)).is_some());
        selection.clear();
        assert!(!selection.extend(3, 0));
    }

    /// G-457 — double-click selects the word: single row, the union
    /// of the anchor word span; a drag to another row unions the
    /// words on both rows (expandSelectionRange's word branch,
    /// text-buffer-view.zig:880-884).
    #[test]
    fn word_selection_expands_endpoints() {
        let frame = frame_of(&["let value_two = 2;", "return value_two;", ""]);
        let mut selection = ScreenSelection::default();
        // Double-click inside `value_two` on row 0.
        selection.press(8, 0, 2);
        let resolved = selection.release(Some(&frame)).expect("the word selection");
        assert_eq!(selected_text_resolved(&frame, &resolved), "value_two");
        // Drag the double-click down to `value_two` on row 1: rows
        // between fully selected, endpoints clamped to the words.
        selection.press(8, 0, 2);
        selection.drag(12, 1);
        let resolved = selection.release(Some(&frame)).expect("the cross-row word selection");
        let text = selected_text_resolved(&frame, &resolved);
        assert_eq!(text, "value_two = 2;\nreturn value_two");
    }

    /// G-457 — triple-click selects the whole line(s).
    #[test]
    fn line_selection_takes_full_rows() {
        let frame = frame_of(&["let a = 1;", "  let b = 2;", ""]);
        let mut selection = ScreenSelection::default();
        selection.press(3, 1, 3);
        let resolved = selection.release(Some(&frame)).expect("the line selection");
        assert_eq!(selected_text_resolved(&frame, &resolved), "  let b = 2;");
        selection.press(3, 0, 3);
        selection.drag(1, 1);
        let resolved = selection.release(Some(&frame)).expect("the two-line selection");
        assert_eq!(selected_text_resolved(&frame, &resolved), "let a = 1;\n  let b = 2;");
    }

    /// G-601 FLIP — a double-click on a BOUNDARY-class cell now
    /// selects that cell's boundary RUN (the ref's `selectWord`:
    /// "space and tab runs are selectable instead of mapping to an
    /// adjacent word", text-buffer-view.zig:60-64). The old test
    /// pinned the port's `None`-on-non-word behavior; the press at
    /// the `;` (col 9, a boundary codepoint) takes the `;` run — the
    /// row's `1` (col 8) is word class, and col 10 is past the
    /// extent.
    #[test]
    fn word_selection_on_a_boundary_cell_takes_the_boundary_run() {
        let frame = frame_of(&["let a = 1;"]);
        let mut selection = ScreenSelection::default();
        selection.press(9, 0, 2);
        let resolved = selection.release(Some(&frame)).expect("the boundary run");
        assert_eq!(selected_text_resolved(&frame, &resolved), ";");
    }

    /// G-601 — the ref's `selectWord` boundary-CLASS rule pins, item
    /// by item against opentui 0.5.14 `text-buffer-view.zig:65-83`'s
    /// `default_word_boundaries` (NO hyphen, slash or dot — its own
    /// doc: "`/` is not a boundary"): the press cell's CLASS decides
    /// the run.
    #[test]
    fn g601_word_boundary_set_pinned_item_by_item() {
        // The nineteen codepoints of default_word_boundaries, in
        // order (text-buffer-view.zig:65-83).
        assert_eq!(
            WORD_BOUNDARIES.to_vec(),
            vec![
                ' ', '\t', '\'', '"', '│', '`', '|', ':', ';', ',', '(', ')', '[', ']', '{', '}',
                '<', '>', '$'
            ]
        );
        // Everything else is word (non-boundary) class — including
        // the hyphen, the slash, the dot and every letter/digit/CJK.
        for ch in ['a', 'Z', '0', '_', '-', '/', '.', '#', '一', 'é', '你'] {
            assert!(!is_word_boundary(ch), "{ch:?} must not be a boundary");
        }
    }

    /// G-601 — a hyphenated identifier / path / host-path selects
    /// WHOLE (no `-`, `/`, `.` boundary); a scheme URL splits at the
    /// `:` (the ref's own boundary — both ends identical).
    #[test]
    fn g601_hyphenated_path_and_url_select_whole() {
        let select = |row: &str, x: usize| -> String {
            let frame = frame_of(&[row]);
            let mut selection = ScreenSelection::default();
            selection.press(x, 0, 2);
            let resolved = selection.release(Some(&frame)).expect("the word selection");
            selected_text_resolved(&frame, &resolved)
        };
        // The stw11-wordselect anchor row: the press inside REALCHAIN
        // takes the WHOLE hyphenated token (19 cells, the ref's b×19).
        assert_eq!(select("     REALCHAIN-REPLAY-OK", 8), "REALCHAIN-REPLAY-OK");
        // A path and a host-path select whole.
        assert_eq!(
            select("/tmp/opencode/t9w1-geom160/project", 10),
            "/tmp/opencode/t9w1-geom160/project"
        );
        assert_eq!(select("example.com/a.b", 4), "example.com/a.b");
        // The scheme `:` IS a boundary: the press on the scheme takes
        // the scheme; the press on the host takes `//host/path`.
        assert_eq!(select("https://example.com/a.b", 2), "https");
        assert_eq!(select("https://example.com/a.b", 9), "//example.com/a.b");
    }

    /// G-601 — a boundary-class press selects the contiguous run of
    /// boundary-class characters in its own right ("space and tab
    /// runs are selectable instead of mapping to an adjacent word" —
    /// spaces, punctuation, mixed). The SPAN is asserted as the rect
    /// (the extracted text trims each row's tail, so an all-space
    /// run's text extracts empty — the span is the face).
    #[test]
    fn g601_boundary_runs_select_in_their_own_right() {
        let run = |row: &str, x: usize| -> Option<SelectionRect> {
            let frame = frame_of(&[row]);
            let mut selection = ScreenSelection::default();
            selection.press(x, 0, 2);
            selection.release(Some(&frame)).map(|resolved| resolved.rect)
        };
        // A punctuation run with its flanking spaces (press mid-run):
        // cols 1..12 are all boundary class.
        assert_eq!(
            run("a ;;;,,,::: b", 4),
            Some(SelectionRect { x: 1, y: 0, width: 11, height: 1 })
        );
        // A space run inside the text (cols 2..5).
        assert_eq!(run("aa   bb", 4), Some(SelectionRect { x: 2, y: 0, width: 3, height: 1 }));
        // A single space between words selects the space.
        assert_eq!(run("let a = 1;", 3), Some(SelectionRect { x: 3, y: 0, width: 1, height: 1 }));
        // The boundary run stops at the extent (trailing blanks are
        // the row's padding, not text): "a ;;  " — the run is
        // cols 1..4 (the flanking space + ";;").
        assert_eq!(run("a ;;  ", 3), Some(SelectionRect { x: 1, y: 0, width: 3, height: 1 }));
        // The extracted text of a boundary run — G-601: the ref's
        // copy is the raw char range (no trim), so the run's trailing
        // space is content and survives.
        let frame = frame_of(&["a ;;;,,,::: b"]);
        let mut selection = ScreenSelection::default();
        selection.press(4, 0, 2);
        let resolved = selection.release(Some(&frame)).expect("the boundary run");
        assert_eq!(selected_text_resolved(&frame, &resolved), " ;;;,,,::: ");
    }

    /// G-601 — a press past the row's text extent selects nothing
    /// (the ref's newline / end-of-buffer null).
    #[test]
    fn g601_press_past_the_extent_selects_nothing() {
        let frame = frame_of(&["hi  "]);
        let mut selection = ScreenSelection::default();
        selection.press(3, 0, 2);
        assert_eq!(selection.release(Some(&frame)), None, "past the extent");
    }

    /// G-601 — non-ASCII letters are word class; a CJK + ASCII mix
    /// selects the whole mixed run (selection does not split on the
    /// CJK/ASCII transition — text-buffer-view.zig:60-64).
    #[test]
    fn g601_non_ascii_and_cjk_mixed_runs_select_whole() {
        let select = |row: &str, x: usize| -> String {
            let frame = frame_of(&[row]);
            let mut selection = ScreenSelection::default();
            selection.press(x, 0, 2);
            let resolved = selection.release(Some(&frame)).expect("the word selection");
            selected_text_resolved(&frame, &resolved)
        };
        assert_eq!(select("café über", 2), "café");
        assert_eq!(select("word汉字mix", 3), "word汉字mix");
        assert_eq!(select("word汉字mix", 6), "word汉字mix");
    }

    /// G-601 — a wide grapheme's CONTINUATION cells belong to the
    /// preceding grapheme: the press on a continuation cell selects
    /// through the owning grapheme, and a run walking right extends
    /// through a continuation into the grapheme it completes.
    #[test]
    fn g601_wide_grapheme_continuation_cells_belong_to_the_owner() {
        let mut row: Vec<crate::render::Cell> = "AB"
            .chars()
            .map(|ch| crate::render::Cell { ch, ..crate::render::Cell::default() })
            .collect();
        row.push(crate::render::Cell { ch: '你', ..crate::render::Cell::default() });
        row.push(crate::render::Cell {
            ch: crate::render::CONTINUATION,
            ..crate::render::Cell::default()
        });
        row.push(crate::render::Cell { ch: 'C', ..crate::render::Cell::default() });
        let frame = Frame { cells: vec![row], width: 5, height: 1, clusters: None };
        // The press ON the continuation cell: the owning grapheme's
        // class (non-boundary) — the whole mixed run.
        let mut selection = ScreenSelection::default();
        selection.press(3, 0, 2);
        let resolved = selection.release(Some(&frame)).expect("the continuation press");
        assert_eq!(selected_text_resolved(&frame, &resolved), "AB你C");
        // The press right of the wide grapheme walks back through the
        // continuation cell into the owning grapheme.
        let mut selection = ScreenSelection::default();
        selection.press(4, 0, 2);
        let resolved = selection.release(Some(&frame)).expect("the right-of press");
        assert_eq!(selected_text_resolved(&frame, &resolved), "AB你C");
    }

    #[test]
    fn key_actions_follow_the_copy_mode() {
        // Copy-on-select: ctrl+c clears AND falls through (the
        // release already copied; selection.ts:76-79 returns without
        // preventDefault so the interrupt still fires).
        assert_eq!(selection_key_action("ctrl+c", true), SelectionKeyAction::ClearAndPass);
        // Manual: ctrl+c COPIES.
        assert_eq!(selection_key_action("ctrl+c", false), SelectionKeyAction::CopyAndConsume);
        // ctrl+y (the console's copy-selection binding) always copies.
        assert_eq!(selection_key_action("ctrl+y", true), SelectionKeyAction::CopyAndConsume);
        // Escape clears; other keys clear and pass.
        assert_eq!(selection_key_action("escape", true), SelectionKeyAction::ClearAndConsume);
        assert_eq!(selection_key_action("a", true), SelectionKeyAction::ClearAndPass);
        assert_eq!(selection_key_action("return", true), SelectionKeyAction::ClearAndPass);
    }
}
