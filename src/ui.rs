//! Rendering. The screen shows raw source lines with a gutter; structure is
//! expressed purely through highlighting, so there is no rendered->source
//! mapping to get wrong.
//!
//! Columns are byte offsets from comrak, so every cut must land on a character
//! boundary: slicing a multi-byte character in half panics.

use ratatui::buffer::CellWidth as _;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation as _;

use crate::app::{Anchor, App, Mode, Overlay};
use crate::wrap::{cells_claimed, cells_drawn, row_end, row_start, wrap, Piece, Row};

pub fn draw(f: &mut Frame, app: &mut App, scroll: &mut Anchor) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "clamp(1, 8) + 2 is 3..=10, which fits u16. `expect` rather than \
                  `allow` so the build breaks if this stops being the only lossy \
                  cast in the crate."
    )]
    let input_h = if matches!(app.mode, Mode::Input(_)) {
        (app.editor.rows().len().clamp(1, 8) + 2) as u16
    } else {
        0
    };
    let annotations_h = annotations_height(app.annotations.len(), f.area().height);
    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(input_h),
        Constraint::Length(annotations_h),
        Constraint::Length(1),
    ])
    .split(f.area());

    draw_source(f, chunks[0], app, scroll);
    if matches!(app.mode, Mode::Input(_)) {
        draw_input(f, chunks[1], app);
    }
    if annotations_h > 0 {
        draw_annotations(f, chunks[2], app);
    }
    draw_footer(f, chunks[3], app);
    if let Overlay::Peek { .. } = app.overlay {
        draw_peek(f, chunks[0], app);
    }
    let area = f.area();
    crate::help::draw(f, area, app);
}

const ANNOTATIONS_MIN_SCREEN: u16 = 12;

/// Rows the annotations pane takes, borders included. Four content rows at most;
/// `annotation_window` scrolls the rest. Below `ANNOTATIONS_MIN_SCREEN` the list is
/// dropped before the source is cut.
fn annotations_height(n: usize, screen_h: u16) -> u16 {
    if screen_h < ANNOTATIONS_MIN_SCREEN {
        return 0;
    }
    u16::try_from(n.clamp(1, 4)).unwrap_or(4) + 2
}

fn syntax_style(tag: &str) -> Style {
    let s = Style::default();
    match tag {
        "heading" => s.fg(Color::Cyan).add_modifier(Modifier::BOLD),
        "heading-marker" => s.fg(Color::Blue).add_modifier(Modifier::DIM),
        "list-marker" => s.fg(Color::Blue),
        "code" => s.fg(Color::Indexed(108)),
        "code-span" => s.fg(Color::Indexed(180)),
        "diff-add" => s.fg(Color::Green),
        "diff-del" => s.fg(Color::Red),
        "diff-hunk" => s.fg(Color::Cyan).add_modifier(Modifier::DIM),
        "diff-meta" => s.add_modifier(Modifier::BOLD),
        "link" => s.fg(Color::Blue).add_modifier(Modifier::UNDERLINED),
        "image" => s.fg(Color::Magenta),
        "strong" => s.add_modifier(Modifier::BOLD),
        "emph" => s.add_modifier(Modifier::ITALIC),
        "strike" => s.add_modifier(Modifier::CROSSED_OUT),
        "html" => s.fg(Color::DarkGray),
        "hr" => s.fg(Color::DarkGray),
        "front-matter" => s.fg(Color::DarkGray).add_modifier(Modifier::DIM),
        "quote" => s.fg(Color::Indexed(245)).add_modifier(Modifier::ITALIC),
        "table" => s.fg(Color::DarkGray),
        "cell" => s.fg(Color::Reset),
        _ => s,
    }
}

/// Cut `text` into styled segments. Later marks win. A cut off a character boundary
/// is dropped rather than split, so a mark ending mid-character widens its neighbour.
fn segments(text: &str, marks: &[(usize, usize, Style)], base: Style) -> Vec<Span<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut bounds = vec![0usize, text.len()];
    for (a, b, _) in marks {
        bounds.push(*a);
        bounds.push(*b);
    }
    bounds.retain(|&b| b <= text.len() && text.is_char_boundary(b));
    bounds.sort_unstable();
    bounds.dedup();

    let mut out = Vec::new();
    for w in bounds.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b {
            continue;
        }
        let style = marks
            .iter()
            .rev()
            .find(|(ma, mb, _)| *ma <= a && b <= *mb)
            .map_or(base, |(_, _, s)| *s);
        out.push(Span::styled(text[a..b].to_string(), style));
    }
    out
}

const LINENO_MIN: usize = 4;
/// Cells beside the line number: the annotation dot and the selection bar.
const GUTTER_MARKS: usize = 2;

/// Cells the terminal draws `row` in. Not `Line::width()`: that measures in `cells_claimed`, which disagrees with ratatui on halfwidth katakana dakuten. Summed per span, so a mark splitting a cluster does not change the number.
fn row_cells_drawn(row: &Line) -> usize {
    row.spans.iter().map(|s| cells_drawn(&s.content)).sum()
}

/// Byte index of the cursor within `text`, floored onto a character boundary. `App::snap` normally guarantees this; tests set `cursor` directly, and slicing mid-character panics.
fn cursor_byte(app: &App, text: &str) -> usize {
    let mut i = app.cursor.col.saturating_sub(1).min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The style of the byte at `byte`, by the same later-wins rule `segments` uses. Alignment padding is in no file, so it borrows the style of the byte it was inserted after; otherwise a selected cell stitches at every column.
fn style_at(marks: &[(usize, usize, Style)], byte: usize) -> Style {
    marks
        .iter()
        .rev()
        .find(|&&(a, b, _)| byte >= a && byte < b)
        .map_or_else(Style::default, |&(_, _, st)| st)
}

/// The nearest rendered byte at or before `b`, falling forward when none precedes it. Not total: a blank line draws no byte, so the `spans.is_empty() && on_cursor_line` fallback in `draw_source` is the only thing showing its cursor.
fn snap_to_rendered(rows: &[Row], text: &str, b: usize) -> usize {
    let srcs = || {
        rows.iter().flat_map(|r| r.iter()).filter_map(|p| match *p {
            Piece::Src(s, e) => Some((s, e)),
            Piece::Pad { .. } => None,
        })
    };
    if srcs().any(|(s, e)| s <= b && b < e) {
        return b;
    }
    if let Some(end) = srcs().filter(|&(_, e)| e <= b).map(|(_, e)| e).max() {
        // `end` is one past the last rendered byte; step back onto its character so the cursor shows on the last thing drawn.
        let mut i = end.saturating_sub(1);
        while i > 0 && !text.is_char_boundary(i) {
            i -= 1;
        }
        return i;
    }
    srcs()
        .filter(|&(s, _)| s > b)
        .map(|(s, _)| s)
        .min()
        .unwrap_or(b)
}

fn placeholder_style() -> Style {
    Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::REVERSED)
}

fn line_marks(
    app: &App,
    lineno: usize,
    text: &str,
    rows: &[Row],
    sel_style: Style,
    cur_style: Style,
) -> Vec<(usize, usize, Style)> {
    let mut marks: Vec<(usize, usize, Style)> = app
        .doc()
        .marks
        .get(lineno - 1)
        .map(|row| {
            row.iter()
                .map(|(a, b, tag)| (*a, *b, syntax_style(tag)))
                .collect()
        })
        .unwrap_or_default();

    // Drawn as a tile, not a character, so it cannot pass for file text.
    let raw = app.line_text(lineno);
    marks.extend(
        raw.char_indices()
            .filter(|&(_, c)| c != '\t' && crate::wrap::placeholder(c).is_some())
            .map(|(i, c)| (i, i + c.len_utf8(), placeholder_style())),
    );
    if let Some((a, b)) = app.selected_bytes_on(lineno) {
        marks.push((a, b, sel_style));
    }
    if lineno == app.cursor.line {
        let c0 = snap_to_rendered(rows, text, cursor_byte(app, text));
        // One grapheme, not one char: a mark ending inside a cluster (`✔` + VS16) would split
        // it, and the glyph would draw one cell narrow.
        let c1 = text[c0..]
            .graphemes(true)
            .next()
            .map_or(text.len(), |g| c0 + g.len());
        if c1 > c0 {
            marks.push((c0, c1, cur_style));
        }
    }
    marks
}

fn draw_source(f: &mut Frame, area: Rect, app: &mut App, scroll: &mut Anchor) {
    let viewport = area.height.saturating_sub(2) as usize;
    app.geometry.viewport = viewport;

    let current = app.current_block();
    let sel_style = Style::default().bg(Color::Indexed(238)).fg(Color::White);
    let cur_style = Style::default()
        .bg(Color::Yellow)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(source_title(app, area.width));
    let inner = block.inner(area);

    // Its own column, so nothing that happens to the body can push the gutter off screen.
    let lineno_w = app.doc().lines.len().to_string().len().max(LINENO_MIN);
    let gutter_w = u16::try_from(lineno_w + GUTTER_MARKS)
        .unwrap_or(6)
        .min(inner.width.saturating_sub(1));
    let cols = Layout::horizontal([Constraint::Length(gutter_w), Constraint::Min(0)]).split(inner);
    let (gutter_area, body_area) = (cols[0], cols[1]);
    let body_w = usize::from(body_area.width);

    // Published before anything reads row space: row wrapping and the anchor and cursor paging are computed against this width.
    app.geometry.body_width = std::num::NonZeroUsize::new(body_w);
    keep_cursor_visible(app, scroll, viewport);

    // Must follow the two calls above: the readout reports the anchor and width they settle.
    f.render_widget(
        scroll_readout(app, *scroll, viewport, area.width, block),
        area,
    );

    let mut gutter: Vec<Line> = Vec::with_capacity(viewport);
    let mut body: Vec<Line> = Vec::with_capacity(viewport);
    // Always empty while wrapping: nothing runs past the edge.
    let mut overflow: Vec<(usize, Style)> = Vec::new();

    let mut lineno = scroll.line;
    let mut idx = 0usize;
    while idx < viewport && lineno <= app.doc().lines.len() {
        // One space per tab: ratatui drops control characters, and a tab stop would shift later columns. Other control characters get a placeholder of the same byte length (`wrap::placeholder`).
        let text = app.display_line(lineno);
        let on_cursor_line = lineno == app.cursor.line;
        let in_current = current.is_some_and(|c| app.doc().blocks[c].contains_line(lineno));
        let selected_here = app.line_selected(lineno);
        let n = app.annotations_on(lineno);
        let open_question = app.open_question_on(lineno);
        let open_step = app.open_step_on(lineno);
        let (glyph, glyph_colour) =
            gutter_kind(n > 0, open_question, open_step).map_or((" ", Color::Cyan), mark_glyph);
        let (rows, indent) = app.line_rows(lineno);
        let marks = line_marks(app, lineno, &text, &rows, sel_style, cur_style);
        let pad = " ".repeat(indent);
        let first_row = if lineno == scroll.line { scroll.row } else { 0 };

        for (k, pieces) in rows.iter().enumerate().skip(first_row) {
            if idx == viewport {
                break;
            }
            // The number and dot go on the first row only, or they read as separate lines. The selection bar marks every row.
            let head = k == 0;
            gutter.push(Line::from(vec![
                Span::styled(
                    if head {
                        format!("{lineno:>lineno_w$}")
                    } else {
                        " ".repeat(lineno_w)
                    },
                    Style::default().fg(if on_cursor_line {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    }),
                ),
                // Not trailing the text: a truncated line would hide the dot.
                // One cell, three exclusive states: a step yields to a question on its line, and both are false on an annotated line. Single-width glyphs, as the two-cell gutter needs.
                Span::styled(
                    if head { glyph } else { " " },
                    Style::default()
                        .fg(glyph_colour)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if in_current || selected_here {
                        "▍"
                    } else {
                        " "
                    },
                    Style::default().fg(if selected_here {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    }),
                ),
            ]));

            let mut spans = if k == 0 || pad.is_empty() {
                Vec::new()
            } else {
                vec![Span::raw(pad.clone())]
            };
            // Padding is the only thing not in the file. It sits between bytes, so source
            // pieces stay byte windows and marks rebase by clipping.
            for piece in pieces {
                match *piece {
                    Piece::Src(s, e) => {
                        // Marks are byte ranges into the whole line: clip to the piece's window, then shift into it. The partition property makes this exact.
                        let row_marks: Vec<(usize, usize, Style)> = marks
                            .iter()
                            .filter(|&&(a, b, _)| b > s && a < e)
                            .map(|&(a, b, st)| (a.max(s) - s, b.min(e) - s, st))
                            .collect();
                        spans.extend(segments(&text[s..e], &row_marks, Style::default()));
                    }
                    Piece::Pad { n, fill, anchor } => spans.push(Span::styled(
                        fill.to_string().repeat(n),
                        style_at(&marks, anchor),
                    )),
                }
            }
            if spans.is_empty() && on_cursor_line {
                spans.push(Span::styled(" ", cur_style));
            }
            let row = Line::from(spans);
            if row_cells_drawn(&row) > body_w {
                // Off the edge the cursor cell is gone, so the marker takes the cursor's colour. "Past the edge" means the cluster ends past it: ratatui drops a cluster that does not fit whole.
                let hidden = on_cursor_line && {
                    let (s, e) = (row_start(pieces), row_end(pieces));
                    let c0 = cursor_byte(app, &text);
                    let c1 = text[c0..]
                        .graphemes(true)
                        .next()
                        .map_or(c0, |g| c0 + g.len());
                    let lead = if k == 0 { 0 } else { indent };
                    (s..e).contains(&c0) && lead + cells_drawn(&text[s..c1]) > body_w
                };
                let dim = Style::default().fg(Color::DarkGray);
                overflow.push((idx, if hidden { cur_style } else { dim }));
            }
            body.push(row);
            idx += 1;
        }
        lineno += 1;
    }

    f.render_widget(Paragraph::new(gutter), gutter_area);
    f.render_widget(Paragraph::new(body), body_area);

    // Drawn last: it replaces the character the truncated line left in the last cell. Not under the peek overlay, where a bare `›` would read as a line.
    if body_w > 0 && !matches!(app.overlay, Overlay::Peek { .. }) {
        let x = body_area.right() - 1;
        for (idx, style) in overflow {
            let Ok(dy) = u16::try_from(idx) else { continue };
            let y = body_area.y + dy;
            if y < body_area.bottom() {
                let buf = f.buffer_mut();
                // A double-width grapheme over the last two columns leaves a wide cell at x-1 with its continuation at x. A marker written into x alone is skipped by `Buffer::diff`, so blank the lead cell instead. Measure with `Cell::cell_width`: `cells_claimed` disagrees on halfwidth katakana dakuten.
                // The cost: the replaced character no longer fits, and the line still says it continues.
                if x > body_area.x && buf[(x - 1, y)].cell_width() > 1 {
                    buf[(x - 1, y)].set_symbol(" ");
                }
                buf[(x, y)].set_symbol("›").set_style(style);
            }
        }
    }

    draw_scrollbar(f, area, app, *scroll);
}

