//! Rendering. The screen shows raw source lines with a gutter; structure is
//! expressed purely through highlighting, so there is no rendered->source
//! mapping to get wrong.
//!
//! Selections can start and end mid-line, so each rendered line is cut into
//! styled segments at the union of the selection and cursor boundaries. All
//! cuts land on character boundaries — the columns coming out of comrak are
//! byte offsets, and slicing a multi-byte character in half panics.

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
    // The comment box grows with the comment, up to a point.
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

/// Terminals shorter than this get no annotations pane at all.
const ANNOTATIONS_MIN_SCREEN: u16 = 12;

/// Rows the annotations pane takes, borders included: one content row per
/// annotation up to four, one for the "no annotations yet" hint, and none at
/// all on a terminal under `ANNOTATIONS_MIN_SCREEN` rows.
///
/// It was a fixed six. On a ten-row terminal that left the source pane —
/// the thing being reviewed — one content row, while the pane under it spent
/// four rows on a single hint line and three blanks. Four rows is still the
/// cap, so a long list keeps its `annotations 5-8/8` window and count; what
/// changed is that a short list stops reserving rows it has nothing to put in,
/// and a screen too short for both gives up the list, which `]`/`[` and the
/// gutter dots still reach, rather than the source.
fn annotations_height(n: usize, screen_h: u16) -> u16 {
    if screen_h < ANNOTATIONS_MIN_SCREEN {
        return 0;
    }
    u16::try_from(n.clamp(1, 4)).unwrap_or(4) + 2
}

/// Colours for the markdown syntax tags produced by `highlight`.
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

/// Cut `text` into styled segments. Later marks win over earlier ones, and
/// every cut is forced onto a character boundary.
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

/// Line-number field floor. The gutter is this plus two cells: the annotation
/// dot and the selection bar.
const LINENO_MIN: usize = 4;

/// Cells the terminal will draw `row` in.
///
/// Deliberately not `Line::width()`, which is the sum of `Span::width()` and so
/// is `cells_claimed` — the measure that decides how big an *area* is. A row
/// gets no say in the size of the body pane; it is laid into it by
/// `LineTruncator`, which advances by `cell_width` a grapheme at a time. Summing
/// per span is the same arithmetic the truncator does, and it stays the same
/// number when a cursor or selection mark splits a cluster into two spans: the
/// column `cell_width` adds is charged per halfwidth sound mark, not per pair.
fn row_cells_drawn(row: &Line) -> usize {
    row.spans.iter().map(|s| cells_drawn(&s.content)).sum()
}

/// Byte index of the cursor within `text`, floored onto a character boundary.
/// `App::snap` normally guarantees this, but tests assign `cursor` directly and
/// slicing mid-character panics.
fn cursor_byte(app: &App, text: &str) -> usize {
    let mut i = app.cursor.col.saturating_sub(1).min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The style of the byte at `byte`, by the same later-wins rule `segments`
/// uses. Alignment padding is in no file and so has no style of its own; it
/// takes the one from the byte it was inserted after, which is what keeps a
/// selected cell one continuous block instead of stitching at every column.
fn style_at(marks: &[(usize, usize, Style)], byte: usize) -> Style {
    marks
        .iter()
        .rev()
        .find(|&&(a, b, _)| byte >= a && byte < b)
        .map_or_else(Style::default, |&(_, _, st)| st)
}

/// The nearest byte the rows actually render, at or before `b`, falling forward
/// when nothing precedes it — **except when the rows render nothing at all**,
/// where it returns `b` unchanged and the promise in that first sentence is not
/// kept. See the last paragraph: that case is covered elsewhere, not here.
///
/// Rows are windows into the line but not a cover of it: `wrap_line` leaves the
/// space it broke at, and any trailing run of spaces, outside every row so they
/// overhang the edge instead of taking a row of their own. A mark on one of
/// those bytes clips against every piece and survives on none. For syntax that
/// is invisible and harmless — the byte is a space. For the cursor it means no
/// cell on the screen carries the cursor style at all, and neither overflow
/// safety net fires, because the row is neither empty nor over-width.
///
/// **The empty line is the hole in that, and so is the all-space line in pretty
/// mode.** Both come back as one row whose only piece is the zero-width
/// `Src(0, 0)`: an empty line has nothing to render, and pretty mode's wrapper
/// leaves `"   "` entirely outside its rows, the same way it leaves any other
/// trailing run of spaces. (Raw mode gives `Src(0, 3)` for that line, so only
/// the empty case is a hole there.) Nothing then contains `b`, but `e <= b`
/// *does* match — `0 <= 0` — so the middle branch takes `end = 0`, steps back to
/// **byte 0**, and returns a byte no row renders. So does the fall-forward, and
/// so would `unwrap_or(b)`: every route out is uncovered, and the first line of
/// this doc is a promise this function cannot keep here.
///
/// A caller reading only this function would conclude the cursor vanishes on
/// every blank line. It does not, and the reason is not in this function: it is
/// the `spans.is_empty() && on_cursor_line` net in `draw_source`, ~200 lines
/// down, which paints one cursor cell whenever a row produced no spans at all.
/// That net is the entire guarantee for blank lines — narrow it or move it and
/// the cursor disappears on every one of them, with nothing here to say so.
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
        // `end` is one past the last rendered byte; step back onto its character
        // so the cursor shows on the last thing the row draws.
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

/// How a control or bidi character's placeholder is drawn. See
/// `wrap::placeholder`.
fn placeholder_style() -> Style {
    Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::REVERSED)
}

/// Syntax first, then selection, then the cursor: later marks win, so
/// highlighting never hides where you are or what you have chosen.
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

    // A placeholder is not what the file says, so it must not read as if it
    // were: dimmed and reversed, a tile rather than a character. Before the
    // selection and the cursor, which still win over it.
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
        // One grapheme cluster, not one char — the rule `draw_input` already
        // follows for the comment caret. A span is segmented on its own, so a
        // cursor mark ending after `✔` hands ratatui `✔` and `\u{FE0F}…` as two
        // clusters: the check mark draws one cell narrow and the selector
        // attaches to nothing.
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

    // The gutter is its own column. Nothing that happens to the body — running
    // off the edge, or one day scrolling sideways — can push the line number,
    // the annotation dot or the selection bar off the screen with it.
    let lineno_w = app.doc().lines.len().to_string().len().max(LINENO_MIN);
    let gutter_w = u16::try_from(lineno_w + 2)
        .unwrap_or(6)
        .min(inner.width.saturating_sub(1));
    let cols = Layout::horizontal([Constraint::Length(gutter_w), Constraint::Min(0)]).split(inner);
    let (gutter_area, body_area) = (cols[0], cols[1]);
    let body_w = usize::from(body_area.width);

    // Published before anything reads row space: `line_rows` wraps to this, so
    // the anchor, the cursor row and the paging step are all computed against
    // the width actually on screen this frame.
    app.geometry.body_width = std::num::NonZeroUsize::new(body_w);
    keep_cursor_visible(app, scroll, viewport);

    // Rendered here rather than at the top of the function: the bottom border
    // carries a readout of where the viewport is, and neither the width the
    // rows were measured at nor the anchor it reports is settled until the two
    // lines above have run. Borders and body do not overlap, so the order the
    // two are painted in is free.
    f.render_widget(
        scroll_readout(app, *scroll, viewport, area.width, block),
        area,
    );

    let mut gutter: Vec<Line> = Vec::with_capacity(viewport);
    let mut body: Vec<Line> = Vec::with_capacity(viewport);
    // Rows whose line runs past the right edge, and the colour to say so in.
    // Always empty while wrapping: nothing runs past the edge.
    let mut overflow: Vec<(usize, Style)> = Vec::new();

    let mut lineno = scroll.line;
    let mut idx = 0usize;
    while idx < viewport && lineno <= app.doc().lines.len() {
        // One space per tab, not a tab stop. ratatui drops control characters
        // outright, so a tab used to vanish and shift every column after it left
        // by one. A single space is one byte for one cell, which keeps the byte
        // column the screen shows identical to the byte column that goes in the
        // JSON — worth more here than visually correct indentation. Every other
        // control character gets a placeholder of its own byte length for the
        // same reason; see `wrap::placeholder`.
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
            // The number and the dot mark the line, so they go on its first row
            // only — repeated, they would read as separate lines. The selection
            // bar marks every row: the line is still selected halfway down it.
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
                // The dot used to trail the text, which made it the first thing
                // truncated — an annotation you could not see you had made.
                //
                // One cell, three states — not three columns. They are mutually
                // exclusive by construction: `open_question_on` and
                // `open_step_on` both go false the moment the line carries an
                // annotation, and a step defers to a question on its own line.
                // So this cell decodes a state, it does not resolve a collision
                // — the track is where marks collide, and there the ranking runs
                // the other way. The fringe is a worklist that drains: `▸` and
                // `?` both become `●`. All three glyphs are single-width, which
                // the fixed two-cell layout depends on. Head row only, for the
                // same reason the number is: repeated down a wrapped line it
                // would read as several questions.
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
            // Alignment padding is the only thing here that is not in the file,
            // and it is inserted between bytes rather than over them — so the
            // source pieces are still windows into the line and marks still
            // rebase by clipping.
            for piece in pieces {
                match *piece {
                    Piece::Src(s, e) => {
                        // Marks are byte ranges into the whole line; a piece is
                        // a byte window into it. Clip to the window, then shift
                        // into it — the partition property is what makes this
                        // exact.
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
            // `row_cells_drawn`, not `Line::width()`: both of the decisions
            // below are about what the pane will hold, and the pane is cut by
            // `LineTruncator`, which advances by `cell_width`. `Line::width()`
            // is `cells_claimed` — see the rule in `wrap`'s module doc.
            if row_cells_drawn(&row) > body_w {
                // A cursor past the edge leaves no cursor cell on screen at all.
                // The marker takes the cursor's colour in that case, so the screen
                // still says where you are — `w`/`b`, `0` and `z` get you back to it.
                //
                // "Past the edge" is where the cursor's cluster *ends*, measured
                // from the start of this row. ratatui drops a cluster that does
                // not fit whole, so a wide character straddling the last column
                // is as gone as one beyond it — and in pretty mode the only row
                // that can overflow is one wide character in a pane narrower
                // than it, where the cursor starts at column 0 and was never
                // counted as past anything.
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

    // Overlaid afterwards: the marker replaces whatever the truncated line left
    // in the last cell, which is precisely the character it is warning about.
    //
    // Not while the peek overlay is up. The overlay is inset, so the markers
    // land beside it in the sliver of source still showing — a `›` with no line
    // attached to it, which is the exact ambiguity the marker exists to remove.
    if body_w > 0 && !matches!(app.overlay, Overlay::Peek { .. }) {
        let x = body_area.right() - 1;
        for (idx, style) in overflow {
            let Ok(dy) = u16::try_from(idx) else { continue };
            let y = body_area.y + dy;
            if y < body_area.bottom() {
                let buf = f.buffer_mut();
                // A double-width grapheme covering the last two body columns
                // lives at `x - 1`, with `x` as its continuation cell. Writing
                // the marker into `x` alone leaves a wide cell followed by a
                // non-blank one — the state ratatui documents as ill-formed —
                // and `Buffer::diff` skips whatever follows a wide symbol, so
                // the marker would reach the front buffer and never the
                // terminal. Blank the lead cell and both survive.
                //
                // It is `Cell::cell_width` that has to answer "is this wide?",
                // because that is the function `Buffer::diff` itself asks. It
                // is not `wrap::cells_claimed`: `cells_claimed` is plain `unicode-width`, while
                // `cell_width` adds one column per halfwidth katakana dakuten
                // (U+FF9E/U+FF9F), which `unicode-width` calls zero-width and
                // terminals draw as a column of its own. `cells_claimed("ｶﾞ")` is 1 and
                // `"ｶﾞ".cell_width()` is 2, so the old guard left every such
                // line unblanked and the marker was dropped by `diff`. Asking
                // the `Cell` rather than its symbol also honours a
                // `CellDiffOption::ForcedWidth`, which is what `diff` skips by
                // when one is set.
                //
                // Note what the blanking costs: the character it replaces
                // *fitted*. Two columns cannot hold a two-cell glyph and a
                // one-cell marker both, so raw mode's promise that every body
                // cell is a byte of the file gives way here to saying that the
                // line continues. Moving the marker to `x - 1` instead would
                // destroy the same character and pull the marker off the edge.
                if x > body_area.x && buf[(x - 1, y)].cell_width() > 1 {
                    buf[(x - 1, y)].set_symbol(" ");
                }
                buf[(x, y)].set_symbol("›").set_style(style);
            }
        }
    }

    draw_scrollbar(f, area, app, *scroll);
}

/// `block` with the viewport's position added to its bottom border, where there
/// is a document to have a position in and room on the border to say it.
///
/// `{first}-{last}/{total}` is the format the peek overlay already uses for the
/// same question, so the app answers "what part of this am I looking at" the
/// same way twice. Labelled `rows`, and the label is not decoration: the top
/// border says `5959 lines`, which in pretty mode is a different number
/// entirely — 9,084 on the corpus file — and two unlabelled totals on one
/// border is a puzzle rather than a readout. It is also the number the
/// scrollbar is drawn from, so the two agree by construction.
///
/// This is what the bar cannot say. A track cell is hundreds of rows, so the
/// thumb touches the bottom for the whole last screenful; only the readout
/// distinguishes "nearly at the end" from "at the end".
///
/// Nothing when the document fits — the same rule the bar follows, for the same
/// reason — and nothing when the border is too short to hold it, measured with
/// `cells_claimed` because a title's `Rect` is sized by `Line::width()`. See
/// the rule in `wrap`'s module doc.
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

/// Which cell of a `h`-cell track the document's row `row` falls in.
///
/// The one mapping the thumb and — later — anything else painted on the track
/// go through, so two things about the same row can never disagree about which
/// cell they belong on. Rounds down, so cell `c` holds the rows
/// `[c * total / h, (c + 1) * total / h)`.
///
/// The last row maps to the last cell, so a thumb that reaches the bottom of
/// the track means the last row of the document is on screen. The converse is
/// not exact and cannot be: a cell is `total / h` rows tall, so the thumb also
/// touches bottom for the screenful before the end. A bar cannot distinguish
/// "nearly there" from "there" inside one cell — the readout beside it can,
/// which is what the readout is for.
fn track_cell(row: usize, total: usize, h: usize) -> usize {
    debug_assert!(h > 0 && total > 0, "empty track or empty document");
    row.saturating_mul(h)
        .checked_div(total)
        .unwrap_or(0)
        .min(h.saturating_sub(1))
}

/// The source pane's right border, doubling as a scrollbar.
///
/// The border column is free: the gutter and the body are laid inside
/// `block.inner(area)`, and the overflow markers stop one column short of it at
/// `body_area.right() - 1`. The track is therefore the border itself — the
/// `│` the block already drew — with a thumb painted over the rows in view.
///
/// **Rows, not lines.** Wrapping is on by default and 16% of the lines in the
/// corpus wrap; one of them takes 2,476 rows. A bar measured in lines does not
/// move at all while you scroll through that line — reintroducing, on the
/// vertical axis, exactly the "is this scrolled or is it not" ambiguity the
/// overflow marker exists to remove. `App::total_rows` and `App::row_of` are
/// what make the honest version affordable; see `RowIndex`.
///
/// Nothing at all when the document fits: a full-height thumb says "there is a
/// scrollbar and it is not doing anything", which is one more thing on screen
/// than the pane needs. The peek overlay is inset two columns and never reaches
/// this one, so the bar stays up underneath it and keeps meaning what it says.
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
        // A cell can have to say two things at once, and layering them is the
        // only answer that keeps both. Painting the mark *over* the thumb loses
        // the position outright whenever they meet — and on a large file they
        // meet constantly, because the thumb is one cell and you are standing
        // on the mark you have just made. Painting the thumb over the mark
        // loses the mark, which is worse: a one-cell thumb covers `total / h`
        // rows, 400-odd on the corpus file, of which the pane shows twenty.
        //
        // So the glyph says what is there and the background says whether it is
        // on screen, the same layering `line_marks` does one pane over, in the
        // same grey the selection uses for "this is the part you mean".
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

/// What each track cell has a mark for, if anything.
///
/// The same set `[`/`]` walks, in the same glyphs and colours the gutter uses
/// for it — and literally the same table, [`mark_glyph`], because a track that
/// paints its own idea of a mark sends you looking for a stop the gutter never
/// shows. A magenta `●` where you have annotated, a cyan `?` where the document
/// asks something you have not answered, a green `▸` at a step of a numbered
/// plan you have not commented on. The gutter says that about the twenty lines
/// on screen; the track says it about the whole file, which turns the fringe
/// from a worklist you discover by pressing `]` into one whose shape you can see
/// before you start.
///
/// A cell is many rows, so marks collide, and here **outstanding work wins**:
/// question over step over annotation. The dot is work already done and the
/// other two are work outstanding, and a track that hides the outstanding ones
/// behind the finished one is a worklist that looks shorter than it is. Note
/// that this is the reverse of the gutter’s ordering, which is not a
/// disagreement: the gutter decodes one line’s single state, this picks
/// between several lines’ marks that landed in one cell.
/// Glyph and colour for a mark kind — the one table the gutter and the track
/// both read.
///
/// Defaulted rather than matched exhaustively on purpose: a fourth kind of mark
/// arrives on screen as a dot to be explained, never as a blank cell that reads
/// as a broken ring.
fn mark_glyph(kind: &str) -> (&'static str, Color) {
    match kind {
        "question" => ("?", Color::Cyan),
        "step" => ("▸", Color::Green),
        _ => ("●", Color::Magenta),
    }
}

/// Which of a line’s three mutually exclusive mark states holds, if any.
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

/// The selection readout goes first: it is the only field that changes on every
/// keypress, and a long path used to push it off the end of the border
/// entirely. The path is last and shortened to whatever is left, because a
/// truncated path is still recognisable and a missing selection is not.
///
/// The title's slot is `width - 2`, the run of top border between the two
/// corners — never `width`. What the path may spend is that slot less the fixed
/// prefix and less the trailing pad space, which is the `+ 3` below.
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

/// `1 annotation`, `2 annotations`, `0 annotations`. Every noun the title
/// counts takes a plain `s`.
fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// Keep the tail of an over-long path — the file name is what identifies it,
/// the directory prefix is what makes it too long.
///
/// `max` is terminal cells, so the path is measured in cells too. Counting
/// characters under-counts a wide-character path by one per wide character, and
/// the title then overran the border and was truncated by ratatui from the
/// *right* — cutting away the file name this function exists to keep, with no
/// ellipsis to say it had happened.
///
/// The cut walks **grapheme clusters** and measures the retained tail **whole**,
/// with the same `cells_claimed` the caller applies to the finished title. Neither half
/// of that is decoration:
///
/// - `cells_claimed` reads sequences, so a per-character sum is a different number.
///   `"✔\u{FE0F}"` and `"1\u{FE0F}\u{20E3}"` are two cells each as a string and
///   one summed per char; `"👩‍👩‍👧‍👦"` is two as a string and eight summed. The
///   under-counting kind is the same overrun this function exists to prevent,
///   reached through VS16 instead of through East-Asian-Wide.
/// - a `char` boundary inside a cluster is not a place to cut. Splitting
///   `"日\u{301}ab"` after `日` leaves the combining acute to attach to the
///   ellipsis that gets prepended, so the cut mark comes out as `…́`.
///
/// `cells_claimed`, not `str::cell_width`, because a block title is measured twice and
/// the *outer* of the two is `cells_claimed`. `Block::render_left_titles` sizes the
/// title's `Rect` at `Line::width()` — plain `unicode-width`, the same function
/// `cells_claimed` is — and only inside that rect does the span loop advance by
/// `cell_width`. So `cells_claimed` is what decides whether the whole title gets a rect
/// to live in, and being stricter than it buys nothing: the one string where
/// the two disagree, halfwidth katakana plus dakuten, is clipped by ratatui
/// whatever budget it is given, because the rect it is handed is derived from
/// the title itself and is a column short per pair.
fn shorten_path(path: &str, max: usize) -> String {
    if cells_claimed(path) <= max {
        return path.to_string();
    }
    // One column goes to the ellipsis that marks the cut. With no column at all
    // there is nothing to say: an ellipsis at `max == 0` is one cell more than
    // the slot holds, and what it would cost is the title's trailing pad space.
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

/// Scroll so the cursor's *row* is on screen. Every path is O(viewport): the
/// anchor is walked, never indexed, so no part of this is proportional to the
/// document or to the height of the line the cursor happens to be on.
fn keep_cursor_visible(app: &App, scroll: &mut Anchor, viewport: usize) {
    if viewport == 0 {
        return;
    }
    // The anchor was produced at last frame's width, and a row index means
    // nothing at another one. Widen the pane and a line that took 80 rows takes
    // eight, but an anchor on its row 74 survived: the loop below walks from it
    // and never meets the cursor, the body skipped the line entirely, and the
    // readout said `rows 75-58/58`. The line is still the right place to be, so
    // keep it and clamp the row onto what the line has now.
    scroll.row = scroll.row.min(app.row_count(scroll.line) - 1);
    let cur = Anchor {
        line: app.cursor.line,
        row: app.cursor_row(),
    };

    if (cur.line, cur.row) < (scroll.line, scroll.row) {
        // Above the fold: the cursor's row becomes the top row.
        *scroll = cur;
    } else if cur.line >= scroll.line + viewport {
        // Far below. Counting rows down from the old anchor could be a million
        // of them after `G`; walking back up from the cursor is bounded.
        *scroll = app.walk_rows(cur, viewport - 1, false);
    } else {
        // Near enough to count, but a single tall line between the two can
        // still be thousands of rows — so stop counting once it cannot matter.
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

    // No blank rows under the last line: the top can go no further than a
    // viewport short of the document's final row.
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

/// The comment editor's first-row prompt. Continuation rows draw two spaces, so
/// two cells is what every row of the box spends before its text either way.
const PROMPT: &str = "> ";

/// The horizontal scroll that leaves the caret grapheme wholly on screen.
///
/// `prompt` and `before` are everything the row draws to the left of the caret;
/// `caret` is the grapheme under it, empty when the caret sits past the end of
/// the line and a space is drawn instead. Two properties of ratatui's
/// `LineTruncator` decide the answer, and neither of them is about the caret's
/// left cell:
///
/// - a grapheme that does not fit whole is not half-drawn. The truncator
///   `break`s out of the line, so a two-cell caret placed in the last column is
///   not clipped to one column — it is dropped, along with everything after it.
///   The caret's *right* cell has to be inside the pane too.
/// - `trim_offset` skips whole graphemes, so an offset landing inside a wide one
///   is rounded **down** and the row is drawn one cell to the right of where it
///   was asked for. Rounding **up** to an offset the truncator can reach is what
///   keeps the arithmetic here and the arithmetic on screen the same one.
///
/// Widths come from `str::cell_width`, not `wrap::cells_claimed`, for the reason
/// `cac34c1` gives: they disagree by one column per halfwidth katakana dakuten,
/// and only the former is what ratatui lays the row out with.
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

    // `Editor::rows` splits on `\n` only, so a comment typed without `C-j` is
    // always exactly one row however long it grows. With no wrap and no scroll
    // the paragraph was simply clipped at the border, and the caret — a styled
    // cell like any other — was clipped with it: everything typed past the edge
    // happened blind, with nothing on screen to say where the insertion point
    // was. The source view has a marker for exactly this; the comment box had
    // nothing. Scrolling rather than wrapping because the box's height is
    // computed from `rows().len()`, so a wrapped line would overflow it
    // vertically and be clipped again, one axis over.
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

    // The same argument one axis over, and the axis the box loses rows on for
    // two independent reasons: `draw` caps its height at eight rows, and
    // `Layout::vertical` squeezes it below even that when the pane is short —
    // seven rows already do not fit an eighteen-row terminal. Either way
    // `rows()` outruns `area`, and the row that goes missing is the last one,
    // which is the one being typed on. `area.height` rather than the cap,
    // because only the area knows which of the two did the cutting.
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
                // Draw the caret as a cell so it is visible on any terminal,
                // including one sitting past the end of the line. One *grapheme
                // cluster*, not one char: a char stops after the first codepoint
                // of a ZWJ sequence or of a base plus a combining mark, which
                // both styles half a glyph and — because a span is segmented on
                // its own — hands ratatui two clusters where the text has one,
                // changing what the row is as wide as.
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

/// Centre a rect inside `area`, inset by `dx`/`dy` on each side.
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

/// The selection, wrapped, over the source view. Read-only: it answers "what
/// did I actually select" for a block whose lines run off the edge, without
/// touching the cursor or the one-line-per-row mapping underneath.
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

/// Whether the cursor is inside `i`'s lines — what the `▸` marker points at.
fn annotation_here(app: &App, i: usize) -> bool {
    app.annotations
        .get(i)
        .is_some_and(|a| a.covers_line(app.cursor.line))
}

/// Which entry the pane must keep on screen, and the window that does it.
///
/// The pane is four content rows and the list is not scrollable, so a fifth
/// annotation used to fall off the bottom with nothing to say it had: the
/// count in the footer went to five and the list still ended at four, and the
/// `▸` marker pointed at an entry that was not there. `STATUS.md` recorded
/// that the pane does not scroll; what it did not record is that the pane did
/// not admit it.
///
/// The entry to keep is the one the marker is on. Failing that — the cursor is
/// somewhere unannotated — it is the last one, because the pane is a log and
/// the useful end of a log is the newest entry. That is also the one just
/// written, though `commit_comment` leaves the cursor on it and so reaches it
/// by the first rule.
///
/// The window ends on that entry, the same arithmetic `draw_input` uses for the
/// row being typed on. Deliberately not a scroll position of its own: a fifth
/// piece of state to keep in step with a list that `x` can delete from, bought
/// for a pane whose entire job is to be glanced at.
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
                // The number is the entry's place in the whole list, not in the
                // window: `x remove` acts on the cursor and the numbers are how
                // you check you are about to remove the one you mean.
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
                    // Each column is padded to 13 and then always given a
                    // space of its own. Padding to 14 with nothing after it ran
                    // a column that filled it straight into the next: a block
                    // selection's kind is `list-item..list-item`, and the row
                    // read `list-item..list-itemmerge these bullets`. The
                    // location is never cut — it is how an entry is found —
                    // but the kind is, since its head says which it is.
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

    // `{first}-{last}/{total}` again, the third place the app answers "what
    // part of this am I looking at" and the same answer each time. Only when
    // some of the list is off screen, and only when the border can hold it —
    // the alternative to dropping it is ratatui truncating it into a
    // half-number, which is worse than the bare title it replaces.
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

/// Hint lines from fullest to barest. The full one is ~105 columns; in a
/// narrower pane it used to be cut mid-word, losing `c comment · x remove ·
/// q quit` — precisely the part a first-time reader needs. Whichever variant
/// fits the room available wins, and `q quit` survives to the very last.
///
/// The table also sets where the status field starts appearing: `status_floor`
/// reads the floor off these widths, and for `KEYS` it is the third rung that
/// decides it — 50 cells, so 80 columns. Widen that rung by one cell and an
/// 80-column terminal loses the only confirmation `x remove` gives. Under that
/// budget it documents movement by naming `[/] marks` and not `hjkl`, `w/b`,
/// `v/V` or `+/-`. Every one of those four moves the cursor somewhere the
/// reader can already see; `[` and `]` are the only keys that reach a mark
/// off screen, which is the whole point of a fringe you work down. They also
/// answer with `question 2/5` in the status field this rung has just bought,
/// so the nine cells they cost name a position the pane could not otherwise
/// report — the argument that used to buy `v/V` its three cells here, and the
/// rung below still spends them on `w/b`.
///
/// `c comment`, not `Enter comment`, from this rung down: `c` stays bound
/// (see the dispatch in `main.rs`) and spells the same action four cells
/// cheaper, which is `[/] marks` nearly half paid for.
///
/// `? help` took `z peek`'s place on the middle rungs, cell for cell, so no
/// budget above moved: the overlay lists `z` and everything else, and a hint
/// line that can name one more key should name the one that names the rest.
/// It gets a rung of its own just above the barest, which keeps `q quit`.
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

/// What a rung costs on its own: one column of leading space, then the hints.
///
/// `cells_drawn` because the comparison this feeds is against the footer pane,
/// which a `Paragraph` truncates. It is the only site in the crate where the
/// choice cannot be observed: the three tables above are compile-time constants
/// of ASCII plus `·` and `—`, and the two measures agree on every character of
/// them — `the_two_measures_agree_on_every_key_hint` says so, and would fail if
/// a rung ever grew a character where they do not. The rule still decides it,
/// because "it does not matter here" is a fact about today's strings and not
/// about the function.
fn hints_w(keys: &str) -> usize {
    1 + cells_drawn(keys)
}

/// …and what it costs with the status field beside it, one column between the
/// two so they never abut.
fn hints_and_status_w(keys: &str) -> usize {
    hints_w(keys) + 1 + usize::from(STATUS_W)
}

/// The narrowest pane that shows the status field, read off the rung table.
///
/// Rung `i` is what the hints alone would pick for every width from
/// `hints_w(table[i])` up to `hints_w(table[i - 1]) - 1`; wider than that and
/// the fuller rung above takes over. The field is free — costs no rung —
/// exactly where `hints_and_status_w(table[i])` still lands inside rung `i`'s
/// own band, and the floor is the narrowest such width in the table. The first
/// rung's band has no ceiling, so a candidate always exists.
///
/// That floor is also the lowest one the two monotonicities allow: one column
/// below it the field only fits beside a rung barer than the one that pane
/// already shows, so buying it there would take hints away from a *widening*
/// pane. For `KEYS` the floor is 80: at 80 columns the rung the hints alone
/// would pick is the 50-cell one, and 50 + 30 is exactly the room an 80-column
/// pane has, so the field costs that pane nothing. At 79 it would cost a rung.
///
/// Derived, never written down. A hard-coded 80 is right for `KEYS` today and
/// wrong the moment a hint string is edited — and `INPUT_KEYS` and `PEEK_KEYS`
/// have floors of their own, 53 and 58.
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

    // Below `status_floor` the key hints come first: they are the only
    // documentation on screen, and the status field is a luxury bought only
    // where it costs no rung.
    //
    // Deciding the status first — and against the *barest* rung, `q quit` —
    // made the footer non-monotonic in width: from 36 to 57 columns the
    // 28-column status field was affordable next to `q quit` and so was always
    // taken, forcing the barest rung even though dropping the status would have
    // fitted two rungs more. Widening the terminal from 35 to 36 columns
    // therefore *removed* the key hints.
    //
    // Testing affordability against the rung *just chosen* brought the same
    // fault back on the other axis: `cells_drawn(keys)` jumps a whole rung gap at each
    // boundary, so the right-hand side of that test outran the left and the
    // field vanished by *widening* — on at 94 columns, gone at 95. At and above
    // the floor the field is therefore reserved outright and the rung is picked
    // from what is left, which is monotone in width on both axes.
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

    // The reserved field decided the rung; the status may then grow left into
    // whatever that rung leaves unused, which can change nothing already
    // decided. `STATUS_W` alone cut `block selection — J/K to extend` to
    // `…J/K to ext` at 80, 95 and 120 columns, though at 95 and 120 the rung
    // left fifteen and forty columns standing empty beside it.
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

/// `s` cut to `max` cells, with `…` marking the cut. The head is kept: a
/// status says what just happened first and adds detail after, and a block
/// kind is recognisable from its first few letters.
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

    /// Render into an in-memory backend and return the screen as text. The only
    /// way to exercise the drawing code without a tty.
    /// The raw cells, for the handful of assertions that are about *style* —
    /// the string harness below throws styles away, which is exactly how the
    /// vanishing cursor went unnoticed.
    fn render_buf(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut scroll = Anchor::default();
        term.draw(|f| draw(f, app, &mut scroll)).unwrap();
        term.backend().buffer().clone()
    }

    /// Is there a cursor cell anywhere on screen? Yellow background, and only
    /// the cursor uses it.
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
        // The dot sits in the gutter, pinned to the line number. It no longer
        // carries the count — `annotations_on` can exceed 1, and the pane below
        // lists each one; what the gutter owes you is "there is something here"
        // at a position no line length can push off the screen.
        // The dot is independent of the selection bar: committing collapsed the
        // selection back onto the cursor's block, so line 3 keeps its dot and
        // loses its bar.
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
        // segmenting must not drop or duplicate any of the line's text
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
        // Highlighting adds styles, never characters.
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

    /// Found by running the TUI in a 95-column pane: the path was first in the
    /// title and long enough to push every other field past the border, so the
    /// live selection readout — the only part that changes — was never visible.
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

    /// The same temp path, labelled: the title names what is being reviewed and
    /// needs no eliding at all, because the label is short by construction.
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
        // Nothing, not an ellipsis: a zero-cell budget cannot pay for the one
        // cell an ellipsis costs, and the cell it used to take was the pad
        // space that keeps the title off the corner.
        assert_eq!(shorten_path("/a/b/c/long.md", 0), "");
        // multibyte must not be sliced apart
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

    /// Comment texts whose caret arithmetic differs. `ｶﾞ` is here because
    /// `wrap::cells_claimed` and ratatui's `cell_width` disagree about it by one column
    /// (see `cac34c1`), so a scroll measured with the former is short by a
    /// column per pair.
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

    /// A named caret position, as the motion that reaches it from the end.
    type CaretPos = (&'static str, fn(&mut crate::editor::Editor));

    /// Caret positions reachable by a binding, `set` having left it at the end.
    /// `left` is the interesting one: it is the only one that parks the caret
    /// *on* the last grapheme rather than on the space past it, and a space is
    /// one cell whatever the text is made of.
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

    /// `Editor::rows` splits on `\n` only, so a comment typed without `C-j` is
    /// one row however long. With no wrap and no scroll the paragraph was
    /// clipped at the border and the caret — a styled cell like any other — was
    /// clipped with it, so everything typed past the edge happened blind. The
    /// source view protects the same invariant with a marker; the comment box
    /// had nothing.
    ///
    /// The scroll that fixed that was a cell count taken against the caret's
    /// *left* cell, which is right for ASCII and wrong for everything wider.
    /// Hence the sweep: 5 texts × 6 caret positions × every width from 4 to 120.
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

    /// The caret cell must hold the whole cluster the caret sits on. It was cut
    /// with `char_indices().nth(1)`, which is the first *codepoint*: for a ZWJ
    /// family or a skin-tone modifier that styles a fragment and — because a
    /// span is segmented on its own — hands ratatui several clusters where the
    /// text has one, so the row is laid out at a width the scroll never
    /// accounted for.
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

    /// A comment of `n` rows, each row a word no other row contains, with the
    /// caret left at the end of the last one — where typing would put it.
    fn comment_of_rows(n: usize) -> String {
        (1..=n)
            .map(|i| format!("row{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The comment box clipped vertically without scrolling: `draw` caps its
    /// height at eight rows, and `Layout::vertical` takes more off it than that
    /// on a short pane — seven rows of comment do not fit an eighteen-row
    /// terminal. Both cut the *last* row, which is the one being typed on, so
    /// the caret, the text under it and any marker went missing together.
    ///
    /// The sweep starts at nine rows of terminal because below that the box has
    /// no content row at all — the annotations pane keeps its six whatever else
    /// is starved — which is a layout-priority defect and not this one.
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

    /// Scrolling down must not cost the rows above it: the box shows a window
    /// ending on the row being typed on, not just that row.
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

    /// A caret past the end of the line has no grapheme of its own, so it is
    /// drawn as a space — one cell wide however wide the text before it is.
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

    /// `caret_hscroll` never scrolls the caret off the left edge to get it off
    /// the right one, and never asks for an offset ratatui would round down —
    /// every answer is a cumulative grapheme width of what precedes the caret.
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

    /// The footer as rendered at width `w`: which rung of `table` is on the last
    /// row, and whether the status field came with it. `usize::MAX` for the rung
    /// when none of them is there at all — barer than any real rung, which is
    /// what a pane too narrow for even `q quit` deserves.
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

    /// Widening the pane must take nothing away — neither hints nor status.
    ///
    /// Hints: the status field was once decided first and against the *barest*
    /// rung, so from 36 to 57 columns the 28-column field was always affordable
    /// next to `q quit` and therefore always taken, forcing the barest rung
    /// even though dropping it would have fitted two rungs more. Going from 35
    /// to 36 columns removed `c comment · x remove` from the screen.
    ///
    /// Status: testing the field against the rung just chosen moved the same
    /// fault to the other axis. `cells_drawn(keys)` jumps 31 and 38 cells at the
    /// `KEYS` rung boundaries, so the field was on at 94 columns and gone at 95,
    /// on at 132 and gone at 133 — absent at 80 and 140, the two commonest
    /// terminal widths, and it is the only confirmation `x remove` gives.
    ///
    /// Both axes, all three tables, and out to 250 columns: `INPUT_KEYS` and
    /// `PEEK_KEYS` escaped the second fault only because their rung gaps happen
    /// to be under the width of the status field, which nothing recorded.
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

        // The widths that motivated the reserve: `x remove` has no undo and no
        // prompt, and the field used to be missing at both of the commonest
        // terminal sizes. 80 is an anchor on the rung table, not just on the
        // reserve — the floor is derived, so a third rung one cell wider than
        // its 50-cell budget puts the field out of reach of an 80-column pane
        // again without touching a line of the footer's arithmetic.
        assert!(footer_at(|_| {}, &KEYS, 80).1, "no status at 80 columns");
        assert!(footer_at(|_| {}, &KEYS, 140).1, "no status at 140 columns");
    }

    /// `q quit` is on every rung, the barest included, and `? help` reaches
    /// every width from the second-barest rung up — at 80 columns alongside
    /// the status field, whose budget it did not move.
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

    // ---- the question mark in the gutter -----------------------------------

    const QDOC: &str = "# Review\n\nShould I add validation?\n\nThe parser is fine.\n";

    /// The gutter cell between the line number and the selection bar. Column
    /// index is `lineno_w`, and `lineno_w` has a floor of `LINENO_MIN`.
    fn gutter_mark(buf: &ratatui::buffer::Buffer, row: u16) -> String {
        // +1 for the border ratatui draws around the body pane.
        buf[(1 + u16::try_from(LINENO_MIN).unwrap(), row)]
            .symbol()
            .to_string()
    }

    /// One cell, two states — and the transition between them is the feature:
    /// the fringe is a worklist that drains as you answer.
    #[test]
    fn an_unanswered_question_shows_in_the_gutter_and_becomes_a_dot_when_answered() {
        let mut app = App::open("REVIEW.md".into(), QDOC, Format::Markdown);
        // Row 0 is the border, so row N is source line N. Height 20, not 12:
        // the annotations pane is a fixed six rows, and at 12 the body pane is
        // three lines tall and row 5 is that pane's border rather than line 5.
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

    // ---- the step glyph in the gutter --------------------------------------

    const SDOC: &str = "Plan:\n\n1. first\n2. second\n";

    /// The same worklist, one glyph further out: a step of a numbered plan shows
    /// `▸` until you comment on it, and the steps you have not reached keep
    /// theirs. This is the fringe on a reply that asks nothing at all, where
    /// before there was nothing in the gutter to drain.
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

    /// All three glyphs have to be single-width, or the fixed two-cell gutter
    /// stops lining up with the body column beside it. A lone `1.` is no
    /// enumeration, so the left-hand document has the same first line and no
    /// glyph — which makes this a comparison of the gutter and nothing else.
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

    /// The full hint line is ~105 columns; in a 95-column pane it was cut
    /// mid-word, hiding `q quit` from the one reader who needs it most.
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

    /// The footer is the only documentation on screen, so a binding that never
    /// appears at the widths the tool is actually used at may as well not
    /// exist. Adding `[/] marks` to only the three widest variants left it
    /// invisible at 80 and 90 — found by driving a real 90-column pane, not by
    /// any test, which is why this one exists.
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

    // ---- the annotations pane ----------------------------------------------

    /// The annotations pane's rect, from the same layout the renderer solves
    /// rather than from arithmetic in the test. Getting it a row out reads the
    /// first entry as the title and drops the last one.
    /// The annotations pane, found on the screen by its title rather than by
    /// re-solving the layout: its height depends on how many annotations there
    /// are, and a helper that assumed one height put the title on the wrong
    /// row the moment it changed.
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

    /// The pane's title, as it reached the screen.
    fn annotations_title(buf: &ratatui::buffer::Buffer) -> String {
        let y = annotations_area(buf).y;
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    }

    /// The pane's content rows, trimmed of their borders.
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

    /// `n` annotations, one per paragraph, written in document order.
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

    /// Measured before this changed: eight annotations at 100x24 showed `1 L1`
    /// through `4 L7` and stopped. No marker, no count, and the `▸` pointing at
    /// the cursor's annotation was itself off the bottom — the footer said
    /// `8 annotation(s)` beside a list of four.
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

    /// The numbers name the entry's place in the list, not in the window: `x`
    /// removes what the cursor is on, and the numbers are how you check you are
    /// about to remove the one you mean.
    #[test]
    fn a_scrolled_pane_still_numbers_its_entries_from_the_whole_list() {
        let mut app = annotated(8);
        let rows = annotation_rows(&render_buf(&mut app, 100, 24));
        for (row, n) in rows.iter().zip(5..=8) {
            assert!(row.contains(&format!("{n} L")), "wanted {n}: {rows:?}");
        }
    }

    /// The marker has to be on screen or it is pointing at nothing. It follows
    /// the cursor up the document as well as down.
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

    /// Nothing hidden, nothing claimed: a list that fits keeps the bare title.
    #[test]
    fn a_pane_showing_every_annotation_does_not_count_them() {
        let mut app = annotated(3);
        let title = annotations_title(&render_buf(&mut app, 100, 24));
        assert!(title.contains(" annotations "), "{title}");
        assert!(!title.contains('/'), "{title}");
    }

    /// A general comment has no line to show, so the pane names the document
    /// instead, and the title bar counts it with the rest. The comment box says
    /// what it is commenting on, which is how `C` is told apart from `c`.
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

    /// `e` reopens the comment box on the annotation's own text, and the title
    /// names which annotation is being rewritten rather than the selection.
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

    // ---- the scrollbar -----------------------------------------------------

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

    /// Cells the track has, from the same layout the renderer solves rather
    /// than from arithmetic in the test that drifts the moment a pane changes
    /// height. `Length(0)` is the comment box, which is closed here, and the
    /// annotations pane is sized for at most one annotation — every caller
    /// has zero or one.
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

    /// The reason the bar is measured in rows and not in lines, as a test that
    /// a line-measured bar fails: one line, thousands of rows. Scrolling
    /// through it moves the screen and moves nothing about the line number, so
    /// a thumb positioned by `scroll.line` sits still for the whole journey —
    /// the pane scrolling under a motionless bar is precisely the ambiguity the
    /// bar was added to remove.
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

    /// Everything the bar paints has to be on the border and nowhere else. The
    /// gutter and the body are laid inside `block.inner`, and the overflow
    /// marker stops one column short of the border — so a thumb one column left
    /// would sit on top of the marker, which is the one glyph that must survive.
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

    /// The source pane's bottom border, as text.
    fn bottom_border(buf: &ratatui::buffer::Buffer) -> String {
        let y = track_height(buf.area) + 1;
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    }

    /// The one thing the bar cannot say: a thumb at the bottom of the track
    /// means "somewhere in the last screenful", because a cell is hundreds of
    /// rows. The readout is what tells the two apart.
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

    /// Nothing to scroll, nothing to say — the same rule the bar follows.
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

    /// Track cells carrying a mark, as `(offset, symbol)`.
    fn track_marks_on(buf: &ratatui::buffer::Buffer) -> Vec<(u16, String)> {
        let x = buf.area.width - 1;
        (1..buf.area.height)
            .map(|y| (y - 1, buf[(x, y)].symbol().to_string()))
            .filter(|(_, s)| s == "●" || s == "?" || s == "▸")
            .collect()
    }

    /// The track is a map of the fringe: an annotation off screen is a dot on
    /// it, at the cell its line falls in. Without this the only way to find out
    /// there is work five hundred lines down is to press `]` and be taken
    /// there.
    /// `n` one-line paragraphs, so every line is a navigation unit of its own —
    /// `tall_doc` has no blank lines and comrak reads the whole of it as a
    /// single paragraph, which puts every annotation on line 1.
    fn para_doc(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n\n")).collect()
    }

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

    /// Same glyphs as the gutter, and the same drain: a `?` becomes a `●` when
    /// the question is answered, on the track as well as beside the line.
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

    /// Found by driving a 100x30 pane over the 5,959-line corpus file: answer a
    /// question and the thumb disappears. It is a one-cell thumb on a document
    /// that size, and the cell it is on is the cell of the mark you have just
    /// made — so the mark, painted over it, was the whole of the bar. Position
    /// and content are layered into the one cell instead: the glyph says what
    /// is there, the background says it is on screen.
    ///
    /// The suite could not have caught this. Every other track test looks at
    /// symbols, and this failure leaves the symbol exactly where it should be.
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

    /// A cell is hundreds of rows on a large file, so two marks land on one
    /// cell routinely. The outstanding one has to be the one you see, or the
    /// worklist reads as shorter than it is.
    #[test]
    fn an_open_question_outranks_an_annotation_in_a_shared_cell() {
        // Two paragraphs two lines apart, certain to share a cell on a
        // 500-line document: one asks, the other is annotated. Separate
        // paragraphs so the annotation does not cover the question's line and
        // answer it — `open_question_on` would then drop the question before
        // the track ever sees it, and this would pass without testing anything.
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

    /// A numbered plan four hundred lines down is on the track before you have
    /// pressed a key, which is the difference between a worklist you can see the
    /// shape of and one you discover by pressing `]` until it wraps.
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

    /// Marks collide on a cell hundreds of rows tall, and the ranking there runs
    /// the other way from the gutter's: what is outstanding has to be visible.
    /// A question the document asked outranks a step it merely offered.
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

    /// …and a step outranks a dot, for the same reason a question does: the dot
    /// is work finished, and a track that shows the finished half of a cell reads
    /// as a shorter worklist than it is.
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

    /// The bar is bounded by the track, and the track by the pane. Every width
    /// and height the other layout tests sweep, plus the degenerate ones.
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

    // ---- long lines --------------------------------------------------------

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

    /// Found by probing: `$` on a long line moved the cursor to a column the
    /// renderer never drew, so no cell on screen had the cursor style at all.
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

    /// File names whose cell width is neither their character count nor the sum
    /// of their characters' widths. `cells_claimed` reads sequences: `✔\u{FE0F}` and the
    /// keycap `1\u{FE0F}\u{20E3}` are two cells whole and one summed per char,
    /// and the ZWJ family is two whole and eight summed. `日` is the plain
    /// East-Asian-Wide case where char and cluster coincide; `ｶﾞ` is the case
    /// where `cells_claimed` and ratatui's own `cell_width` disagree (see `cac34c1`);
    /// ASCII is the control that must not regress.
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

    /// `width` is terminal cells but the budget and the cut counted characters,
    /// so a wide-character path was under-counted by one per wide character. The
    /// title overran the border and ratatui truncated it from the right, taking
    /// the file name and extension — the very thing `shorten_path` keeps — with
    /// no ellipsis to show it had happened.
    ///
    /// Counting *cells* per char fixed the East-Asian-Wide half and left the
    /// other half in place, because `cells_claimed` is a measure of a string and the cut
    /// summed it over chars. Two different answers to "how wide is this?" cannot
    /// both be the budget.
    ///
    /// The slot is `width - 2`, the border between the corners. The old
    /// assertion here said `width`, which is two cells of slack — enough for the
    /// VS16 case to pass while the `d` of `.md` was cut off the screen. So the
    /// budget is checked against the slot, and the *buffer* is checked for the
    /// name the title claims to end with.
    #[test]
    fn the_title_fits_its_slot_and_keeps_the_file_name_on_screen() {
        // The cut itself, in cells rather than characters.
        assert_eq!(shorten_path("日本語日本語日本.md", 9), "…日本.md");
        assert_eq!(shorten_path("仕様/設計メモ.md", 20), "仕様/設計メモ.md");
        assert!(cells_claimed(&shorten_path("日本語日本語日本.md", 9)) <= 9);
        // …and in cells of the sequence, not cells summed over its chars. Both
        // directions: summing gives one cell per VS16 sequence where the string
        // is two, so this one used to come back a cell over budget —
        // "…✔\u{FE0F}✔\u{FE0F}.md" is 8 cells in a slot of 7. And eight per ZWJ
        // family where the string is two, so this one used to come back as
        // "….md" with room to spare.
        assert_eq!(
            shorten_path("yyyy✔\u{FE0F}✔\u{FE0F}.md", 7),
            "…✔\u{FE0F}.md"
        );
        assert_eq!(shorten_path("yy👩‍👩‍👧‍👦👩‍👩‍👧‍👦.md", 8), "…👩‍👩‍👧‍👦👩‍👩‍👧‍👦.md");

        for (kind, name) in TITLE_NAMES {
            // Widths at which the title claims to end in the file name, and the
            // buffer is therefore worth looking at. Counted so that a
            // `shorten_path` which gave up and returned "…" everywhere would
            // fail here rather than skip its way to green.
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

                // What the string says has to be what the screen shows. It was
                // the gap between the two that hid this: the title ended in
                // ".md " and the border ended in ".m".
                if !title.ends_with(".md ") {
                    continue;
                }
                let buf = render_buf(&mut app, w, 24);
                let row = top_row(&buf);
                // ratatui measures the title twice: `Block` sizes its rect at
                // `Line::width()` — plain `unicode-width`, the function `cells_claimed`
                // is — and then fills the rect with a loop that advances by
                // `cell_width`. Halfwidth katakana sound marks are the only
                // characters where the two disagree (`cac34c1`), and the
                // difference comes off the right-hand end. The rect is derived
                // from the title, so no budget this function could pick would
                // widen it. `overhang` is 0 for every other name here, which
                // leaves the plain assertion "the name the title claims is on
                // the border"; for `ｶﾞ` it says how much is unreachable.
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

    /// The wrapped half of the same invariant. Rows are windows into the line
    /// but not a cover of it: the space a line breaks at, and any trailing run
    /// of spaces, sit outside every row so they overhang rather than take a row
    /// of their own. A cursor mark on one of those bytes clipped against every
    /// piece and survived on none, so no cell on screen carried the cursor —
    /// and neither overflow net fires, because the row is neither empty nor
    /// over-width. A markdown hard break is the everyday way to land there.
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

    /// The marker is poked straight into the last body cell. Where a
    /// double-width grapheme covers the last two columns, that cell is its
    /// continuation half: the buffer goes ill-formed and `Buffer::diff` skips
    /// the cell after a wide symbol, so the marker reached the front buffer and
    /// never the backend. `render_buf` returns the backend buffer, which is the
    /// only place the difference shows.
    ///
    /// Both characters here are two cells on screen, but only one of them is
    /// two cells according to `wrap::cells_claimed`. `cells_claimed` is plain `unicode-width`,
    /// which calls the halfwidth dakuten U+FF9E zero-width; ratatui adds the
    /// column back, so `cells_claimed("ｶﾞ")` is 1 where `"ｶﾞ".cell_width()` is 2. The
    /// guard asked `cells_claimed`, saw a narrow cell, blanked nothing, and left the
    /// original bug untouched on every dakuten line at every even width. Hence
    /// the sweep: one width is not a test of a layout rule, and it is the even
    /// ones that land the wide grapheme on the last two columns. `日` stays in
    /// the sweep so this remains a test of the marker rather than a pin on one
    /// Unicode quirk.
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

    /// And the second thing it costs: the marker is what says where the cursor
    /// is when the cursor itself is past the edge. On a CJK line both used to
    /// vanish, leaving no indication anywhere on the row.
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

    /// Both of the overflow marker's decisions, on the character class where the
    /// two measures disagree.
    ///
    /// *Whether* it fires was `Line::width() > body_w`. `Line::width()` sums
    /// `Span::width()`, which is `cells_claimed`, so a row of halfwidth katakana
    /// and dakuten reported half the columns it needs: 34 clusters in a 35-cell
    /// body measured 34, so the row was judged to fit and ratatui then cut 33
    /// of its 68 cells off the end with nothing on screen to say so. The band
    /// swept is exactly the one where the two answers differ — wide enough for
    /// the claimed width, too narrow for the drawn one.
    ///
    /// *What colour* it fires in was the same mistake one function along:
    /// `cells_claimed` of the text before the cursor, against the same `body_w`.
    /// The marker takes the cursor's colour when the cursor is off screen, and
    /// on these lines the cursor was off screen from half the column the guard
    /// thought. `9f17460` and `cac34c1` both left this one standing.
    ///
    /// Backend buffer for both, since a marker that never survives `Buffer::diff`
    /// is present in the front buffer and absent from the terminal.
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

            // …and with the cursor past the last column the body can draw, the
            // marker is the only thing left that can say where it is. The widest
            // body here draws 32 clusters and the first half of the 33rd, so the
            // 34th — six bytes to a cluster — is off screen at every width swept
            // and on screen at none of them.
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

    /// The footer measures its key hints with `cells_drawn` because they are cut
    /// to a pane, but every rung is a compile-time constant that both measures
    /// agree on — so the choice is invisible today. This is what makes that
    /// sentence true rather than hopeful: a rung that grows a halfwidth dakuten,
    /// or any other character the two count differently, fails here.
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

    /// The dot used to trail the body text, which made it the first thing
    /// truncated: an annotation you could not see you had made.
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

    // ---- peek --------------------------------------------------------------

    /// ratatui's `styled_graphemes` filters control characters, so a tab was
    /// deleted rather than expanded and every column after it drifted left by
    /// one — a silent off-by-one in a tool whose entire output is columns.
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

    /// Wrapping is the mode whose whole promise is that nothing runs off the
    /// edge, and on a halfwidth-katakana line it broke that promise silently.
    /// `wrap_line` packed rows to `cells_claimed`, which calls `U+FF9E`
    /// zero-width; ratatui's `LineTruncator` cut them at `cell_width`, which does
    /// not. Every row went to the pane at twice its budget and came back halved,
    /// with no `›` to say so — the marker's own guard is `Line::width()`, the
    /// same short measure, so it agreed the row fitted.
    ///
    /// The assertion is on the backend buffer and it is a *census*: read the
    /// body columns back out of the buffer and require them to spell the head of
    /// the file, character for character, with no gap. Asserting "no `›`" would
    /// pass on the bug, and asserting one row's width would pass on a row that
    /// silently dropped its tail.
    ///
    /// The line is one word with no break point in it — no separator, and
    /// halfwidth katakana is not wide — so it goes to `wrap_line`'s hard cut,
    /// which packs a grapheme cluster at a time. `ｶﾞ` is one two-cell cluster
    /// and a digit one cell, so a row is `body_w` cells or one short, when the
    /// next cluster is `ｶﾞ` and only one column is left. The count is therefore
    /// checked against the rows `line_rows` reports, exactly, and against
    /// `body_w - 1` cells a row as a floor, so a row that drops its tail fails
    /// either way. Clusters used to be split across rows here, `ｶ` at the end
    /// of one and `ﾞ` at the head of the next; charging per grapheme is what
    /// keeps a `✔\u{FE0F}` inside its pane, and it keeps this pair together.
    ///
    /// The counter between the clusters is not decoration. A line of one
    /// repeated cluster cannot fail `starts_with`: every window of it is a
    /// prefix, so a screen that skipped half of every row would still spell a
    /// prefix of the file — and at an even body width it spells one of exactly
    /// the right length too. Only text that says where it came from can tell
    /// "the next `n` characters" from "some later `n` characters".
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

    /// A repeated line number reads as a repeated line. The number and the
    /// annotation dot mark the line, so they belong to its first row only.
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

    /// With truncation the cursor past the edge was carried by the `›` marker.
    /// Wrapped, there is no edge to be past: it is drawn where it is.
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

    /// `table.rs` asserts the columns it computed; this asserts the columns the
    /// terminal ended up with, which is the only place the claim "the pipes line
    /// up" is true or false. Reading them back off the backend buffer also means
    /// the assertion cannot be satisfied by the same arithmetic that produced
    /// the padding — the bug was exactly an arithmetic that disagreed with the
    /// renderer.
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

    /// Aligning a table puts cells on the screen that no byte of the file
    /// accounts for. Columns are still bytes of the *source*, so the same
    /// selection must emit the same JSON with pretty on and off — and the
    /// selection to prove it on is one inside a padded cell, which is where a
    /// pad-aware column would be off by exactly the padding.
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

    /// Cells of line 3 carrying the selection or the cursor. The cursor sits
    /// inside the selection and paints its own colour, so it counts as part of
    /// it.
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

    /// Both found by running it in a real tty, both the same mistake: padding
    /// has no style of its own, so it has to borrow one, and *which* byte it
    /// borrows from is not something the renderer can work out locally.
    ///
    /// Taking the byte before it left the gap in front of a centred cell
    /// wearing the pipe's style — a selected cell highlighted on its right half
    /// only. Taking the byte after the content swept the closing gap into a
    /// selection *inside* the cell, so annotating one word lit up the whole
    /// column. Both gaps belong to the cell, and so anchor to its two ends.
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

    /// Found by running it: the overlay is inset, so the markers landed in the
    /// strip of source still visible beside it — a `›` with no line attached.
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

    /// The editor advertises `C-j newline`, and the pane used to render a
    /// two-line comment as `onetwo`.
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

    // ---- geometry that changes under a live anchor ---------------------------

    /// Render with an anchor the caller keeps, the way `main` keeps one across
    /// frames — `render` starts every frame from a fresh one and so can never
    /// see an anchor outlive the width it was made at.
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

    /// Measured before the fix: 80 `C-n` into a 1,500-column line at width 30
    /// left the anchor on that line's row 74. Widened to 200 the line takes
    /// eight rows, the anchor kept 74, and the frame skipped the line outright
    /// with `rows 75-58/58` on the border and the thumb on the floor. Every
    /// existing test renders from a fresh `Anchor::default()`, which is why none
    /// of them could meet an anchor made at another width.
    #[test]
    fn widening_the_pane_never_leaves_the_anchor_below_its_line() {
        let src =
            "word ".repeat(300) + "\n" + &(0..50).map(|i| format!("l{i}\n")).collect::<String>();
        for narrow in [30u16, 40] {
            for wide in [80u16, 95, 120, 200] {
                let mut app = App::open("r.txt".into(), &src, Format::Plain);
                let mut scroll = Anchor::default();
                render_kept(&mut app, &mut scroll, narrow, 16);
                // Off the end of line 1 by a couple of rows, so the anchor is
                // still deep inside it but the cursor is not: a cursor on line
                // 1 is above the stale anchor and drags it back by itself.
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

    /// Bytes `wrap_line` was handed while `f` ran.
    fn bytes_wrapped(f: impl FnOnce()) -> usize {
        let before = crate::wrap::WRAPPED_BYTES.with(std::cell::Cell::get);
        f();
        crate::wrap::WRAPPED_BYTES.with(std::cell::Cell::get) - before
    }

    /// Every row stepped inside a wrapped line used to re-wrap the whole line:
    /// `step_row` asks `row_count`, which asked `line_rows`, which ran
    /// `wrap_line` from byte 0. `keep_cursor_visible` takes up to a viewport of
    /// those steps per frame, so a `C-n` inside a 1 MB line cost ~146 ms and
    /// inside a 5 MB line ~830 ms in a release build. Bytes wrapped is the
    /// timing-free measure: a keypress inside the line should cost at most one
    /// wrap of it, not one per row walked.
    ///
    /// No existing test could see it: every one of them is about *what* the
    /// rows are, and the rows were always right — only their price was wrong.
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

    // ---- control characters ------------------------------------------------

    /// The cell under the cursor, if any cell carries the cursor style.
    fn cursor_cell(buf: &ratatui::buffer::Buffer) -> Option<String> {
        (0..buf.area.height).find_map(|y| {
            (0..buf.area.width)
                .find(|&x| buf[(x, y)].style().bg == Some(Color::Yellow))
                .map(|x| buf[(x, y)].symbol().to_string())
        })
    }

    /// ratatui drops any grapheme holding a control character, so the cursor
    /// on a BEL or an ESC used to be drawn nowhere at all — `has_cursor` came
    /// back false with the cursor sitting on a real byte of the file. A bidi
    /// override was not dropped but *obeyed*, reordering the row. Each now
    /// draws as a placeholder of its own byte length, and the cursor lands on
    /// it.
    ///
    /// No existing test put a control character other than a tab in a line:
    /// `tabs_render_as_one_space_each` was written for the one control a
    /// markdown file is expected to contain.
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

    /// Raw mode's `›` says "this line runs past the edge". A line of eleven
    /// `x` and a BEL is twelve bytes in a twelve-cell body and fits; it used to
    /// be *drawn* as eleven cells but *measured* as twelve, so twelve `x` and a
    /// BEL got a marker over an `x` that was the last thing on the line.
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

    /// Table padding is computed from the cells' widths. A BEL counted one cell
    /// there and zero on screen, so its row came out one column short and every
    /// pipe after it sat left of the pipes above and below.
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

    /// Measured before the fix: twelve `✔\u{FE0F}` in a six-cell body were
    /// packed as if each took one cell, and the screen showed four check marks
    /// of the twelve. Counted here off the rendered cells at several widths.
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

    /// The cursor mark covered one `char`, so on `✔\u{FE0F}` it styled the
    /// check mark alone and left the selector to the next span. ratatui
    /// segments each span on its own, so the cluster was cut in two: the
    /// cursor cell drew a one-cell `✔` and the row came out a cell short.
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

    /// A wide character that cannot be drawn in its row is dropped by ratatui,
    /// and the row's `›` is all that is left of it. When the cursor is on that
    /// character the marker has to carry the cursor, or there is no cursor on
    /// screen at all. Two shapes reach this:
    ///
    /// - a body one cell wide, where `wrap_line` gives each wide character a
    ///   row of its own and every such row overflows — the cursor is at the
    ///   row's column 0, and the old test, "cells before the cursor reach the
    ///   edge", is never true at column 0;
    /// - raw mode, a wide character straddling the last column: the cells
    ///   before it are one short of the edge, so it did not count as past it,
    ///   but it does not fit whole and so is not drawn either.
    ///
    /// The overflow tests all used one-cell characters, where "starts at the
    /// edge" and "does not fit" are the same condition.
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

    // ---- the footer's status field -----------------------------------------

    fn footer_row(buf: &ratatui::buffer::Buffer) -> String {
        let y = buf.area.height - 1;
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    /// The two selection toggles set a status longer than the 27 cells the
    /// field had, so it was cut to `block selection — J/K to ext` at every
    /// width — the one hint that says how to use the mode just entered. Both
    /// strings now fit the field, and the field grows into what the chosen
    /// rung leaves unused.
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

    /// A status longer than the field uses the columns the rung does not, and
    /// says so with `…` when even that is not enough — never a silent cut, and
    /// never at the cost of a rung.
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

    /// A two-block selection's kind is `list-item..list-item`, twenty
    /// characters in a column padded to fourteen with nothing after it, so the
    /// pane read `list-item..list-itemmerge these bullets`. Each column now
    /// ends in a space of its own, and an over-long kind is cut with `…`.
    ///
    /// No existing test annotated a multi-block selection and then looked at
    /// the pane: the pane tests all annotate single paragraphs.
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

    /// Source content rows on screen: the rows between the source pane's two
    /// borders.
    fn source_rows(buf: &ratatui::buffer::Buffer) -> u16 {
        (1..buf.area.height)
            .find(|&y| buf[(0, y)].symbol() == "└")
            .map_or(0, |y| y - 1)
    }

    /// The pane was a fixed six rows. At ten rows of terminal that left the
    /// source — what is being reviewed — one content row, under a pane
    /// spending four on a one-line hint. Before, `source_rows` was 1
    /// at h=10 and 2 at h=11; the tests all rendered at 24 rows, where six
    /// rows of pane cost nothing anyone looked at.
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

    /// Above the cut-off the pane is as tall as what it lists, up to the four
    /// rows it always had — so the `5-8/8` window is unchanged.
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

    /// The title said `1 annotations` after the first comment — and `1 lines`
    /// and `1 units` on a one-line file. Every title test used `DOC`, which
    /// has six lines, four units and no annotations: all plural.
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