/// The viewport's position, on the bottom border when the document overflows. Labelled `rows`: with wrapping, line and row counts differ.
fn scroll_readout<'a>(
    app: &mut App,
    scroll: Anchor,
    viewport: usize,
    width: u16,
    block: Block<'a>,
) -> Block<'a> {
    let total = app.total_rows();
    if viewport == 0 || total <= viewport {
        return block;
    }
    let first = app.row_of(scroll) + 1;
    let text = format!(
        " rows {first}-{}/{total} ",
        (first + viewport - 1).min(total)
    );
    if cells_claimed(&text) > usize::from(width).saturating_sub(2) {
        return block;
    }
    block.title_bottom(Line::styled(text, Style::default().fg(Color::DarkGray)).right_aligned())
}

/// Which cell of a `h`-cell track row `row` falls in. The one mapping the thumb and anything else on the track go through, so they cannot disagree. Rounds down: cell `c` holds rows `[c * total / h, (c + 1) * total / h)`.
///
/// The last row maps to the last cell, but not conversely: a cell spans many rows, so a thumb at the bottom also covers the screenful before the end. The readout beside the bar tells them apart.
fn track_cell(row: usize, total: usize, h: usize) -> usize {
    debug_assert!(h > 0 && total > 0, "empty track or empty document");
    row.saturating_mul(h)
        .checked_div(total)
        .unwrap_or(0)
        .min(h.saturating_sub(1))
}

/// The source pane's right border, doubling as a scrollbar.
///
/// **Rows, not lines**: a line-measured bar stays still while scrolling through one tall wrapped line. See `RowIndex`.
fn draw_scrollbar(f: &mut Frame, area: Rect, app: &mut App, scroll: Anchor) {
    let h = usize::from(area.height.saturating_sub(2));
    if h == 0 || area.width == 0 {
        return;
    }
    let total = app.total_rows();
    if total <= h {
        return;
    }
    // The last row on screen, not one past it: `track_cell` maps the rows it is
    // given, and `top + h` is a row the pane does not show.
    let top = app.row_of(scroll);
    let first = track_cell(top, total, h);
    let last = track_cell((top + h - 1).min(total - 1), total, h);

    let marks = track_marks(app, total, h);
    let x = area.right() - 1;
    let thumb = Style::default().fg(Color::DarkGray);
    let buf = f.buffer_mut();
    for (cell, mark) in marks.iter().enumerate() {
        // The glyph says what is there, the background whether it is on screen: painting the
        // mark over the thumb loses the position, and the thumb over the mark loses the mark.
        let in_thumb = (first..=last).contains(&cell);
        let (symbol, style) = match *mark {
            Some(kind) => {
                let (symbol, colour) = mark_glyph(kind);
                (symbol, Style::default().fg(colour))
            }
            None if in_thumb => ("█", thumb),
            None => continue,
        };
        let style = if in_thumb && mark.is_some() {
            style.bg(Color::Indexed(238))
        } else {
            style
        };
        let Ok(dy) = u16::try_from(cell) else {
            continue;
        };
        buf[(x, area.y + 1 + dy)]
            .set_symbol(symbol)
            .set_style(style.add_modifier(Modifier::BOLD));
    }
}

/// Defaulted rather than matched exhaustively: an unknown kind draws as a dot, not a blank.
fn mark_glyph(kind: &str) -> (&'static str, Color) {
    match kind {
        "question" => ("?", Color::Cyan),
        "step" => ("▸", Color::Green),
        _ => ("●", Color::Magenta),
    }
}

const fn gutter_kind(annotated: bool, question: bool, step: bool) -> Option<&'static str> {
    if annotated {
        Some("annotation")
    } else if question {
        Some("question")
    } else if step {
        Some("step")
    } else {
        None
    }
}

/// How loudly a mark kind argues for a track cell it has to share. Outstanding
/// work outranks finished work; between the two outstanding kinds, the question
/// is one the document asked and the step is one it merely offered.
fn rank(kind: &str) -> u8 {
    match kind {
        "question" => 3,
        "step" => 2,
        _ => 1,
    }
}

/// Marks per track cell. A cell covers many rows, so marks collide and outstanding work wins (see `rank`). Unlike the gutter, which decodes one line's state, this picks between several lines' marks.
fn track_marks(app: &mut App, total: usize, h: usize) -> Vec<Option<&'static str>> {
    let mut out = vec![None; h];
    for (pos, kind) in app.mark_positions() {
        let cell = track_cell(
            app.row_of(Anchor {
                line: pos.line,
                row: 0,
            }),
            total,
            h,
        );
        if out[cell].is_none_or(|held| rank(kind) > rank(held)) {
            out[cell] = Some(kind);
        }
    }
    out
}

/// The path goes last and is shortened to fit: a cut path is still recognisable, a lost
/// selection readout is not.
fn source_title(app: &App, width: u16) -> String {
    let sel = match app.selection() {
        Some(s) if s.start.line == s.end.line => format!(
            "{} L{}:{}-{}",
            app.selection_kind(),
            s.start.line,
            s.start.col,
            s.end.col
        ),
        Some(s) => format!("{} L{}-{}", app.selection_kind(), s.start.line, s.end.line),
        None => "—".into(),
    };
    // The cursor column is on screen even when the cursor itself is not.
    let rest = format!(
        " [{}] · L{}:{} · {} · {} · {} · ",
        sel,
        app.cursor.line,
        app.cursor.col,
        counted(app.doc().lines.len(), "line"),
        counted(app.doc().blocks.len(), "unit"),
        counted(app.annotations.len(), "annotation"),
    );
    // Two of the three are the border corners, the third is the pad space that
    // `format!` appends below.
    let budget = usize::from(width).saturating_sub(cells_claimed(&rest) + 3);
    format!("{rest}{} ", shorten_path(&app.display_name(), budget))
}

fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// Keep the tail of an over-long path: the file name identifies it. `max` is in terminal cells, not chars, which under-counts wide ones. The cut walks grapheme clusters, so no combining mark is stranded.
fn shorten_path(path: &str, max: usize) -> String {
    if cells_claimed(path) <= max {
        return path.to_string();
    }
    // At `max == 0` an ellipsis would cost one cell more than the slot holds.
    if max == 0 {
        return String::new();
    }
    let budget = max - 1;
    // Longest suffix that fits, measured as a string at every candidate cut.
    // `cells_claimed` never shrinks as the suffix grows, so the first cut that does not
    // fit ends the search.
    let start = path
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .rev()
        .take_while(|&i| cells_claimed(&path[i..]) <= budget)
        .last()
        .unwrap_or(path.len());
    format!("…{}", &path[start..])
}

/// Scroll so the cursor's *row* is on screen. O(viewport): the anchor is walked, never indexed.
fn keep_cursor_visible(app: &App, scroll: &mut Anchor, viewport: usize) {
    if viewport == 0 {
        return;
    }
    // The anchor was made at last frame's width. Clamp its row to the line's current row count,
    // or the walk below never meets the cursor.
    scroll.row = scroll.row.min(app.row_count(scroll.line) - 1);
    let cur = Anchor {
        line: app.cursor.line,
        row: app.cursor_row(),
    };

    if (cur.line, cur.row) < (scroll.line, scroll.row) {
        *scroll = cur;
    } else if cur.line >= scroll.line + viewport {
        // Far below. Counting rows down from the old anchor could be a million
        // of them after `G`; walking back up from the cursor is bounded.
        *scroll = app.walk_rows(cur, viewport - 1, false);
    } else {
        // Counted only up to viewport rows, so a tall line between the two is not walked.
        let mut n = 0usize;
        let mut a = *scroll;
        while a != cur && n <= viewport {
            match app.step_row(a, true) {
                Some(next) => a = next,
                None => break,
            }
            n += 1;
        }
        if n >= viewport {
            *scroll = app.walk_rows(cur, viewport - 1, false);
        }
    }

    let end = app.line_count();
    let last = Anchor {
        line: end,
        row: app.row_count(end) - 1,
    };
    let max_top = app.walk_rows(last, viewport - 1, false);
    if (scroll.line, scroll.row) > (max_top.line, max_top.row) {
        *scroll = max_top;
    }
}

/// Continuation rows indent by the same two cells.
const PROMPT: &str = "> ";

/// The horizontal scroll that keeps the caret grapheme wholly on screen. Two ratatui
/// behaviours shape it: a grapheme that does not fit whole is dropped, not clipped, so the
/// caret's right cell must be inside the pane; and `trim_offset` rounds a scroll inside a
/// wide grapheme down, so the scroll is rounded up to a reachable stop. Widths are
/// `str::cell_width`, which is what ratatui lays out with, not `wrap::cells_claimed`.
fn caret_hscroll(prompt: &str, before: &str, caret: &str, inner_w: u16) -> u16 {
    // Each cumulative grapheme width is an offset `trim_offset` can land on
    // exactly, and nothing between two of them is.
    let mut x = 0u16;
    let stops: Vec<u16> = std::iter::once(0)
        .chain(
            prompt
                .graphemes(true)
                .chain(before.graphemes(true))
                .map(|g| {
                    x = x.saturating_add(g.cell_width());
                    x
                }),
        )
        .collect();
    // `x` is now the caret's left cell, and the caret claims `caret_w` from it.
    // An empty `caret` is the end-of-line space, one cell like any other.
    let caret_w = caret.cell_width().max(1);
    let need = x.saturating_add(caret_w).saturating_sub(inner_w);
    // `x` is itself a stop, so this only fails when the caret is wider than the
    // whole pane — where scrolling it flush left is the best there is.
    stops.into_iter().find(|&s| s >= need).unwrap_or(x)
}

fn draw_input(f: &mut Frame, area: Rect, app: &App) {
    let title = format!(
        " {} — Enter saves · C-j newline · Esc cancels ",
        app.input_subject()
    );

    let caret = Style::default().bg(Color::Yellow).fg(Color::Black);
    let (crow, ccol) = app.editor.row_col();

    // `Editor::rows` splits on `\n` only, so an unbroken comment is one row however long. It scrolls rather than wraps: the box height comes from `rows().len()`, so a wrapped line would be clipped again.
    let inner_w = area.width.saturating_sub(2);
    let all_rows = app.editor.rows();
    let cur = all_rows.get(crow).copied().unwrap_or("");
    let ccol = ccol.min(cur.len());
    let hscroll = caret_hscroll(
        PROMPT,
        &cur[..ccol],
        cur[ccol..].graphemes(true).next().unwrap_or(""),
        inner_w,
    );

    // Rows can be lost to the eight-row cap or to `Layout` squeezing the box; `area.height`
    // is the number that knows which, and the row that goes missing is the one being typed on.
    let inner_h = area.height.saturating_sub(2);
    let vscroll = u16::try_from(crow.saturating_sub(usize::from(inner_h.saturating_sub(1))))
        .unwrap_or(u16::MAX);

    let rows: Vec<Line> = app
        .editor
        .rows()
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let prompt = Span::styled(
                if i == 0 { PROMPT } else { "  " },
                Style::default().fg(Color::Yellow),
            );
            let mut spans = vec![prompt];
            if i == crow {
                // Draw the caret as a cell so it is visible on any terminal, including one past the end of the line.
                // Style one grapheme cluster, not one char: a char stops inside a ZWJ sequence or a base + combining mark, so the glyph is half styled and one cluster becomes two spans.
                let c1 = text[ccol..]
                    .graphemes(true)
                    .next()
                    .map_or(text.len(), |g| ccol + g.len());
                spans.extend(segments(
                    text,
                    &[(ccol, c1.max(ccol), caret)],
                    Style::default(),
                ));
                if ccol >= text.len() {
                    spans.push(Span::styled(" ", caret));
                }
            } else {
                spans.push(Span::raw((*text).to_string()));
            }
            Line::from(spans)
        })
        .collect();

    f.render_widget(
        Paragraph::new(rows).scroll((vscroll, hscroll)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        area,
    );
}

fn inset(area: Rect, dx: u16, dy: u16) -> Rect {
    let w = area.width.saturating_sub(dx * 2).max(1).min(area.width);
    let h = area.height.saturating_sub(dy * 2).max(1).min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// The selection, wrapped, over the source view. Read-only: moves neither the cursor nor
/// the one-line-per-row mapping.
fn draw_peek(f: &mut Frame, area: Rect, app: &mut App) {
    let popup = inset(area, 2, 1);
    let text = crate::wrap::visible(&app.peek_text());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(popup);

    let rows = wrap(&text, usize::from(inner.width));
    app.geometry.peek_rows = rows.len();
    let Overlay::Peek { scroll } = app.overlay else {
        return;
    };
    let top = scroll.min(rows.len().saturating_sub(1));
    let height = usize::from(inner.height);
    let shown: Vec<Line> = rows
        .iter()
        .skip(top)
        .take(height)
        .map(|r| Line::raw(r.clone()))
        .collect();

    let more = if rows.len() > height {
        format!(
            " {}-{}/{}",
            top + 1,
            (top + height).min(rows.len()),
            rows.len()
        )
    } else {
        String::new()
    };
    let title = format!(
        " peek: {}{} — j/k scroll · z closes ",
        app.selection_kind(),
        more
    );

    f.render_widget(Clear, popup);
    f.render_widget(Paragraph::new(shown).block(block.title(title)), popup);
}

fn annotation_here(app: &App, i: usize) -> bool {
    app.annotations
        .get(i)
        .is_some_and(|a| a.covers_line(app.cursor.line))
}

/// The window of entries shown: the one the `▸` marker is on, or the last one when the cursor
/// is unannotated. The window ends on that entry. It keeps no scroll position of its own, so it
/// cannot drift from the list `x` edits.
fn annotation_window(app: &App, h: usize) -> (usize, usize) {
    if h == 0 || app.annotations.is_empty() {
        return (0, 0);
    }
    let focus = (0..app.annotations.len())
        .find(|&i| annotation_here(app, i))
        .unwrap_or(app.annotations.len() - 1);
    let top = (focus + 1).saturating_sub(h);
    (top, (top + h).min(app.annotations.len()))
}

fn draw_annotations(f: &mut Frame, area: Rect, app: &App) {
    let (top, end) = annotation_window(app, usize::from(area.height.saturating_sub(2)));
    let rows: Vec<Line> = if app.annotations.is_empty() {
        vec![Line::from(Span::styled(
            "  no annotations yet — v/V select, +/- widen or narrow, Enter comment",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.annotations[top..end]
            .iter()
            .enumerate()
            .map(|(row, a)| {
                // The number is the entry's place in the whole list: `x remove` acts on the cursor, and the number lets you check which entry that is.
                let i = top + row;
                let loc = match &a.at {
                    None => "document".to_string(),
                    Some(at) => {
                        let (s, e) = (at.span.start, at.span.end);
                        if at.whole_lines && s.line == e.line {
                            format!("L{}", s.line)
                        } else if at.whole_lines {
                            format!("L{}-{}", s.line, e.line)
                        } else if s.line == e.line {
                            format!("L{}:{}-{}", s.line, s.col, e.col)
                        } else {
                            format!("L{}:{}-{}:{}", s.line, s.col, e.line, e.col)
                        }
                    }
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", if annotation_here(app, i) { "▸" } else { " " }),
                        Style::default().fg(Color::Yellow),
                    ),
                    // Padded to 13 and then a separator, so a long kind cannot run into the text.
                    // The location is never cut (it is how an entry is found); the kind is.
                    Span::styled(
                        format!("{} {:<13} ", i + 1, loc),
                        Style::default().fg(Color::Magenta),
                    ),
                    Span::styled(
                        format!("{:<13} ", ellipsize(a.block_kind(), 13)),
                        Style::default().fg(Color::DarkGray),
                    ),
                    // The editor advertises C-j, so a comment can be several
                    // lines; a raw span would silently swallow every break.
                    Span::raw(a.text.replace('\n', " ⏎ ")),
                ])
            })
            .collect()
    };

    // Shown only when part of the list is off screen and the border has room; a truncated
    // half-number would be worse than the bare title.
    let counted = format!(" annotations {}-{end}/{} ", top + 1, app.annotations.len());
    let title = if end - top < app.annotations.len()
        && cells_claimed(&counted) <= usize::from(area.width).saturating_sub(2)
    {
        counted
    } else {
        " annotations ".into()
    };

    f.render_widget(
        Paragraph::new(rows).block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

/// Hint lines from fullest to barest; `draw_footer` takes the first that fits, so `q quit` must stay on every rung.
///
/// The third rung's 50 cells set the status floor (see `status_floor`). They buy `[/] marks` rather than `hjkl` and friends, because `[` and `]` are the only keys that reach a mark off screen. From the third rung down `c comment` replaces `Enter comment`: same action, four cells cheaper.
const KEYS: [&str; 7] = [
    "hjkl move · ^d/^u/^f/^b page · J/K unit · w/b inline · v units · V lines · +/- widen/narrow · z peek · [/] marks · Enter comment · x remove · ? help · q quit",
    "hjkl · J/K unit · w/b inline · v/V select · +/- widen · z peek · [/] marks · Enter comment · x remove · ? help · q quit",
    "? help · [/] marks · c comment · x remove · q quit",
    "w/b · ? help · c comment · x remove · q quit",
    "c comment · x remove · q quit",
    "? help · q quit",
    "q quit",
];
const INPUT_KEYS: [&str; 2] = ["Enter save · Esc cancel", "Enter · Esc"];
const PEEK_KEYS: [&str; 2] = ["j/k scroll · z or Esc closes", "z closes"];

const STATUS_W: u16 = 28;

/// Width of a rung plus its leading space, measured with `cells_drawn`, the measure the footer is cut by. It agrees with `cells_claimed` only because the tables are ASCII plus `·` and `—`; `the_two_measures_agree_on_every_key_hint` guards that.
fn hints_w(keys: &str) -> usize {
    1 + cells_drawn(keys)
}

fn hints_and_status_w(keys: &str) -> usize {
    hints_w(keys) + 1 + usize::from(STATUS_W)
}

/// The narrowest pane that shows the status field, derived from the rung table so that editing a hint string moves it.
///
/// Rung `i` is what the hints alone pick for widths from `hints_w(table[i])` up to `hints_w(table[i - 1]) - 1`. The field is free where `hints_and_status_w(table[i])` still lands inside that band, and the floor is the narrowest such width. One column below, the field would fit only beside a barer rung.
fn status_floor(table: &[&str]) -> usize {
    let mut floor = usize::MAX;
    let mut ceiling = usize::MAX; // nothing is fuller than the first rung
    for keys in table {
        if hints_and_status_w(keys) <= ceiling {
            floor = floor.min(hints_and_status_w(keys));
        }
        ceiling = hints_w(keys) - 1;
    }
    floor
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let width = usize::from(area.width);
    let table: &[&str] = if matches!(app.mode, Mode::Input(_)) {
        &INPUT_KEYS
    } else if matches!(app.overlay, Overlay::Peek { .. }) {
        &PEEK_KEYS
    } else {
        &KEYS
    };

    // Below the floor hints come first, since they are the only documentation on screen. At and above it the status is reserved before the rung is picked; deciding against the rung just chosen made the footer non-monotonic in width.
    let status_w = if width >= status_floor(table) {
        STATUS_W
    } else {
        0
    };
    let keys = table
        .iter()
        .copied()
        .find(|k| {
            if status_w == 0 {
                hints_w(k) <= width
            } else {
                hints_and_status_w(k) <= width
            }
        })
        .unwrap_or("q");

    // The rung is decided; the status may now grow into the columns it leaves unused.
    let status_w = if status_w == 0 {
        0
    } else {
        let slack = width.saturating_sub(hints_w(keys) + 1 + usize::from(STATUS_W));
        let over = (cells_drawn(&app.status) + 1).saturating_sub(usize::from(STATUS_W));
        STATUS_W + u16::try_from(over.min(slack)).unwrap_or(0)
    };

    let cols = Layout::horizontal([Constraint::Min(0), Constraint::Length(status_w)]).split(area);
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" {keys}"),
            Style::default().fg(Color::DarkGray),
        )),
        cols[0],
    );
    let field = usize::from(status_w).saturating_sub(1);
    f.render_widget(
        Paragraph::new(Span::styled(
            format!("{:>field$} ", ellipsize(&app.status, field)),
            Style::default().fg(Color::Cyan),
        )),
        cols[1],
    );
}

/// `s` cut to `max` cells, with `…` marking the cut. The head is kept: a status
/// leads with what just happened.
fn ellipsize(s: &str, max: usize) -> String {
    if cells_drawn(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = cells_drawn(g);
        if w + gw + 1 > max {
            break;
        }
        w += gw;
        out.push_str(g);
    }
    if max > 0 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::blocks::Pos;
    use crate::format::Format;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    const DOC: &str = "# Steps\n\n- [ ] Add validation to the login form\n- [ ] Write tests\n\nUse `parse_document` here.\n";

    /// The raw cells, for assertions about style. `render` throws styles away.
    fn render_buf(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut scroll = Anchor::default();
        term.draw(|f| draw(f, app, &mut scroll)).unwrap();
        term.backend().buffer().clone()
    }

    /// Is there a cursor cell anywhere on screen? Only the cursor uses a yellow background.
    fn has_cursor(buf: &ratatui::buffer::Buffer) -> bool {
        (0..buf.area.height)
            .any(|y| (0..buf.area.width).any(|x| buf[(x, y)].style().bg == Some(Color::Yellow)))
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut scroll = Anchor::default();
        term.draw(|f| draw(f, app, &mut scroll)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_source_with_gutter_and_header() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("6 lines · 4 units · 0 annotations · PLAN.md"));
        assert!(screen.contains("   1 ▍# Steps"));
        assert!(screen.contains("   3  - [ ] Add validation to the login form"));
        assert!(screen.contains("no annotations yet"));
        assert!(screen.contains("Enter comment"));
        assert!(screen.contains("q quit"));
    }

    #[test]
    fn renders_a_multi_block_selection_and_its_annotation() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.move_block(1);
        app.toggle_blocks();
        app.move_block(1);
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("   3 ▍- [ ] Add validation to the login form"));
        assert!(screen.contains("   4 ▍- [ ] Write tests"));

        app.begin_comment();
        app.editor.set("model layer");
        app.commit_comment();
        let screen = render(&mut app, 100, 24);
        // The gutter dot marks that something is here, not how many: the pane lists each.
        // It is independent of the selection bar: committing collapses the selection onto
        // the cursor's block, so line 3 keeps its dot and loses its bar.
        assert!(screen.contains("   3● "), "{screen}");
        assert!(screen.contains("   4●▍"), "{screen}");
        assert!(screen.contains("L3-4"));
        assert!(screen.contains("model layer"));
    }

    #[test]
    fn a_mid_line_selection_still_renders_the_whole_line() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.cursor = Pos::new(6, 6);
        app.contract(); // paragraph -> the code span, columns 5..20
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("Use `parse_document` here."));
        assert!(screen.contains("code-span L6:5-20"));
    }

    #[test]
    fn multibyte_lines_survive_segmentation() {
        let mut app = App::open(
            "u.md".into(),
            "Prüfen `köde` hier — ✓ fertig.\n",
            Format::Markdown,
        );
        app.cursor = Pos::new(1, 10);
        app.contract();
        let screen = render(&mut app, 100, 12);
        assert!(screen.contains("Prüfen `köde` hier — ✓ fertig."));
    }

    #[test]
    fn input_mode_shows_the_target_range() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.move_block(1);
        app.toggle_blocks();
        app.move_block(1);
        app.begin_comment();
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("comment on"));
        assert!(screen.contains("L3-4"));
        assert!(screen.contains("Enter saves"));
        assert!(screen.contains("C-j newline"));
    }

    #[test]
    fn a_multi_line_comment_renders_every_row() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.begin_comment();
        for c in "first".chars() {
            app.editor.insert(c);
        }
        app.editor.newline();
        for c in "second".chars() {
            app.editor.insert(c);
        }
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("> first"), "{screen}");
        assert!(screen.contains("  second"), "{screen}");
    }

    #[test]
    fn syntax_marks_do_not_disturb_the_rendered_text() {
        let src = "## Steps\n\n- [ ] Use `parse_document` and **mind** the [docs](https://x.dev)\n";
        let mut app = App::open("PLAN.md".into(), src, Format::Markdown);
        let screen = render(&mut app, 100, 16);
        assert!(screen.contains("## Steps"));
        assert!(
            screen.contains("- [ ] Use `parse_document` and **mind** the [docs](https://x.dev)")
        );
    }

    #[test]
    fn scrolls_to_keep_the_cursor_visible_on_a_long_file() {
        let src: String = (1..=500).map(|i| format!("para {i}\n\n")).collect();
        let mut app = App::open("big.md".into(), &src, Format::Markdown);
        app.goto_last();
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("para 500"));
        assert!(!screen.contains("para 1\n"));
    }

    #[test]
    fn renders_an_empty_file_without_panicking() {
        let mut app = App::open("empty.md".into(), "", Format::Markdown);
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("0 units"));
    }

    #[test]
    fn survives_a_tiny_terminal() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        render(&mut app, 20, 6);
        render(&mut app, 10, 3);
    }

    #[test]
    fn a_long_path_never_costs_the_selection_readout_in_the_title() {
        let long = "/tmp/claude-1000/-home-markus-Stuff-2026-07-27-scratch-marginal/\
                    7d415313-bed3-412e-8fed-f0dd60064d/scratchpad/review.md";
        let mut app = App::open(long.into(), DOC, Format::Markdown);
        app.cursor = Pos::new(6, 6);
        app.contract();
        let screen = render(&mut app, 95, 24);
        assert!(screen.contains("code-span L6:5-20"), "{screen}");
        assert!(screen.contains("6 lines"), "{screen}");
        assert!(
            screen.contains("review.md"),
            "path tail must survive: {screen}"
        );
        assert!(screen.contains('…'), "long path should be elided: {screen}");
    }

    #[test]
    fn a_short_path_is_left_alone() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        let screen = render(&mut app, 95, 24);
        assert!(screen.contains("PLAN.md"));
        assert!(!screen.contains('…'), "{screen}");
    }

    #[test]
    fn a_label_replaces_the_path_in_the_title() {
        let long = "/tmp/claude-1000/-home-markus-Stuff-2026-07-27-scratch-marginal/\
                    7d415313-bed3-412e-8fed-f0dd60064d/scratchpad/review.md";
        let mut app = App::open(long.into(), DOC, Format::Markdown);
        app = app.with_label(Some("assistant-message".into()));
        let screen = render(&mut app, 95, 24);
        assert!(screen.contains("assistant-message"), "{screen}");
        assert!(!screen.contains("scratchpad"), "{screen}");
        assert!(!screen.contains('…'), "{screen}");
    }

    #[test]
    fn shorten_path_keeps_the_tail_and_respects_the_budget() {
        assert_eq!(shorten_path("short.md", 20), "short.md");
        assert_eq!(shorten_path("/a/b/c/long.md", 8), "…long.md");
        assert_eq!(shorten_path("/a/b/c/long.md", 1), "…");
        // Nothing, not an ellipsis: a zero-cell budget cannot pay for the ellipsis.
        assert_eq!(shorten_path("/a/b/c/long.md", 0), "");
        assert_eq!(shorten_path("/tmp/Prüfen/köde.md", 8), "…köde.md");
        // …and neither must a grapheme cluster. Cutting after `日` would leave
        // the combining acute to attach itself to the ellipsis.
        assert_eq!(shorten_path("日\u{301}ab", 3), "…ab");
    }

    /// Rows of the comment box. It is the only block with a yellow border, so
    /// its left edge names them — top border, content, bottom border.
    fn comment_box_rows(buf: &ratatui::buffer::Buffer) -> Vec<u16> {
        let rows: Vec<u16> = (0..buf.area.height)
            .filter(|&y| buf[(0, y)].style().fg == Some(Color::Yellow))
            .collect();
        assert!(rows.len() >= 3, "comment box not found: {rows:?}");
        rows
    }

    /// The caret inside the comment box, as `(x, y, symbol)`: the first cell
    /// painted in the caret's colours. `None` when it never reached the buffer,
    /// which is the whole failure mode under test — a `LineTruncator` that
    /// cannot fit a grapheme does not clip it, it drops the rest of the line.
    fn caret_cell(buf: &ratatui::buffer::Buffer) -> Option<(u16, u16, String)> {
        comment_box_rows(buf).into_iter().find_map(|y| {
            (0..buf.area.width)
                .find(|&x| buf[(x, y)].style().bg == Some(Color::Yellow))
                .map(|x| (x, y, buf[(x, y)].symbol().to_string()))
        })
    }

    /// Comment texts whose caret arithmetic differs. `ｶﾞ` is the dakuten quirk (`cac34c1`).
    const CARET_TEXTS: [(&str, &str); 5] = [
        (
            "ascii",
            "the quick brown fox jumps over the lazy dog again and again",
        ),
        (
            "cjk",
            "漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢漢",
        ),
        ("emoji", "👨‍👩‍👧‍👦❤️👍🏽👨‍👩‍👧‍👦❤️👍🏽👨‍👩‍👧‍👦❤️👍🏽👨‍👩‍👧‍👦❤️👍🏽"),
        ("mixed", "ab漢cd👍🏽ef漢gh❤️ij漢kl👨‍👩‍👧‍👦mn漢op qr漢st uv漢wx"),
        ("dakuten", "ｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞ"),
    ];

    type CaretPos = (&'static str, fn(&mut crate::editor::Editor));

    /// Caret positions reachable from the end, where `set` leaves the caret. `end-1` is
    /// the one that parks it *on* the last grapheme rather than on the space past it.
    const CARET_POSITIONS: [CaretPos; 6] = [
        ("end", |_| {}),
        ("home", crate::editor::Editor::home),
        ("word_left", crate::editor::Editor::word_left),
        ("word_left*2", |e| {
            e.word_left();
            e.word_left();
        }),
        ("home+word_right", |e| {
            e.home();
            e.word_right();
        }),
        ("end-1", crate::editor::Editor::left),
    ];

    /// Swept over every width from 4 to 120. Scroll arithmetic is in cells: a count against the caret's left cell is right for ASCII and wrong for wider clusters.
    #[test]
    fn the_comment_caret_stays_on_screen_however_long_the_comment() {
        for (tname, text) in CARET_TEXTS {
            for (pname, pos) in CARET_POSITIONS {
                for w in 4u16..=120 {
                    let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
                    app.begin_comment();
                    app.editor.set(text);
                    pos(&mut app.editor);
                    let buf = render_buf(&mut app, w, 20);
                    assert!(
                        caret_cell(&buf).is_some(),
                        "no caret cell at width {w}, text {tname}, caret at {pname}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_caret_covers_the_whole_grapheme_cluster_it_sits_on() {
        for g in ["a", "漢", "👨‍👩‍👧‍👦", "❤️", "👍🏽", "ｶﾞ"] {
            let text = g.repeat(20);
            for w in 6u16..=60 {
                let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
                app.begin_comment();
                app.editor.set(&text);
                app.editor.home();
                let buf = render_buf(&mut app, w, 20);
                let (_, _, sym) = caret_cell(&buf)
                    .unwrap_or_else(|| panic!("no caret cell at width {w} on {g:?}"));
                assert_eq!(sym, g, "caret cut mid-cluster at width {w} on {g:?}");
            }
        }
    }

    /// A comment of `n` rows, each a word no other row contains. The caret is left at the
    /// end, where typing would put it.
    fn comment_of_rows(n: usize) -> String {
        (1..=n)
            .map(|i| format!("row{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `draw` caps the comment box at eight rows, and on a short pane the layout can cut the row being typed on. The sweep starts at nine terminal rows, where the box first has a content row.
    #[test]
    fn the_row_being_typed_on_is_visible_however_many_rows_the_comment_has() {
        for h in 9u16..=30 {
            for n in 1usize..=12 {
                let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
                app.begin_comment();
                app.editor.set(&comment_of_rows(n));
                let buf = render_buf(&mut app, 40, h);
                let (_, y, _) = caret_cell(&buf)
                    .unwrap_or_else(|| panic!("no caret cell at {h} rows, {n} rows of comment"));
                let line: String = (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect();
                assert!(
                    line.contains(&format!("row{n}")),
                    "the caret is not on the row being typed on at {h} rows, {n} rows of comment: {line:?}"
                );
            }
        }
    }

    #[test]
    fn a_scrolled_comment_box_still_fills_itself_with_the_rows_above() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.begin_comment();
        app.editor.set(&comment_of_rows(12));
        let buf = render_buf(&mut app, 40, 30);
        let rows = comment_box_rows(&buf);
        // Eight content rows between the two borders, showing rows 5 to 12.
        assert_eq!(rows.len(), 10, "{rows:?}");
        let shown: Vec<String> = rows[1..rows.len() - 1]
            .iter()
            .map(|&y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim()
                    .trim_start_matches(['│', '>', ' '])
                    .trim_end_matches('│')
                    .trim()
                    .to_string()
            })
            .collect();
        assert_eq!(
            shown,
            (5..=12).map(|i| format!("row{i}")).collect::<Vec<_>>(),
            "{shown:?}"
        );
    }

    #[test]
    fn the_caret_past_the_end_of_a_line_is_a_space() {
        for g in ["a", "漢", "👨‍👩‍👧‍👦"] {
            let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
            app.begin_comment();
            app.editor.set(&g.repeat(20));
            let buf = render_buf(&mut app, 30, 20);
            let (_, _, sym) = caret_cell(&buf).expect("no caret cell");
            assert_eq!(sym, " ", "end-of-line caret on {g:?}");
        }
    }

    #[test]
    fn caret_hscroll_lands_on_a_reachable_offset_left_of_the_caret() {
        for before in ["", "ab", "漢漢漢", "a漢b👍🏽c", "ｶﾞｶﾞｶﾞ"] {
            let mut stops = vec![0u16];
            let mut x = 0u16;
            for g in PROMPT.graphemes(true).chain(before.graphemes(true)) {
                x += g.cell_width();
                stops.push(x);
            }
            for caret in ["a", "漢", ""] {
                for inner_w in 1u16..=40 {
                    let h = caret_hscroll(PROMPT, before, caret, inner_w);
                    assert!(stops.contains(&h), "{h} is not a reachable offset");
                    assert!(h <= x, "scrolled past the caret at inner width {inner_w}");
                    let caret_w = caret.cell_width().max(1);
                    assert!(
                        caret_w > inner_w || x - h + caret_w <= inner_w,
                        "caret {caret:?} after {before:?} overflows inner width {inner_w}"
                    );
                }
            }
        }
    }

    /// A status text no rung contains, so finding it on the footer row means
    /// the status field itself reached the terminal.
    const STATUS_PROBE: &str = "annotation removed";

    /// The footer as rendered at width `w`: the rung of `table` on the last row, and whether
    /// the status field came with it. `usize::MAX` when no rung is there, which is what a
    /// pane too narrow for `q quit` deserves.
    fn footer_at(setup: fn(&mut App), table: &[&str], w: u16) -> (usize, bool) {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        setup(&mut app);
        app.status = STATUS_PROBE.into();
        let buf = render_buf(&mut app, w, 14);
        let y = buf.area.height - 1;
        let row: String = (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect();
        // `position` finds the richest rung on the row: a rung can only contain
        // rungs shorter than itself, so every spurious match is a barer one.
        let rung = table
            .iter()
            .position(|k| row.contains(k))
            .unwrap_or(usize::MAX);
        (rung, row.contains(STATUS_PROBE))
    }

    /// Widening the pane must never lose a hint or the status, on either axis, out to 250 columns.
    #[test]
    fn the_footer_never_loses_hints_or_status_as_the_pane_widens() {
        fn sweep(name: &str, setup: fn(&mut App), table: &[&str]) {
            let mut prev_rung = usize::MAX;
            let mut had_status = false;
            for w in 8u16..=250 {
                let (rung, status) = footer_at(setup, table, w);
                assert!(
                    rung <= prev_rung,
                    "{name}: width {w} shows a barer rung than width {}",
                    w - 1
                );
                assert!(
                    status || !had_status,
                    "{name}: width {w} dropped the status field a narrower pane had"
                );
                prev_rung = rung;
                had_status |= status;
            }
            assert!(had_status, "{name}: the status field never showed at all");
        }
        sweep("KEYS", |_| {}, &KEYS);
        sweep("INPUT_KEYS", App::begin_comment, &INPUT_KEYS);
        sweep(
            "PEEK_KEYS",
            |a| a.overlay = Overlay::Peek { scroll: 0 },
            &PEEK_KEYS,
        );

        // 80 and 140 are common terminal widths, and `x remove` has no undo: its only
        // confirmation is the status field.
        assert!(footer_at(|_| {}, &KEYS, 80).1, "no status at 80 columns");
        assert!(footer_at(|_| {}, &KEYS, 140).1, "no status at 140 columns");
    }

    /// `q quit` is on every rung. `? help` is on every rung but `c comment` and the barest.
    #[test]
    fn every_footer_rung_keeps_quit_and_most_offer_help() {
        assert_eq!(KEYS[KEYS.len() - 1], "q quit");
        for k in KEYS {
            assert!(k.ends_with("q quit"), "{k}");
        }
        for k in &KEYS[..KEYS.len() - 1] {
            if *k != "c comment · x remove · q quit" {
                assert!(k.contains("? help"), "{k}");
            }
        }
        let (rung, status) = footer_at(|_| {}, &KEYS, 80);
        assert!(
            KEYS[rung].contains("? help") && status,
            "80 columns: rung {rung}"
        );
    }

    const QDOC: &str = "# Review\n\nShould I add validation?\n\nThe parser is fine.\n";

    /// The gutter cell between the line number and the selection bar: `LINENO_MIN` columns
    /// into the body, past the left border.
    fn gutter_mark(buf: &ratatui::buffer::Buffer, row: u16) -> String {
        // +1 for the border ratatui draws around the body pane.
        buf[(1 + u16::try_from(LINENO_MIN).unwrap(), row)]
            .symbol()
            .to_string()
    }

    /// One cell, two states. The transition is the feature: the fringe is a worklist that
    /// drains as you answer.
    #[test]
    fn an_unanswered_question_shows_in_the_gutter_and_becomes_a_dot_when_answered() {
        let mut app = App::open("REVIEW.md".into(), QDOC, Format::Markdown);
        // Row 0 is the border, so row N is source line N.
        let buf = render_buf(&mut app, 80, 20);
        assert_eq!(gutter_mark(&buf, 3), "?", "line 3 asks something");
        assert_eq!(gutter_mark(&buf, 5), " ", "line 5 does not");

        app.cursor = crate::blocks::Pos::new(3, 1);
        app.begin_comment();
        app.editor.set("yes");
        app.commit_comment();

        let buf = render_buf(&mut app, 80, 20);
        assert_eq!(gutter_mark(&buf, 3), "●", "answered — now an annotation");
    }

    /// Both glyphs must be single-width, or the fixed two-cell gutter stops
    /// lining up with the body column beside it.
    #[test]
    fn the_gutter_question_mark_does_not_shift_the_body_column() {
        let mut plain = App::open("R.md".into(), "The parser is fine.\n", Format::Markdown);
        let mut asking = App::open("R.md".into(), "Is the parser fine?\n", Format::Markdown);
        let (a, b) = (
            render_buf(&mut plain, 80, 8),
            render_buf(&mut asking, 80, 8),
        );
        let col = |buf: &ratatui::buffer::Buffer| {
            (0..buf.area.width)
                .position(|x| buf[(x, 1)].symbol() == "T" || buf[(x, 1)].symbol() == "I")
        };
        assert_eq!(col(&a), col(&b), "body text starts in the same column");
    }

    const SDOC: &str = "Plan:\n\n1. first\n2. second\n";

    /// A step of a numbered plan shows `▸` until commented on: the fringe for a reply that
    /// asks nothing.
    #[test]
    fn a_step_shows_in_the_gutter_and_becomes_a_dot_when_commented_on() {
        let mut app = App::open("REPLY.md".into(), SDOC, Format::Markdown);
        let buf = render_buf(&mut app, 80, 20);
        assert_eq!(gutter_mark(&buf, 3), "▸", "line 3 opens step 1");
        assert_eq!(gutter_mark(&buf, 4), "▸", "line 4 opens step 2");
        assert_eq!(gutter_mark(&buf, 1), " ", "the prose above opens nothing");
        assert_eq!(
            buf[(1 + u16::try_from(LINENO_MIN).unwrap(), 3)].style().fg,
            Some(Color::Green)
        );

        app.cursor = crate::blocks::Pos::new(3, 1);
        app.begin_comment();
        app.editor.set("start here");
        app.commit_comment();

        let buf = render_buf(&mut app, 80, 20);
        assert_eq!(gutter_mark(&buf, 3), "●", "commented — now an annotation");
        assert_eq!(gutter_mark(&buf, 4), "▸", "step 2 is still outstanding");
    }

    /// The left document has no glyph (a lone `1.` is no enumeration), so only the gutter differs.
    #[test]
    fn the_step_glyph_does_not_shift_the_body_column() {
        let mut plain = App::open("R.md".into(), "1. first only\n", Format::Markdown);
        let mut stepped = App::open("R.md".into(), "1. first\n2. second\n", Format::Markdown);
        let (a, b) = (
            render_buf(&mut plain, 80, 8),
            render_buf(&mut stepped, 80, 8),
        );
        let col = |buf: &ratatui::buffer::Buffer| {
            (0..buf.area.width).position(|x| buf[(x, 1)].symbol() == "f")
        };
        assert!(col(&a).is_some(), "the fixture line must be on screen");
        assert_eq!(col(&a), col(&b), "body text starts in the same column");
    }

    #[test]
    fn narrow_footers_fall_back_to_shorter_key_hints() {
        for w in [120u16, 95, 60, 30, 12] {
            let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
            let screen = render(&mut app, w, 12);
            assert!(
                screen.contains("q quit"),
                "width {w} lost the quit key:\n{screen}"
            );
        }
    }

    #[test]
    fn the_mark_keys_are_documented_at_every_usable_width() {
        for w in [120u16, 95, 90, 80] {
            let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
            let screen = render(&mut app, w, 12);
            assert!(
                screen.contains("[/] marks"),
                "width {w} hid the mark keys:\n{screen}"
            );
        }
    }

    /// The annotations pane, found by its title rather than by re-solving the layout. Its
    /// height follows the list, so a fixed height would put the title on the wrong row.
    fn annotations_area(buf: &ratatui::buffer::Buffer) -> Rect {
        let row =
            |y: u16| -> String { (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect() };
        let top = (0..buf.area.height)
            .find(|&y| row(y).starts_with("┌ annotations"))
            .expect("no annotations pane on screen");
        let bottom = (top + 1..buf.area.height)
            .find(|&y| row(y).starts_with('└'))
            .expect("annotations pane has no bottom border");
        Rect::new(0, top, buf.area.width, bottom - top + 1)
    }

    fn annotations_title(buf: &ratatui::buffer::Buffer) -> String {
        let y = annotations_area(buf).y;
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    }

    fn annotation_rows(buf: &ratatui::buffer::Buffer) -> Vec<String> {
        let pane = annotations_area(buf);
        (pane.y + 1..pane.bottom() - 1)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_matches('│')
                    .trim()
                    .to_string()
            })
            .collect()
    }

    /// `n` annotations, one per paragraph, in document order.
    fn annotated(n: usize) -> App {
        let mut app = App::open("b.md".into(), &para_doc(n + 4), Format::Markdown);
        for i in 0..n {
            app.cursor = Pos::new(i * 2 + 1, 1);
            app.begin_comment();
            app.editor.set(&format!("note number {}", i + 1));
            app.commit_comment();
        }
        app
    }

    /// Eight annotations do not fit in four rows, so the title must say which window is shown.
    #[test]
    fn the_annotations_pane_says_when_it_is_showing_only_some_of_them() {
        let mut app = annotated(8);
        let buf = render_buf(&mut app, 100, 24);
        let title = annotations_title(&buf);
        assert!(title.contains("annotations 5-8/8"), "{title}");

        // Four rows, and they are the last four — the cursor is on the eighth.
        let rows = annotation_rows(&buf);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[3].contains("note number 8"), "{rows:?}");
        assert!(rows[0].contains("note number 5"), "{rows:?}");
    }

    #[test]
    fn a_scrolled_pane_still_numbers_its_entries_from_the_whole_list() {
        let mut app = annotated(8);
        let rows = annotation_rows(&render_buf(&mut app, 100, 24));
        for (row, n) in rows.iter().zip(5..=8) {
            assert!(row.contains(&format!("{n} L")), "wanted {n}: {rows:?}");
        }
    }

    /// The marker has to be on screen, or it points at nothing.
    #[test]
    fn the_cursor_marker_is_always_inside_the_window() {
        let mut app = annotated(8);
        for i in 0..8 {
            app.cursor = Pos::new(i * 2 + 1, 1);
            let rows = annotation_rows(&render_buf(&mut app, 100, 24));
            let marked: Vec<&String> = rows.iter().filter(|r| r.contains('▸')).collect();
            assert_eq!(marked.len(), 1, "annotation {}: {rows:?}", i + 1);
            assert!(
                marked[0].contains(&format!("note number {}", i + 1)),
                "annotation {}: {rows:?}",
                i + 1
            );
        }
    }

    #[test]
    fn a_pane_showing_every_annotation_does_not_count_them() {
        let mut app = annotated(3);
        let title = annotations_title(&render_buf(&mut app, 100, 24));
        assert!(title.contains(" annotations "), "{title}");
        assert!(!title.contains('/'), "{title}");
    }

    /// A general comment has no line, so the pane names the document instead. The comment box
    /// says what it is commenting on, which is how `C` differs from `c`.
    #[test]
    fn a_general_comment_is_listed_and_counted_but_marks_no_line() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.begin_general();
        for w in [60, 80, 120] {
            let screen = render(&mut app, w, 24);
            assert!(
                screen.contains(" general comment on the whole"),
                "{w}: {screen}"
            );
        }
        app.editor.set("split this in two");
        app.commit_comment();
        for w in [60, 80, 120] {
            let buf = render_buf(&mut app, w, 24);
            let rows = annotation_rows(&buf);
            assert!(rows[0].contains("1 document"), "{w}: {rows:?}");
            assert!(rows[0].contains("general"), "{w}: {rows:?}");
            assert!(!rows[0].contains('▸'), "{w}: no line holds it: {rows:?}");
            let screen = render(&mut app, w, 24);
            assert!(!screen.contains('●'), "{w}: a general comment dots no line");
        }
        assert!(render(&mut app, 120, 24).contains("1 annotation ·"));
    }

    /// `e` reopens the box on the annotation's own text, and the title names the annotation
    /// being rewritten.
    #[test]
    fn editing_shows_the_old_text_and_names_the_annotation() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.begin_comment();
        app.editor.set("first draft of a note");
        app.commit_comment();
        app.edit_at_cursor();
        for w in [60, 80, 120] {
            let screen = render(&mut app, w, 24);
            assert!(screen.contains(" edit a1 on heading L1 "), "{w}: {screen}");
            assert!(screen.contains("first draft of a note"), "{w}: {screen}");
        }
    }

    /// Track cells carrying the thumb, as offsets from the top of the track —
    /// so 0 is the first scrollable row and `h - 1` the last. Empty when no bar
    /// was drawn at all.
    fn thumb(buf: &ratatui::buffer::Buffer) -> Vec<u16> {
        let x = buf.area.width - 1;
        (1..buf.area.height)
            .filter(|&y| buf[(x, y)].symbol() == "█")
            .map(|y| y - 1)
            .collect()
    }

    /// A document of `n` short lines — more rows than any pane here is tall.
    fn tall_doc(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    /// Track height from the renderer's own layout, not re-derived arithmetic. Assumes the
    /// comment box is closed and at most one annotation.
    fn track_height(area: Rect) -> u16 {
        Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(0),
            Constraint::Length(annotations_height(1, area.height)),
            Constraint::Length(1),
        ])
        .split(area)[0]
            .height
            .saturating_sub(2)
    }

    #[test]
    fn the_scrollbar_shows_up_only_when_the_document_outgrows_the_pane() {
        let mut small = App::open("s.md".into(), &tall_doc(3), Format::Markdown);
        assert!(
            thumb(&render_buf(&mut small, 40, 24)).is_empty(),
            "a document that fits needs no bar"
        );

        let mut big = App::open("b.md".into(), &tall_doc(500), Format::Markdown);
        let t = thumb(&render_buf(&mut big, 40, 24));
        assert!(!t.is_empty(), "no thumb on a 500-line document");
        assert_eq!(t[0], 0, "at the top of the document, {t:?}");
    }

    /// Both ends, and the invariant that ties the bar to the pane: the thumb
    /// reaches the last track cell exactly when the last row is on screen.
    #[test]
    fn the_thumb_walks_from_the_top_of_the_track_to_the_bottom() {
        let mut app = App::open("b.md".into(), &tall_doc(500), Format::Markdown);
        let track_h = track_height(Rect::new(0, 0, 40, 24));
        let top = thumb(&render_buf(&mut app, 40, 24));
        assert_eq!(*top.first().unwrap(), 0, "{top:?}");
        assert!(
            *top.last().unwrap() < track_h - 1,
            "the thumb starts at the bottom too: {top:?}"
        );

        app.goto_last();
        let bottom = thumb(&render_buf(&mut app, 40, 24));
        assert_eq!(*bottom.last().unwrap(), track_h - 1, "{bottom:?}");
        assert!(*bottom.first().unwrap() > 0, "{bottom:?}");
    }

    #[test]
    fn the_thumb_moves_while_scrolling_inside_a_single_very_tall_line() {
        let src = format!("short\n{}\nshort\n", "word ".repeat(4000));
        let mut app = App::open("tall.md".into(), &src, Format::Markdown);
        app.cursor = Pos::new(2, 1);
        let at_start = thumb(&render_buf(&mut app, 40, 24));

        // Halfway down the tall line, by byte — still line 2, so a line-wise
        // bar cannot have moved.
        app.cursor = Pos::new(2, src.lines().nth(1).unwrap().len() / 2);
        let halfway = thumb(&render_buf(&mut app, 40, 24));

        assert_eq!(app.cursor.line, 2, "still inside the same line");
        assert!(
            halfway[0] > at_start[0] + 2,
            "the thumb barely moved inside a {}-row line: {at_start:?} -> {halfway:?}",
            app.row_count(2)
        );
    }

    /// The bar may paint only the border column. The overflow marker sits one column in from
    /// it and must survive, so a thumb one column left would cover it.
    #[test]
    fn the_thumb_takes_the_border_column_and_leaves_the_body_alone() {
        let src = format!("{}\n{}", "x".repeat(200), tall_doc(500));
        let mut app = App::open("wide.md".into(), &src, Format::Markdown);
        app.pretty = false;
        let buf = render_buf(&mut app, 60, 24);
        assert!(!thumb(&buf).is_empty(), "no bar to check");

        let marker = buf.area.width - 2;
        assert_eq!(
            buf[(marker, 1)].symbol(),
            "›",
            "overflow marker overpainted"
        );
        for y in 1..buf.area.height {
            assert_ne!(
                buf[(marker, y)].symbol(),
                "█",
                "thumb reached the body column on row {y}"
            );
        }
    }

    fn bottom_border(buf: &ratatui::buffer::Buffer) -> String {
        let y = track_height(buf.area) + 1;
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    }

    #[test]
    fn the_bottom_border_says_which_rows_are_on_screen() {
        let mut app = App::open("b.md".into(), &para_doc(250), Format::Markdown);
        let buf = render_buf(&mut app, 60, 24);
        let track_h = usize::from(track_height(buf.area));
        assert!(
            bottom_border(&buf).contains(&format!("rows 1-{track_h}/500")),
            "{}",
            bottom_border(&buf)
        );

        app.goto_last();
        let buf = render_buf(&mut app, 60, 24);
        assert!(
            bottom_border(&buf).contains(&format!("rows {}-500/500", 501 - track_h)),
            "{}",
            bottom_border(&buf)
        );
    }

    /// Rows, and labelled as rows, because in pretty mode they are not lines:
    /// the top border's `N lines` and the bottom border's total are different
    /// numbers about the same document, and the bar is drawn from the second.
    #[test]
    fn the_readout_counts_rows_and_the_title_counts_lines() {
        let src = format!("{}\n", "word ".repeat(400));
        let mut app = App::open("w.md".into(), &src, Format::Markdown);
        let buf = render_buf(&mut app, 60, 24);
        assert!(top_row(&buf).contains("1 line ·"), "{}", top_row(&buf));
        let bottom = bottom_border(&buf);
        assert!(bottom.contains("rows 1-"), "{bottom}");
        assert!(
            !bottom.contains("/1 "),
            "one line, but many rows to scroll: {bottom}"
        );
    }

    #[test]
    fn a_document_that_fits_gets_no_readout() {
        let mut app = App::open("s.md".into(), DOC, Format::Markdown);
        let buf = render_buf(&mut app, 60, 24);
        assert!(
            !bottom_border(&buf).contains("rows"),
            "{}",
            bottom_border(&buf)
        );
    }

    /// A readout wider than the border is not truncated by ratatui into a
    /// half-number — it is not drawn. The title above it shortens a path to
    /// fit; this has nothing it could drop and still be true.
    #[test]
    fn a_border_too_short_for_the_readout_shows_none_of_it() {
        for w in 4u16..=30 {
            let mut app = App::open("b.md".into(), &para_doc(250), Format::Markdown);
            let buf = render_buf(&mut app, w, 24);
            let bottom = bottom_border(&buf);
            assert!(
                bottom.contains("/500 ") || !bottom.contains('/'),
                "a partial readout at width {w}: {bottom}"
            );
        }
    }

    fn track_marks_on(buf: &ratatui::buffer::Buffer) -> Vec<(u16, String)> {
        let x = buf.area.width - 1;
        (1..buf.area.height)
            .map(|y| (y - 1, buf[(x, y)].symbol().to_string()))
            .filter(|(_, s)| s == "●" || s == "?" || s == "▸")
            .collect()
    }

    /// `n` one-line paragraphs, so every line is a navigation unit of its own. `tall_doc` has
    /// no blank lines, and comrak reads the whole of it as one paragraph, which puts every
    /// annotation on line 1.
    fn para_doc(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n\n")).collect()
    }

    /// The track maps the fringe: an annotation far off screen is a mark on the track, in the
    /// cell its line falls in. Without it, the only way to learn there is work down there is
    /// to press `]`.
    #[test]
    fn the_track_shows_marks_that_are_nowhere_near_the_screen() {
        let mut app = App::open("b.md".into(), &para_doc(250), Format::Markdown);
        assert_eq!(app.line_count(), 500);
        assert!(
            track_marks_on(&render_buf(&mut app, 40, 24)).is_empty(),
            "nothing annotated yet"
        );

        app.cursor = Pos::new(399, 1);
        app.begin_comment();
        app.editor.set("down here");
        app.commit_comment();
        assert_eq!(app.annotations[0].loc_of().span.start.line, 399);
        app.goto_first();

        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "{marks:?}");
        let (cell, symbol) = &marks[0];
        assert_eq!(symbol, "●");
        // Line 399 of 500, none of which wrap at this width.
        let track_h = usize::from(track_height(buf.area));
        assert_eq!(usize::from(*cell), track_cell(398, 500, track_h));
        // …and it is nowhere near the screen: the pane shows the first lines.
        assert!(!thumb(&buf).contains(cell), "the thumb is not there yet");
    }

    /// Same glyphs and drain as the gutter, on the track too.
    #[test]
    fn an_answered_question_changes_glyph_on_the_track_too() {
        let src = format!("{}Is the parser fine?\n", "filler\n\n".repeat(200));
        let mut app = App::open("q.md".into(), &src, Format::Markdown);
        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].1, "?");
        assert_eq!(
            buf[(buf.area.width - 1, marks[0].0 + 1)].style().fg,
            Some(Color::Cyan)
        );

        app.goto_last();
        app.begin_comment();
        app.editor.set("it is");
        app.commit_comment();
        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "{marks:?}");
        assert_eq!(marks[0].1, "●", "answered — now an annotation");
    }

    /// One cell can hold a mark and the thumb at once. Position and content are layered into
    /// that cell: the glyph says what is there, the background says it is on screen. Tests that
    /// look only at symbols cannot see a thumb painted over.
    #[test]
    fn a_mark_the_pane_is_looking_at_keeps_both_the_mark_and_the_thumb() {
        let mut app = App::open("b.md".into(), &para_doc(250), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.begin_comment();
        app.editor.set("right here");
        app.commit_comment();

        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "{marks:?}");
        let (cell, symbol) = &marks[0];
        assert_eq!(symbol, "●", "the mark itself must survive");
        assert!(
            thumb(&buf).is_empty() || !thumb(&buf).contains(cell),
            "the thumb cell should be carrying the mark glyph, not a block"
        );
        let style = buf[(buf.area.width - 1, cell + 1)].style();
        assert_eq!(
            style.bg,
            Some(Color::Indexed(238)),
            "no thumb background: the bar has nothing left to say where you are"
        );
        assert_eq!(style.fg, Some(Color::Magenta), "and it is still a mark");
    }

    /// Marks share a track cell routinely on a large file. The outstanding one must be shown.
    #[test]
    fn an_open_question_outranks_an_annotation_in_a_shared_cell() {
        // Two paragraphs two lines apart share a cell, and one of them is annotated. Separate paragraphs keep the annotation off the question's line; otherwise `open_question_on` drops the question before the track sees it and the test passes vacuously.
        let src = format!(
            "{}Is the parser fine?\n\nfiller\n{}",
            "filler\n\n".repeat(100),
            "\nfiller\n".repeat(900)
        );
        let mut app = App::open("q.md".into(), &src, Format::Markdown);
        app.cursor = Pos::new(203, 1);
        app.begin_comment();
        app.editor.set("about this one");
        app.commit_comment();

        let kinds: Vec<&str> = app.mark_positions().iter().map(|&(_, k)| k).collect();
        assert_eq!(kinds, ["question", "annotation"], "both marks must exist");

        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "the two marks share a cell: {marks:?}");
        assert_eq!(marks[0].1, "?", "the answered dot hid the open question");
    }

    /// Steps far down a plan reach the track without a key press.
    #[test]
    fn the_track_shows_the_steps_of_a_plan_below_the_screen() {
        let src = format!("{}1. first\n2. second\n", "filler\n\n".repeat(200));
        let mut app = App::open("r.md".into(), &src, Format::Markdown);
        assert_eq!(app.doc().steps.len(), 2);
        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert!(!marks.is_empty(), "the steps must reach the track");
        assert!(
            marks.iter().all(|(_, s)| s == "▸"),
            "every mark on this document is a step: {marks:?}"
        );
        assert_eq!(
            buf[(buf.area.width - 1, marks[0].0 + 1)].style().fg,
            Some(Color::Green)
        );
    }

    #[test]
    fn an_open_question_outranks_a_step_in_a_shared_cell() {
        let src = format!(
            "{}1. first\n2. second\n\nIs the parser fine?\n{}",
            "filler\n\n".repeat(100),
            "\nfiller\n".repeat(900)
        );
        let mut app = App::open("r.md".into(), &src, Format::Markdown);
        let kinds: Vec<&str> = app.mark_positions().iter().map(|&(_, k)| k).collect();
        assert_eq!(kinds, ["step", "step", "question"], "all three must exist");

        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "the three marks share a cell: {marks:?}");
        assert_eq!(marks[0].1, "?", "a step hid the open question");
    }

    /// A step outranks a dot in a shared cell: a dot is finished work and would hide the steps.
    #[test]
    fn a_step_outranks_an_annotation_in_a_shared_cell() {
        let src = format!(
            "{}1. first\n2. second\n\nelsewhere\n{}",
            "filler\n\n".repeat(100),
            "\nfiller\n".repeat(900)
        );
        let mut app = App::open("r.md".into(), &src, Format::Markdown);
        app.cursor = crate::blocks::Pos::new(204, 1);
        app.begin_comment();
        app.editor.set("about this one");
        app.commit_comment();
        assert_eq!(
            app.annotations[0].loc_of().span.start.line,
            204,
            "not on a step's line"
        );

        let buf = render_buf(&mut app, 40, 24);
        let marks = track_marks_on(&buf);
        assert_eq!(marks.len(), 1, "the marks share a cell: {marks:?}");
        assert_eq!(marks[0].1, "▸", "the dot hid two outstanding steps");
    }

    #[test]
    fn the_scrollbar_stays_inside_its_track_at_every_size() {
        for h in 3u16..=40 {
            for w in [4u16, 10, 40, 80, 120] {
                let mut app = App::open("b.md".into(), &tall_doc(500), Format::Markdown);
                app.goto_last();
                let buf = render_buf(&mut app, w, h);
                let track_h = track_height(buf.area);
                for cell in thumb(&buf) {
                    assert!(
                        cell < track_h,
                        "thumb cell {cell} outside a {track_h}-cell track at {w}x{h}"
                    );
                }
            }
        }
    }

    /// 200 columns of prose in a 60-column pane.
    fn long_doc() -> String {
        format!("# H\n\n{}and `code_span` at the end.\n", "word ".repeat(34))
    }

    #[test]
    fn a_line_that_runs_past_the_edge_says_so() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.pretty = false;
        let buf = render_buf(&mut app, 60, 12);
        let row: String = (0..buf.area.width).map(|x| buf[(x, 3)].symbol()).collect();
        assert!(row.contains("   3"), "expected line 3 on row 3: {row}");
        assert!(row.ends_with("›│"), "no truncation marker: {row}");

        // …and a short line does not claim to continue.
        let row1: String = (0..buf.area.width).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(
            !row1.contains('›'),
            "short line marked as truncated: {row1}"
        );
    }

    /// The cursor must always be drawn somewhere. Past the edge it is carried by the `›` marker.
    #[test]
    fn the_cursor_is_never_silently_off_screen() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.pretty = false;
        app.cursor = Pos::new(3, 1);
        app.goto_line_end();
        let buf = render_buf(&mut app, 60, 12);
        assert!(
            has_cursor(&buf),
            "cursor vanished at column {}",
            app.cursor.col
        );
        // it is the truncation marker that carries it
        let x = buf.area.width - 2;
        assert_eq!(buf[(x, 3)].symbol(), "›");
        assert_eq!(buf[(x, 3)].style().bg, Some(Color::Yellow));
    }

    /// Names whose cell width is neither their char count nor the sum of their chars' widths. `cells_claimed` measures whole sequences (VS16, keycap and ZWJ sequences are two cells, where summing per char gives one or eight); `ｶﾞ` is where it and `cell_width` disagree (`cac34c1`).
    const TITLE_NAMES: [(&str, &str); 6] = [
        ("ascii", "a-perfectly-ordinary-but-quite-long-file-name.md"),
        ("cjk", "日本語日本語日本語日本語日本語日本語.md"),
        ("vs16", "yyyyyyyyyy✔\u{FE0F}✔\u{FE0F}.md"),
        ("keycap", "yyyyyyyyyy1\u{FE0F}\u{20E3}2\u{FE0F}\u{20E3}.md"),
        ("zwj", "yyyyyyyyyy👩‍👩‍👧‍👦👩‍👩‍👧‍👦.md"),
        ("dakuten", "ｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞ.md"),
    ];

    /// The screen's top row, symbol by symbol. The title lives on the source
    /// block's top border, which is row 0 of the frame.
    fn top_row(buf: &ratatui::buffer::Buffer) -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, 0)].symbol())
            .collect::<String>()
    }

    /// The narrowest width whose title slot holds the fixed fields at all.
    /// Below it the prefix alone overruns, which is a different problem:
    /// `source_title` shortens the path and nothing else.
    fn narrowest_usable_width() -> u16 {
        let mut bare = App::open("x.md".into(), DOC, Format::Markdown);
        bare = bare.with_label(Some(String::new()));
        let fixed = cells_claimed(&source_title(&bare, u16::MAX));
        u16::try_from(fixed + 2).unwrap()
    }

    /// The title must fit its slot, and the file name it claims must be on the border. Budgets
    /// count the string's cells, never chars or summed char widths: those disagree on VS16,
    /// keycap and ZWJ sequences. The slot is `width - 2`, the border between the corners.
    #[test]
    fn the_title_fits_its_slot_and_keeps_the_file_name_on_screen() {
        assert_eq!(shorten_path("日本語日本語日本.md", 9), "…日本.md");
        assert_eq!(shorten_path("仕様/設計メモ.md", 20), "仕様/設計メモ.md");
        assert!(cells_claimed(&shorten_path("日本語日本語日本.md", 9)) <= 9);
        assert_eq!(
            shorten_path("yyyy✔\u{FE0F}✔\u{FE0F}.md", 7),
            "…✔\u{FE0F}.md"
        );
        assert_eq!(shorten_path("yy👩‍👩‍👧‍👦👩‍👩‍👧‍👦.md", 8), "…👩‍👩‍👧‍👦👩‍👩‍👧‍👦.md");

        for (kind, name) in TITLE_NAMES {
            // Count the widths checked, so a shorten_path that always returned "…" fails here.
            let mut checked = 0usize;
            for w in narrowest_usable_width()..=160 {
                let mut app = App::open("x.md".into(), DOC, Format::Markdown);
                app = app.with_label(Some(name.into()));
                let title = source_title(&app, w);
                let slot = usize::from(w) - 2;
                assert!(
                    cells_claimed(&title) <= slot,
                    "{kind} title is {} cells in a {slot}-cell slot at width {w}: {title:?}",
                    cells_claimed(&title)
                );

                // The title's claim and the screen must agree on the file name, not
                // just on the budget.
                if !title.ends_with(".md ") {
                    continue;
                }
                let buf = render_buf(&mut app, w, 24);
                let row = top_row(&buf);
                // ratatui sizes the border with `Line::width()` (unicode-width) but fills it by
                // `cell_width`. Halfwidth katakana sound marks are where the two differ
                // (`cac34c1`), and the difference comes off the right-hand end. No budget
                // could widen the rect, so `overhang` counts the cells that are
                // unreachable; it is 0 for every other name here.
                let overhang = title
                    .chars()
                    .filter(|c| matches!(*c, '\u{FF9E}' | '\u{FF9F}'))
                    .count();
                assert_eq!(
                    row.contains(".md"),
                    overhang <= 1, // the trailing pad space absorbs one cell
                    "{kind} name at width {w}, {overhang} cells of overhang: {row:?}"
                );
                checked += 1;
            }
            assert!(
                checked >= 80,
                "{kind} reached the buffer at {checked} widths"
            );
        }
    }

    /// Rows are windows into the line, not a cover of it. The break space and trailing spaces sit outside every row, so a cursor there was clipped from every row and nothing drew it.
    #[test]
    fn the_cursor_survives_every_column_of_a_wrapped_line() {
        let doc = "aaaa bbbb cccc dddd eeee ffff gggg hhhh\nline one  \n";
        for (line, text) in doc.lines().enumerate() {
            for col in 1..=text.len() {
                let mut app = App::open("w.md".into(), doc, Format::Markdown);
                app.cursor = Pos::new(line + 1, col);
                let buf = render_buf(&mut app, 40, 10);
                assert!(
                    has_cursor(&buf),
                    "cursor vanished at L{}:{col} of {text:?}",
                    line + 1
                );
            }
        }
    }

    /// The marker is poked into the last body cell. Where a double-width grapheme covers the last two columns, that cell is its continuation half and `Buffer::diff` skips it, so only the backend buffer shows the marker. `ｶﾞ` is here because `cells_claimed` counts its dakuten as zero-width; `日` keeps the sweep a test of the marker.
    #[test]
    fn the_overflow_marker_survives_a_wide_last_column() {
        for ch in ["日", "ｶﾞ"] {
            let doc = format!("{}\n", ch.repeat(200));
            for w in 10u16..=120 {
                let mut app = App::open("cjk.md".into(), &doc, Format::Markdown);
                app.pretty = false;
                app.cursor = Pos::new(1, 1);
                let buf = render_buf(&mut app, w, 6);
                assert_eq!(
                    buf[(w - 2, 1)].symbol(),
                    "›",
                    "marker missing at width {w} on a line of {ch:?}"
                );
            }
        }
    }

    #[test]
    fn a_cursor_past_the_edge_is_still_marked_on_a_wide_line() {
        let doc = format!("{}\n", "日".repeat(200));
        for w in 20u16..=40 {
            let mut app = App::open("cjk.md".into(), &doc, Format::Markdown);
            app.pretty = false;
            app.cursor = Pos::new(1, 150);
            let buf = render_buf(&mut app, w, 6);
            assert!(has_cursor(&buf), "no cursor indication at width {w}");
        }
    }

    /// Both decisions of the overflow marker, on the class where the two measures disagree. Firing uses the drawn width (`cell_width`): `Line::width()` sums `cells_claimed` and halves a halfwidth katakana row. Colour follows the same rule. Asserted on the backend buffer, since a marker that never survives `Buffer::diff` is absent from the terminal.
    #[test]
    fn the_overflow_marker_fires_and_takes_its_colour_by_the_drawn_width() {
        // 34 clusters: 34 claimed cells, 68 drawn ones, and six bytes apiece.
        // Bodies from 35 to 65 cells are the band where only the drawn measure
        // overflows, and where the last cluster is wholly off screen.
        let doc = format!("{}\n", "ｶﾞ".repeat(34));
        for w in 43u16..=73 {
            let body_w = w - 8; // two border columns and the six-cell gutter
            let mut app = App::open("kana.md".into(), &doc, Format::Markdown);
            app.pretty = false;
            app.cursor = Pos::new(1, 1);
            let buf = render_buf(&mut app, w, 6);
            assert_eq!(
                buf[(w - 2, 1)].symbol(),
                "›",
                "width {w}: a {body_w}-cell body holding 68 cells of line is not marked"
            );

            // …and with the cursor past the last column, the marker is the only thing left that can say where it is. The 34th cluster is off screen at every width swept.
            app.cursor = Pos::new(1, 33 * 6 + 1);
            let buf = render_buf(&mut app, w, 6);
            assert!(
                (7..w - 2).all(|x| buf[(x, 1)].style().bg != Some(Color::Yellow)),
                "width {w}: the cursor is drawn in the body, so this proves nothing"
            );
            assert_eq!(
                buf[(w - 2, 1)].style().bg,
                Some(Color::Yellow),
                "width {w}: the cursor is off screen and the marker is not wearing its colour"
            );
        }
    }

    #[test]
    fn the_two_measures_agree_on_every_key_hint() {
        for table in [&KEYS[..], &INPUT_KEYS[..], &PEEK_KEYS[..]] {
            for keys in table {
                assert_eq!(
                    cells_claimed(keys),
                    cells_drawn(keys),
                    "the footer's rung {keys:?} measures differently by the two rules, so \
                     `hints_w` now has a visible choice to justify"
                );
            }
        }
    }

    #[test]
    fn the_title_reports_the_cursor_column_even_when_the_cursor_is_not_drawn() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.goto_line_end();
        let screen = render(&mut app, 60, 12);
        assert!(screen.contains("L3:197"), "{screen}");
    }

    /// The dot sits before the body text, so truncation cannot take it.
    #[test]
    fn an_annotation_on_a_long_line_is_still_visible() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.begin_comment();
        app.editor.set("too long");
        app.commit_comment();
        let screen = render(&mut app, 60, 12);
        assert!(screen.contains("   3●"), "{screen}");
    }

    #[test]
    fn the_gutter_widens_for_five_digit_line_numbers() {
        let src: String = (1..=10_050).map(|i| format!("p{i}\n\n")).collect();
        let mut app = App::open("huge.md".into(), &src, Format::Markdown);
        app.goto_last();
        let screen = render(&mut app, 60, 12);
        assert!(screen.contains("20099"), "{screen}");
    }

    /// column drifts left.
    #[test]
    fn a_tab_occupies_exactly_one_cell_so_columns_do_not_drift() {
        let mut app = App::open("t.md".into(), "a\tb\tc END\n", Format::Markdown);
        assert_eq!(app.line_len(1), 9);
        let buf = render_buf(&mut app, 40, 8);
        let row: String = (0..buf.area.width).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(row.contains("a b c END"), "{row}");

        // and the cursor cell lands on the byte the model says it is on
        // bytes: a \t b \t c ' ' E N D — so the 'c' is byte 4, column 5
        app.cursor = Pos::new(1, 5);
        let buf = render_buf(&mut app, 40, 8);
        let x = (0..buf.area.width)
            .find(|&x| buf[(x, 1)].style().bg == Some(Color::Yellow))
            .expect("cursor on screen");
        assert_eq!(buf[(x, 1)].symbol(), "c");
    }

    #[test]
    fn peek_wraps_the_selection_over_the_source_view() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.toggle_peek();
        let screen = render(&mut app, 60, 16);
        assert!(screen.contains("peek: paragraph"), "{screen}");
        // the tail of the 200-column line is on screen, which is the point
        assert!(screen.contains("at the end."), "{screen}");
        assert!(app.geometry.peek_rows > 1, "text should have wrapped");
    }

    #[test]
    fn a_long_line_wraps_onto_the_rows_below_it() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        let screen = render(&mut app, 60, 16);
        assert!(!screen.contains('›'), "nothing runs off the edge: {screen}");
        assert!(
            screen.contains("at the end."),
            "the tail of the line should be on screen: {screen}"
        );
    }

    /// Every cluster of a wrapped line reaches the screen, and the row count matches `line_rows`. Wrapping packs whole clusters: a `ｶﾞ` split across rows would draw as two halves.
    ///
    /// The counter between clusters matters: a repeated cluster is a prefix of itself at every offset, so only text that says where it came from catches a skipped row.
    #[test]
    fn every_cluster_of_a_wrapped_halfwidth_katakana_line_reaches_the_screen() {
        // Long enough to fill the viewport at the widest pane swept, so a short
        // count is always dropped text and never the end of the document.
        let line: String = (0..500).map(|i| format!("ｶﾞ{i}")).collect();
        let doc = format!("{line}\n");
        // The source pane's content rows, as the renderer lays them out.
        let h = 20u16;
        let last_body_row = track_height(Rect::new(0, 0, 80, h));
        for w in 20u16..=80 {
            let mut app = App::open("kana.md".into(), &doc, Format::Markdown);
            app.pretty = true;
            app.cursor = Pos::new(1, 1);
            let buf = render_buf(&mut app, w, h);
            let body_x = 7u16; // one border column, then the six-cell gutter
            let body_w = w - body_x - 1;
            // A wide grapheme's continuation cell is a space, and this document
            // has no space of its own, so dropping them leaves only file bytes.
            let shown: String = (1..=last_body_row)
                .flat_map(|y| (body_x..body_x + body_w).map(move |x| (x, y)))
                .map(|p| buf[p].symbol())
                .collect::<String>()
                .replace(' ', "");
            assert!(
                line.starts_with(&shown),
                "width {w}: the screen is not a prefix of the line: {shown:?}"
            );
            let (rows, _) = app.line_rows(1);
            let expected: usize = rows
                .iter()
                .take(usize::from(last_body_row))
                .map(|r| {
                    line[crate::wrap::row_start(r)..crate::wrap::row_end(r)]
                        .chars()
                        .count()
                })
                .sum();
            assert!(
                expected >= usize::from(body_w - 1) * usize::from(last_body_row),
                "width {w}: rows hold only {expected} characters"
            );
            assert_eq!(
                shown.chars().count(),
                expected,
                "width {w}: {} characters on {last_body_row} rows of a {body_w}-cell body — \
                 a short count is text that never reached the terminal",
                shown.chars().count()
            );
            // Wrapping's promise: nothing runs off the edge, so nothing is
            // marked as running off it either.
            assert!(
                (1..=last_body_row).all(|y| buf[(w - 2, y)].symbol() != "›"),
                "width {w}: a wrapped row is marked truncated"
            );
        }
    }

    #[test]
    fn the_gutter_numbers_a_line_once_however_many_rows_it_takes() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        let screen = render(&mut app, 60, 16);
        let field = |l: &str| l.chars().skip(1).take(4).collect::<String>();
        let numbered = screen.lines().filter(|l| field(l) == "   3").count();
        assert_eq!(numbered, 1, "line 3 numbered {numbered} times: {screen}");
        // …and it did take more than one row, or this proves nothing.
        assert!(app.row_count(3) > 1, "line 3 did not wrap");
    }

    #[test]
    fn the_cursor_at_the_end_of_a_wrapped_line_is_drawn_on_its_own_row() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.goto_line_end();
        assert!(has_cursor(&render_buf(&mut app, 60, 16)));
        assert!(!render(&mut app, 60, 16).contains('›'));
    }

    /// Marks are byte ranges into a line and rows are byte windows into it, so
    /// rebasing one onto the other is where a wrapped selection would silently
    /// drift. The selected line is highlighted on every row it occupies.
    #[test]
    fn a_selection_stays_highlighted_across_the_rows_it_wraps_to() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.toggle_lines();
        let buf = render_buf(&mut app, 60, 16);
        let sel = Color::Indexed(238);
        let rows = (0..buf.area.height)
            .filter(|&y| (0..buf.area.width).any(|x| buf[(x, y)].style().bg == Some(sel)))
            .count();
        assert!(
            rows >= app.row_count(3) - 1,
            "selection covered {rows} rows of {}",
            app.row_count(3)
        );
    }

    /// Wrapping is a rendering decision. The JSON is computed from the source
    /// and must not notice.
    #[test]
    fn wrapping_does_not_reach_the_output_contract() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.toggle_lines();
        app.begin_comment();
        app.editor.set("note");
        app.commit_comment();

        render(&mut app, 60, 16);
        let wrapped = serde_json::to_string(&app.result()).unwrap();
        app.pretty = false;
        render(&mut app, 60, 16);
        assert_eq!(wrapped, serde_json::to_string(&app.result()).unwrap());
    }

    const TABLE_DOC: &str = "\
| id | description | ok |
|---|:---:|---|
| 1 | short | y |
| 22 | a much longer description | n |
";

    /// Checks the columns the terminal shows, not the ones `table.rs` computed. An arithmetic
    /// that disagrees with the renderer is what this catches.
    #[test]
    fn a_padded_table_puts_every_rows_pipes_in_the_same_screen_column() {
        let doc = "\
| id | name | ok |
|---|---|---|
| 1 | ｶﾞｶﾞｶﾞ | y |
| 22 | plain | n |
";
        let mut app = App::open("t.md".into(), doc, Format::Markdown);
        app.pretty = true;
        let (w, h) = (60u16, 16u16);
        let buf = render_buf(&mut app, w, h);
        let pipes = |y: u16| -> Vec<u16> {
            (7..w - 1)
                .filter(|&x| buf[(x, y)].symbol() == "|")
                .collect()
        };
        let want = pipes(1);
        assert_eq!(want.len(), 4, "the header row did not render four pipes");
        for y in 2..=4u16 {
            assert_eq!(
                pipes(y),
                want,
                "screen row {y} puts its pipes in different columns from the header's"
            );
        }
    }

    /// Columns stay source bytes, so the JSON must match with pretty on and off. The selection
    /// is inside a padded cell, where a pad-aware column would be off by the padding.
    #[test]
    fn alignment_does_not_reach_the_output_contract() {
        let mut app = App::open("t.md".into(), TABLE_DOC, Format::Markdown);
        // `-` narrows onto the cell under the cursor — the shortest one in the
        // widest column, so the one carrying the most padding.
        app.cursor = Pos::new(3, 7);
        app.contract();
        app.begin_comment();
        app.editor.set("note");
        app.commit_comment();
        assert_eq!(app.annotations[0].loc_of().original_text, " short ");

        render(&mut app, 60, 16);
        let pretty = serde_json::to_string(&app.result()).unwrap();
        app.pretty = false;
        render(&mut app, 60, 16);
        assert_eq!(pretty, serde_json::to_string(&app.result()).unwrap());
    }

    /// Cells of line 3 carrying the selection or the cursor. The cursor paints its own colour
    /// but sits inside the selection.
    fn highlighted(app: &mut App) -> Vec<u16> {
        let buf = render_buf(app, 60, 16);
        (0..buf.area.width)
            .filter(|&x| {
                matches!(
                    buf[(x, 3)].style().bg,
                    Some(Color::Indexed(238) | Color::Yellow)
                )
            })
            .collect()
    }

    #[test]
    fn padding_is_highlighted_with_its_cell_and_only_with_its_cell() {
        let mut app = App::open("t.md".into(), TABLE_DOC, Format::Markdown);
        app.cursor = Pos::new(3, 8);

        app.contract();
        assert_eq!(app.selection_kind(), "table-cell");
        let lit = highlighted(&mut app);
        assert_eq!(
            usize::from(lit[lit.len() - 1] - lit[0]) + 1,
            lit.len(),
            "highlight has a hole: {lit:?}"
        );
        assert_eq!(lit.len(), 27, "not the whole padded cell: {lit:?}");

        // One step in, onto the word itself: the gaps are the cell's, not the
        // word's, so the highlight is the word.
        app.contract();
        assert_eq!(app.selection_kind(), "text");
        assert_eq!(highlighted(&mut app).len(), "short".len());
    }

    /// The whole point, on a real screen: the pipes land in one column.
    #[test]
    fn an_aligned_table_reaches_the_screen() {
        let mut app = App::open("t.md".into(), TABLE_DOC, Format::Markdown);
        let screen = render(&mut app, 60, 16);
        // Character positions, not byte offsets: the gutter's selection bar is
        // three bytes wide and one cell, so bytes would say the rows disagree.
        let bars: Vec<Vec<usize>> = screen
            .lines()
            .filter(|l| l.matches('|').count() > 2)
            .map(|l| {
                l.chars()
                    .enumerate()
                    .filter(|&(_, c)| c == '|')
                    .map(|(i, _)| i)
                    .collect()
            })
            .collect();
        assert_eq!(bars.len(), 4, "{screen}");
        assert!(bars.windows(2).all(|w| w[0] == w[1]), "{screen}");

        // …and off, the screen is byte for byte the source again.
        app.pretty = false;
        let raw = render(&mut app, 60, 16);
        assert!(raw.contains("| 1 | short | y |"), "{raw}");
    }

    /// The overlay is inset, so markers under it would land in the strip of source still visible
    /// beside it.
    #[test]
    fn peek_suppresses_the_truncation_markers_underneath_it() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.pretty = false;
        app.cursor = Pos::new(3, 1);
        assert!(render(&mut app, 60, 16).contains('›'));
        app.toggle_peek();
        let screen = render(&mut app, 60, 16);
        assert!(!screen.contains('›'), "{screen}");
    }

    #[test]
    fn peek_scroll_is_clamped_to_the_rows_it_has() {
        let mut app = App::open("long.md".into(), &long_doc(), Format::Markdown);
        app.cursor = Pos::new(3, 1);
        app.toggle_peek();
        render(&mut app, 60, 16);
        for _ in 0..50 {
            app.scroll_peek(1);
        }
        assert_eq!(
            app.overlay,
            Overlay::Peek {
                scroll: app.geometry.peek_rows - 1
            }
        );
        for _ in 0..50 {
            app.scroll_peek(-1);
        }
        assert_eq!(app.overlay, Overlay::Peek { scroll: 0 });
    }

    #[test]
    fn peek_needs_something_to_peek_at() {
        let mut app = App::open("empty.md".into(), "", Format::Markdown);
        app.toggle_peek();
        assert_eq!(app.overlay, Overlay::None);
        render(&mut app, 60, 12);
    }

    /// The editor advertises `C-j` newline, so the pane must show the break.
    #[test]
    fn a_multi_line_comment_keeps_its_break_visible_in_the_pane() {
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.begin_comment();
        app.editor.set("one");
        app.editor.newline();
        for c in "two".chars() {
            app.editor.insert(c);
        }
        app.commit_comment();
        let screen = render(&mut app, 100, 24);
        assert!(screen.contains("one ⏎ two"), "{screen}");
    }

    #[test]
    fn segments_never_split_a_character() {
        let text = "Prüfen köde";
        // deliberately ask for a cut in the middle of "ü"
        let marks = [(3usize, 5usize, Style::default().bg(Color::Red))];
        let spans = segments(text, &marks, Style::default());
        let rebuilt: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(rebuilt, text);
    }

    #[test]
    fn segments_rebuild_the_line_exactly() {
        let text = "Use `parse_document` and more";
        for (a, b) in [(0, 3), (4, 20), (20, 29), (0, 29)] {
            let marks = [(a, b, Style::default().bg(Color::Blue))];
            let rebuilt: String = segments(text, &marks, Style::default())
                .iter()
                .map(|s| s.content.to_string())
                .collect();
            assert_eq!(rebuilt, text, "range {a}..{b}");
        }
    }

    /// Render with an anchor the caller keeps, as `main` does across frames. `render` starts
    /// every frame from a fresh anchor, so it never sees one outlive the width it was made at.
    fn render_kept(app: &mut App, scroll: &mut Anchor, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app, scroll)).unwrap();
        term.backend().buffer().clone()
    }

    /// `rows A-B/T` off the bottom border, if there is one.
    fn readout(buf: &ratatui::buffer::Buffer) -> Option<(usize, usize, usize)> {
        let border = bottom_border(buf);
        let rest = border.split("rows ").nth(1)?;
        let (range, total) = rest.split_once('/')?;
        let (a, b) = range.split_once('-')?;
        let total: String = total.chars().take_while(char::is_ascii_digit).collect();
        Some((a.parse().ok()?, b.parse().ok()?, total.parse().ok()?))
    }

    /// An anchor made at one width can point past its line's rows at another. Every other test
    /// renders from a fresh `Anchor`, so none of them could meet a stale one.
    #[test]
    fn widening_the_pane_never_leaves_the_anchor_below_its_line() {
        let src =
            "word ".repeat(300) + "\n" + &(0..50).map(|i| format!("l{i}\n")).collect::<String>();
        for narrow in [30u16, 40] {
            for wide in [80u16, 95, 120, 200] {
                let mut app = App::open("r.txt".into(), &src, Format::Plain);
                let mut scroll = Anchor::default();
                render_kept(&mut app, &mut scroll, narrow, 16);
                // Off the end of line 1 by a couple of rows: the anchor stays inside it while the cursor does not, so the cursor alone cannot pull the anchor back.
                while app.cursor.line < 3 {
                    app.move_row(1);
                    render_kept(&mut app, &mut scroll, narrow, 16);
                }
                assert!(
                    scroll.line == 1 && scroll.row > 10,
                    "setup: anchor not deep in line 1: {scroll:?}"
                );
                let buf = render_kept(&mut app, &mut scroll, wide, 16);
                assert!(
                    scroll.row < app.row_count(scroll.line),
                    "{narrow}->{wide}: anchor {scroll:?} past its line's {} rows",
                    app.row_count(scroll.line)
                );
                assert!(has_cursor(&buf), "{narrow}->{wide}: cursor off screen");
                let (a, b, total) = readout(&buf).expect("readout");
                assert!(
                    a <= b && b <= total,
                    "{narrow}->{wide}: rows {a}-{b}/{total}"
                );
            }
        }
    }

    fn bytes_wrapped(f: impl FnOnce()) -> usize {
        let before = crate::wrap::WRAPPED_BYTES.with(std::cell::Cell::get);
        f();
        crate::wrap::WRAPPED_BYTES.with(std::cell::Cell::get) - before
    }

    /// Stepping by row inside a wrapped line must not re-wrap the whole line each step. Bytes wrapped is the timing-free measure: one keypress inside the line should cost at most one wrap of it.
    #[test]
    fn moving_inside_a_long_line_does_not_rewrap_it_per_row() {
        let line = "word ".repeat(40_000);
        let src = format!("{line}\nnext\n");
        for w in [60u16, 95, 120] {
            let mut app = App::open("big.txt".into(), &src, Format::Plain);
            let mut scroll = Anchor::default();
            render_kept(&mut app, &mut scroll, w, 20);
            for _ in 0..50 {
                app.move_row(1);
            }
            render_kept(&mut app, &mut scroll, w, 20);
            assert_eq!(scroll.line, 1, "setup: left the long line at {w}");

            let n = bytes_wrapped(|| {
                for _ in 0..10 {
                    app.move_row(1);
                    render_kept(&mut app, &mut scroll, w, 20);
                }
                for _ in 0..10 {
                    app.move_row(-1);
                    render_kept(&mut app, &mut scroll, w, 20);
                }
                app.page(1, false);
                render_kept(&mut app, &mut scroll, w, 20);
                app.page(-1, true);
                render_kept(&mut app, &mut scroll, w, 20);
            });
            assert!(
                n <= line.len(),
                "width {w}: 22 keys re-wrapped {n} bytes, {}x the line",
                n / line.len()
            );
        }
    }

    fn cursor_cell(buf: &ratatui::buffer::Buffer) -> Option<String> {
        (0..buf.area.height).find_map(|y| {
            (0..buf.area.width)
                .find(|&x| buf[(x, y)].style().bg == Some(Color::Yellow))
                .map(|x| buf[(x, y)].symbol().to_string())
        })
    }

    /// ratatui drops graphemes holding a control character and obeys bidi overrides, so control characters draw as placeholders of their own byte length, and the cursor must land on the placeholder.
    #[test]
    fn the_cursor_is_visible_on_every_kind_of_control_character() {
        for (c, shown) in [
            ('\x07', "?"),
            ('\x1b', "?"),
            ('\x00', "?"),
            ('\x7f', "?"),
            ('\u{85}', "¿"),
            ('\u{9b}', "¿"),
            ('\u{202e}', "\u{fffd}"),
            ('\u{2066}', "\u{fffd}"),
            ('\u{200f}', "\u{fffd}"),
        ] {
            let src = format!("ab{c}cd\n");
            for pretty in [true, false] {
                for w in [30u16, 80, 120] {
                    let mut app = App::open("c.txt".into(), &src, Format::Plain);
                    if !pretty {
                        app.toggle_pretty();
                    }
                    app.cursor = Pos::new(1, 3);
                    let buf = render_buf(&mut app, w, 12);
                    assert_eq!(
                        cursor_cell(&buf).as_deref(),
                        Some(shown),
                        "{c:?} pretty={pretty} width {w}"
                    );
                    // The bytes after it stay where their byte column says.
                    let screen = render(&mut app, w, 12);
                    assert!(screen.contains(&format!("ab{shown}cd")), "{c:?}: {screen}");
                }
            }
        }
    }

    /// Raw mode's `›` means the line runs past the edge. A control character must be drawn in
    /// the cell it is measured in, or a line that fits gets a marker.
    #[test]
    fn a_control_character_is_drawn_in_the_cell_it_is_measured_in() {
        // Gutter 6 + borders 2: the body is 12 cells.
        let fits = format!("{}\x07\n", "x".repeat(11));
        let mut app = App::open("o.txt".into(), &fits, Format::Plain);
        app.toggle_pretty();
        let screen = render(&mut app, 20, 12);
        assert!(screen.contains("xxxxxxxxxxx?│"), "{screen}");
        assert!(!screen.contains('›'), "{screen}");

        let over = format!("{}\x07\n", "x".repeat(12));
        let mut app = App::open("o.txt".into(), &over, Format::Plain);
        app.toggle_pretty();
        let screen = render(&mut app, 20, 12);
        assert!(screen.contains("xxxxxxxxxxx›│"), "{screen}");
    }

    /// Table padding uses measured widths, so a control character must count as the cell it is
    /// drawn in.
    #[test]
    fn a_control_character_does_not_misalign_its_table_row() {
        let src = "| a | b |\n|---|---|\n| x\x07y | z |\n| long cell | q |\n| r\u{85}s | w |\n| m\u{202e}n | v |\n";
        for w in [40u16, 80, 120] {
            let mut app = App::open("t.md".into(), src, Format::Markdown);
            let buf = render_buf(&mut app, w, 16);
            let pipes = |needle: &str| -> Vec<u16> {
                let y = (0..buf.area.height)
                    .find(|&y| {
                        (0..buf.area.width)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                            .contains(needle)
                    })
                    .unwrap_or_else(|| panic!("no row with {needle:?}"));
                (8..buf.area.width - 1)
                    .filter(|&x| buf[(x, y)].symbol() == "|")
                    .collect()
            };
            let want = pipes("long cell");
            assert_eq!(pipes("x?y"), want, "BEL row at {w}");
            assert_eq!(pipes("r¿s"), want, "C1 row at {w}");
            assert_eq!(pipes("m\u{fffd}n"), want, "bidi row at {w}");
        }
    }

    /// Each emoji sequence is one cluster, and a wrapped run of them must keep every one.
    #[test]
    fn every_emoji_sequence_of_a_wrapped_line_reaches_the_screen() {
        for unit in ["✔\u{FE0F}", "1\u{FE0F}\u{20E3}"] {
            // The cursor goes on the line above: it is a mark of its own, and this
            // is about the wrap, not about how the cursor cuts a cluster.
            let doc = format!("x\n{}\n", unit.repeat(12));
            // Gutter 6 + borders 2, so body widths 6, 7, 12 and 23.
            for w in [14u16, 15, 20, 31] {
                let mut app = App::open("e.txt".into(), &doc, Format::Plain);
                let buf = render_buf(&mut app, w, 20);
                let shown = (0..buf.area.height)
                    .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
                    .filter(|&p| buf[p].symbol() == unit)
                    .count();
                assert_eq!(shown, 12, "{unit:?} at width {w}");
            }
        }
    }

    #[test]
    fn the_cursor_covers_the_whole_emoji_sequence_it_sits_on() {
        for unit in ["✔\u{FE0F}", "1\u{FE0F}\u{20E3}", "e\u{301}"] {
            let doc = format!("{}\n", unit.repeat(4));
            for pretty in [true, false] {
                for w in [20u16, 80, 120] {
                    let mut app = App::open("e.txt".into(), &doc, Format::Plain);
                    if !pretty {
                        app.toggle_pretty();
                    }
                    for k in 0..4 {
                        app.cursor = Pos::new(1, 1 + k * unit.len());
                        let buf = render_buf(&mut app, w, 12);
                        assert_eq!(
                            cursor_cell(&buf).as_deref(),
                            Some(unit),
                            "{unit:?} #{k} pretty={pretty} width {w}"
                        );
                    }
                }
            }
        }
    }

    /// A wide character that ratatui cannot draw in its row is dropped, leaving only the row's
    /// `›`. If the cursor is on it, the marker must carry the cursor. Two shapes:
    ///
    /// - a one-cell body: `wrap_line` gives each wide character a row of its own, and a cursor
    ///   at column 0 is never "past the edge" by the cells-before test;
    /// - raw mode, a wide character straddling the last column: it does not fit whole, so it is
    ///   not drawn, though it is not past the edge.
    ///
    /// The other overflow tests use one-cell characters, where the two conditions coincide.
    #[test]
    fn the_cursor_on_a_wide_character_that_does_not_fit_is_still_on_screen() {
        for pretty in [true, false] {
            // Gutter 6 + borders 2: a 9-column terminal has a one-cell body.
            let mut app = App::open("w.txt".into(), "日本\n", Format::Plain);
            if !pretty {
                app.toggle_pretty();
            }
            app.cursor = Pos::new(1, 1);
            let buf = render_buf(&mut app, 9, 12);
            assert_eq!(cursor_cell(&buf).as_deref(), Some("›"), "pretty={pretty}");
        }
        // Raw, body 12: eleven cells fit, and `日` would need the 12th and 13th.
        for w in [20u16, 21] {
            let body = usize::from(w) - 8;
            let line = format!("{}日x\n", "x".repeat(body - 1));
            let mut app = App::open("w.txt".into(), &line, Format::Plain);
            app.toggle_pretty();
            app.cursor = Pos::new(1, body);
            let buf = render_buf(&mut app, w, 12);
            assert_eq!(cursor_cell(&buf).as_deref(), Some("›"), "width {w}");
            // And one to the left, which is drawn, keeps a real cursor cell.
            app.cursor = Pos::new(1, body - 1);
            let buf = render_buf(&mut app, w, 12);
            assert_eq!(cursor_cell(&buf).as_deref(), Some("x"), "width {w}");
        }
    }

    fn footer_row(buf: &ratatui::buffer::Buffer) -> String {
        let y = buf.area.height - 1;
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    /// The selection statuses are longer than the field's default width. They must reach the
    /// footer whole.
    #[test]
    fn the_selection_status_reaches_the_footer_whole() {
        for (toggle, want) in [
            (App::toggle_blocks as fn(&mut App), "blocks — J/K extends"),
            (App::toggle_lines, "lines — j/k extends"),
        ] {
            for w in [80u16, 95, 120] {
                let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
                toggle(&mut app);
                assert_eq!(app.status, want);
                let row = footer_row(&render_buf(&mut app, w, 24));
                assert!(row.contains(want), "width {w}: {row:?}");
            }
        }
    }

    /// A status longer than the field uses the columns the rung leaves free, and marks a cut
    /// with `…` when even that is not enough. Never a silent cut, never at the cost of a rung.
    #[test]
    fn a_long_status_grows_into_spare_columns_and_marks_a_cut() {
        let long = "paragraph L12345:1000-2000 plus a tail";
        for w in [80u16, 95, 120, 200] {
            let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
            let bare = footer_row(&render_buf(&mut app, w, 24));
            app.status = long.into();
            let row = footer_row(&render_buf(&mut app, w, 24));
            let rung = |r: &str| KEYS.iter().position(|k| r.contains(k));
            assert_eq!(rung(&row), rung(&bare), "width {w}: the status cost a rung");
            if row.contains(long) {
                continue;
            }
            assert!(
                row.trim_end().ends_with('…'),
                "width {w}: silent cut {row:?}"
            );
            assert!(row.contains("paragraph L12345"), "width {w}: {row:?}");
        }
        let mut app = App::open("PLAN.md".into(), DOC, Format::Markdown);
        app.status = long.into();
        let row = footer_row(&render_buf(&mut app, 120, 24));
        assert!(row.contains(long), "120 has the room: {row:?}");
    }

    #[test]
    fn ellipsize_cuts_by_cells_and_marks_the_cut() {
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("abcdefghij", 5), "abcd…");
        assert_eq!(ellipsize("日本語テキスト", 5), "日本…");
        assert_eq!(ellipsize("abc", 0), "");
    }

    /// Each column ends in a space, and an over-long block kind is cut with `…`, so the kind and
    /// the comment never run together.
    #[test]
    fn the_annotation_columns_never_run_into_the_comment() {
        let src = "- one\n- two\n\nL1234 is far away\n";
        let mut app = App::open("l.md".into(), src, Format::Markdown);
        app.toggle_blocks();
        app.move_block(1);
        app.begin_comment();
        app.editor.set("merge these bullets");
        app.commit_comment();
        assert_eq!(
            app.annotations[0].loc_of().block_kind,
            "list-item..list-item"
        );
        for w in [80u16, 95, 120] {
            let rows = annotation_rows(&render_buf(&mut app, w, 24));
            assert!(
                rows.iter()
                    .any(|r| r.contains("list-item..l… merge these bullets")),
                "width {w}: {rows:?}"
            );
        }
    }

    fn source_rows(buf: &ratatui::buffer::Buffer) -> u16 {
        (1..buf.area.height)
            .find(|&y| buf[(0, y)].symbol() == "└")
            .map_or(0, |y| y - 1)
    }

    /// Short terminals give their rows to the source: the annotations pane is dropped and the
    /// source keeps `h - 3` rows.
    #[test]
    fn a_short_terminal_gives_its_rows_to_the_source_not_the_annotations() {
        for h in [6u16, 8, 10, 11] {
            let mut app = annotated(2);
            let buf = render_buf(&mut app, 80, h);
            assert_eq!(source_rows(&buf), h - 3, "height {h}");
            let screen = render(&mut app, 80, h);
            assert!(!screen.contains("┌ annotations"), "height {h}: {screen}");
        }
    }

    /// The pane is as tall as its list, up to four rows, so the `5-8/8` window holds.
    #[test]
    fn the_annotations_pane_is_as_tall_as_its_list_up_to_four_rows() {
        for h in [12u16, 16, 24] {
            for (n, rows) in [(0usize, 1u16), (1, 1), (2, 2), (3, 3), (4, 4), (8, 4)] {
                let mut app = if n == 0 {
                    App::open("b.md".into(), &para_doc(12), Format::Markdown)
                } else {
                    annotated(n)
                };
                let buf = render_buf(&mut app, 80, h);
                let pane = annotations_area(&buf);
                assert_eq!(pane.height, rows + 2, "{n} annotations at height {h}");
                // Header, pane, footer and the source's two borders: the source
                // gets everything else.
                assert_eq!(source_rows(&buf), h - pane.height - 1 - 2, "height {h}");
            }
        }
    }

    /// Singular forms: the title must say `1 annotation`, `1 line` and `1 unit`. No other title
    /// test has a one-line file or a count of one.
    #[test]
    fn the_title_counts_one_of_a_thing_in_the_singular() {
        let mut app = App::open("one.md".into(), "just one line\n", Format::Markdown);
        app.begin_comment();
        app.editor.set("first");
        app.commit_comment();
        for w in [80u16, 120] {
            let screen = render(&mut app, w, 24);
            assert!(
                screen.contains(" 1 line · 1 unit · 1 annotation · one.md"),
                "width {w}: {screen}"
            );
        }
        app.annotations.clear();
        let screen = render(&mut app, 120, 24);
        assert!(screen.contains("· 0 annotations ·"), "{screen}");
    }
}
