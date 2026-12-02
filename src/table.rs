//! Table alignment: the padding that makes a markdown table's columns line up.
//!
//! **Insertion only.** Every pad is spaces — or dashes, in the delimiter row —
//! added *between* source bytes. Nothing is moved, hidden or rewritten, so a
//! rendered row is still the source line in order and the byte ranges that
//! address a selection survive untouched. That is the whole reason this is
//! padding rather than a reflow: `draw_source` rebases syntax, selection and
//! cursor marks by clipping them into a row, and clipping is exact only while
//! the row *is* the line.
//!
//! Two consequences worth knowing:
//!
//! * Aligning a table makes it **wider**. A table whose aligned width does not
//!   fit the pane is left ragged, because a grid sheared by a line wrap is
//!   worse to read than a ragged one. So an aligned row never wraps and a
//!   wrapped row is never padded — the two never have to compose.
//! * Other aligners (prettier, mdformat, vim-table-mode) edit the file. marginal
//!   cannot: the file is the thing under review.
//!
//! Widths are `wrap::cells_drawn`, not `cells_claimed`: the latter costs U+FF9E
//! (halfwidth dakuten) at zero where the terminal draws one, so such a cell was
//! padded short.

use crate::blocks::{Kind, TreeNode};
use crate::wrap::{cells_drawn, Piece, Row};

/// Cells the screen shows that no byte of the file accounts for: `n` of `fill`,
/// spliced in at byte `at` of the source line.
///
/// `anchor` is the nearest byte of the cell the gap was opened in: its first
/// byte for the opening gap, its last for the closing one. A pad sits *between*
/// bytes, so nothing local can tell "a selection starts here, the gap is inside
/// it" from "a selection ends here, the gap is outside it"; only the code that
/// opened the gap knows its cell.
///
/// Both anchors inside the cell, outside its content, is what lets a selected
/// cell highlight whole while a selection within a cell (a word, a code span)
/// does not swell to the column's width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pad {
    at: usize,
    n: usize,
    fill: char,
    anchor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
    Center,
}

/// One cell of one row, as byte offsets into its line: the run of leading
/// spaces, the trimmed content, the run of trailing spaces. `closed` says
/// whether a `|` follows it — the last cell of a row that ends without one has
/// no pipe to line up against, so its trailing run is left alone.
#[derive(Debug, Clone, Copy)]
struct Cell {
    lead: usize,
    cs: usize,
    ce: usize,
    trail: usize,
    closed: bool,
}

/// The column grid one table settles on.
///
/// Only insertion is available, so gaps can grow and never shrink: `width` is
/// what each cell must reach, and `lead`/`trail` the gap the column agrees on.
///
/// `width` is not the widest content. It has to be reachable *for every row*
/// given that row's own spacing, or a cell would need negative padding:
///
/// * left: every content starts at `lead`, so `lead + max(content + trail)`
/// * right: every content ends `trail` from the pipe, so the mirror of that
/// * centre: nothing is pinned, so the widest cell as it stands
///
/// Widening the content alone would line the pipes up and leave the text
/// ragged inside them whenever rows disagree about separator spacing — `|a|`
/// against `| bb |`. Pinning a gap is what lines up both.
struct Grid {
    aligns: Vec<Align>,
    lead: Vec<usize>,
    trail: Vec<usize>,
    width: Vec<usize>,
}

#[derive(Clone)]
struct Padding {
    /// Cells the whole table occupies once padded.
    width: usize,
    pads: Vec<Pad>,
}

/// Every table in the document, flattened to per-line padding.
///
/// Computed once, in `App::new`: the column widths depend on all of a table's
/// rows but on nothing about the terminal, so the only thing the pane width
/// decides is whether to use them.
pub struct Tables {
    /// Indexed by `line - 1`. `None` for every line that is not a table row
    /// needing padding.
    lines: Vec<Option<Padding>>,
}

impl Tables {
    /// A backend with no `table` nodes (the plain one) gets no alignment.
    pub fn new(lines: &[String], tree: &TreeNode) -> Self {
        let mut out = vec![None; lines.len()];
        for Extent { from, to, rows } in extents(tree) {
            // Measure what the screen draws: the tab and control-character
            // substitution `App::display_line` makes, applied before any column
            // is measured.
            let texts: Vec<String> = (from..=to)
                .filter_map(|l| lines.get(l - 1))
                .map(|t| crate::wrap::visible(t))
                .collect();
            if texts.len() != to + 1 - from {
                continue;
            }
            let starts: Vec<usize> = (from..=to)
                .zip(&texts)
                .map(|(l, t)| content_start(t, l, &rows))
                .collect();
            let Some(padding) = align(&texts, &starts) else {
                continue;
            };
            for (i, p) in padding.into_iter().enumerate() {
                out[from - 1 + i] = p;
            }
        }
        Self { lines: out }
    }

    /// `None` unless `line` is a table row needing padding and the aligned table
    /// fits in `width`.
    pub fn pads(&self, line: usize, width: usize) -> Option<&[Pad]> {
        let p = self.lines.get(line.checked_sub(1)?)?.as_ref()?;
        (width > 0 && p.width <= width).then_some(p.pads.as_slice())
    }
}

/// The `Src` pieces still concatenate to the whole line, in order: `draw_source`
/// rebases marks against that, and `pretty_rows_concatenate_to_the_source_line`
/// asserts it.
pub fn row(len: usize, pads: &[Pad]) -> Row {
    let mut out = Vec::with_capacity(pads.len() * 2 + 1);
    let mut at = 0;
    for p in pads {
        if p.at > at {
            out.push(Piece::Src(at, p.at));
        }
        out.push(Piece::Pad {
            n: p.n,
            fill: p.fill,
            anchor: p.anchor,
        });
        at = p.at;
    }
    if at < len || out.is_empty() {
        out.push(Piece::Src(at, len));
    }
    out
}

/// Row starts are `(line, 1-based byte column)`, from comrak's sourcepos.
struct Extent {
    from: usize,
    to: usize,
    rows: Vec<(usize, usize)>,
}

/// The tables in the document, one per `table` node of the tree. Never found by
/// looking for `|---|`: a delimiter row inside a fence is text, and only comrak
/// knows that.
///
/// Not derived from line-contiguous `table-row` units: tables with nothing
/// between them (adjacent footnote definitions) would merge into one grid, and
/// a table inside a list item has no row units at all.
fn extents(tree: &TreeNode) -> Vec<Extent> {
    fn go(n: &TreeNode, out: &mut Vec<Extent>) {
        for c in &n.children {
            if c.kind == Kind::Table {
                out.push(Extent {
                    from: c.span.start.line,
                    to: c.span.end.line,
                    rows: c
                        .children
                        .iter()
                        .filter(|r| r.kind == Kind::TableRow)
                        .map(|r| (r.span.start.line, r.span.start.col))
                        .collect(),
                });
            } else {
                go(c, out);
            }
        }
    }
    let mut out = Vec::new();
    go(tree, &mut out);
    // comrak moves footnote definitions to the end of the document, so tree
    // order is not line order.
    out.sort_by_key(|e| e.from);
    out
}

/// Byte offset where the row begins, past container chrome. The delimiter row
/// has no node, so it skips quote markers and spaces: a list marker or footnote
/// label opens on the header's line, never on the delimiter's.
fn content_start(text: &str, line: usize, rows: &[(usize, usize)]) -> usize {
    rows.iter().find(|(l, _)| *l == line).map_or_else(
        || text.len() - text.trim_start_matches(['>', ' ']).len(),
        |(_, col)| (col - 1).min(text.len()),
    )
}

/// Byte offsets of the `|` that separate cells. A backslash escapes the next
/// byte, GFM's only way to put a pipe in a cell.
///
/// Scanning bytes is safe here: `\` and `|` are ASCII, and no byte of a
/// multi-byte UTF-8 sequence is ever below `0x80`.
fn bars(line: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut esc = false;
    for (i, c) in line.bytes().enumerate() {
        if esc {
            esc = false;
        } else if c == b'\\' {
            esc = true;
        } else if c == b'|' {
            out.push(i);
        }
    }
    out
}

fn cell(line: &str, a: usize, b: usize, closed: bool) -> Cell {
    let inner = &line[a..b];
    let end = inner.trim_end_matches(' ');
    // Spaces after the last cell of a row that never closes are trailing
    // whitespace on the line, not a gap before a pipe. Nothing lines up against
    // them, so they are not part of any column.
    let trail = |n: usize| if closed { n } else { 0 };
    if end.is_empty() {
        // All spaces: one gap. Which of the two it counts as does not change the width.
        return Cell {
            lead: 0,
            cs: a,
            ce: a,
            trail: trail(b - a),
            closed,
        };
    }
    let lead = inner.len() - inner.trim_start_matches(' ').len();
    Cell {
        lead,
        cs: a + lead,
        ce: a + end.len(),
        trail: trail(b - (a + end.len())),
        closed,
    }
}

/// The cells of `line`'s row, which begins at byte `from`.
fn row_cells(line: &str, from: usize) -> Vec<Cell> {
    let bars: Vec<usize> = bars(&line[from..]).into_iter().map(|b| b + from).collect();
    let Some((&first, &last)) = bars.first().zip(bars.last()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(bars.len() + 1);
    if !line[from..first].trim().is_empty() {
        out.push(cell(line, from, first, true));
    }
    for w in bars.windows(2) {
        out.push(cell(line, w[0] + 1, w[1], true));
    }
    if !line[last + 1..].trim().is_empty() {
        out.push(cell(line, last + 1, line.len(), false));
    }
    out
}

fn delim_align(text: &str) -> Option<Align> {
    let s = text.trim();
    let left = s.starts_with(':');
    let s = s.strip_prefix(':').unwrap_or(s);
    let right = s.ends_with(':');
    let s = s.strip_suffix(':').unwrap_or(s);
    if s.is_empty() || !s.bytes().all(|b| b == b'-') {
        return None;
    }
    Some(match (left, right) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    })
}

fn is_delimiter(text: &str, row: &[Cell]) -> bool {
    !row.is_empty() && row.iter().all(|c| delim_align(&text[c.cs..c.ce]).is_some())
}

/// `Grid::width` keeps every subtraction non-negative; the `saturating_sub`s are
/// a backstop, so drift renders a column wrong instead of panicking mid-review.
fn pads_for(text: &str, cells_of: &[Cell], delim: bool, g: &Grid) -> Vec<Pad> {
    let mut out = Vec::new();
    let mut push = |at: usize, n: usize, fill: char, anchor: usize| {
        if n > 0 {
            out.push(Pad {
                at,
                n,
                fill,
                anchor,
            });
        }
    };
    for (j, c) in cells_of.iter().enumerate().take(g.aligns.len()) {
        let (w, cw) = (g.width[j], cells_drawn(&text[c.cs..c.ce]));
        // The anchors of the cell's opening and closing gap; see `Pad`.
        let (head, tail) = (c.cs - c.lead, (c.ce + c.trail).saturating_sub(1));
        if delim {
            // Dashes, not spaces: spaces would break the table's one horizontal
            // rule and widen the table to fill. A `:` stays on the end it marks.
            let at = text[c.cs..c.ce].rfind('-').map_or(c.ce, |i| c.cs + i + 1);
            let n = w.saturating_sub(c.lead + cw + c.trail);
            push(at, n, '-', at.saturating_sub(1));
            continue;
        }
        // Where the content would ideally start, then pulled back inside what
        // this row's own spacing already commits to: a gap can only grow.
        let want = match g.aligns[j] {
            Align::Left => g.lead[j],
            Align::Right => w.saturating_sub(cw + g.trail[j]),
            Align::Center => w.saturating_sub(cw) / 2,
        };
        let lead = want.clamp(c.lead, w.saturating_sub(cw + c.trail));
        push(head, lead - c.lead, ' ', head);
        if c.closed {
            push(c.ce, w.saturating_sub(cw + lead + c.trail), ' ', tail);
        }
    }
    out
}

fn align(texts: &[String], starts: &[usize]) -> Option<Vec<Option<Padding>>> {
    let rows: Vec<Vec<Cell>> = texts
        .iter()
        .zip(starts)
        .map(|(t, &from)| row_cells(t, from))
        .collect();
    let delim = rows
        .iter()
        .enumerate()
        .position(|(i, r)| is_delimiter(&texts[i], r))?;

    let aligns: Vec<Align> = rows[delim]
        .iter()
        .map(|c| delim_align(&texts[delim][c.cs..c.ce]).unwrap_or(Align::Left))
        .collect();
    if aligns.is_empty() {
        return None;
    }

    let mut g = Grid {
        lead: vec![0; aligns.len()],
        trail: vec![0; aligns.len()],
        width: vec![0; aligns.len()],
        aligns,
    };
    // Two passes: the pinned gap is a maximum over the column, and the width
    // every cell must reach depends on it.
    for (i, r) in rows.iter().enumerate() {
        for (j, c) in r.iter().enumerate().take(g.aligns.len()) {
            g.lead[j] = g.lead[j].max(c.lead);
            g.trail[j] = g.trail[j].max(c.trail);
            let cw = cells_drawn(&texts[i][c.cs..c.ce]);
            g.width[j] = g.width[j].max(match g.aligns[j] {
                Align::Left => cw + c.trail,
                Align::Right => c.lead + cw,
                Align::Center => c.lead + cw + c.trail,
            });
        }
    }
    for (j, a) in g.aligns.iter().enumerate() {
        g.width[j] += match a {
            Align::Left => g.lead[j],
            Align::Right => g.trail[j],
            Align::Center => 0,
        };
    }

    let pads: Vec<Vec<Pad>> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| pads_for(&texts[i], r, i == delim, &g))
        .collect();
    if pads.iter().all(Vec::is_empty) {
        return None;
    }

    // One width for the whole table: a row is only aligned if every row is, so
    // the decision cannot be taken a row at a time.
    let width = pads
        .iter()
        .zip(texts)
        .map(|(p, t)| cells_drawn(t.trim_end()) + p.iter().map(|p| p.n).sum::<usize>())
        .max()
        .unwrap_or(0);

    Some(
        pads.into_iter()
            .map(|pads| (!pads.is_empty()).then_some(Padding { width, pads }))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks;

    fn render(src: &str, width: usize) -> Vec<String> {
        let lines: Vec<String> = src.lines().map(ToString::to_string).collect();
        let tables = Tables::new(&lines, &blocks::parse_tree(src));
        lines
            .iter()
            .enumerate()
            .map(|(i, text)| match tables.pads(i + 1, width) {
                None => text.clone(),
                Some(pads) => row(text.len(), pads)
                    .iter()
                    .map(|p| match *p {
                        Piece::Src(s, e) => text[s..e].to_string(),
                        Piece::Pad { n, fill, .. } => fill.to_string().repeat(n),
                    })
                    .collect(),
            })
            .collect()
    }

    const RAGGED: &str = "\
| id | description | ok |
|---|:---:|---|
| 1 | short | y |
| 22 | a much longer description | n |
";

    #[test]
    fn a_table_that_fits_lines_its_pipes_up() {
        let out = render(RAGGED, 80);
        let bars: Vec<Vec<usize>> = out
            .iter()
            .filter(|l| l.contains('|'))
            .map(|l| super::bars(l))
            .collect();
        assert!(bars.windows(2).all(|w| w[0] == w[1]), "{out:#?}");
    }

    /// The test above compares bytes, so it only proves ASCII. This one compares
    /// drawn columns.
    #[test]
    fn a_table_lines_its_pipes_up_in_the_columns_the_terminal_draws() {
        // Everything else is ASCII, so a moved column is this cell's doing.
        let src = "\
| id | name | ok |
|---|---|---|
| 1 | ｶﾞｶﾞｶﾞ | y |
| 22 | plain | n |
";
        let out = render(src, 80);
        assert_ne!(out, src.lines().collect::<Vec<_>>(), "left unaligned");
        let columns = |l: &str| -> Vec<usize> {
            super::bars(l)
                .into_iter()
                .map(|b| cells_drawn(&l[..b]))
                .collect()
        };
        let want = columns(&out[0]);
        for l in &out {
            assert_eq!(
                columns(l),
                want,
                "the pipes of {l:?} are in different columns from the header's: {out:#?}"
            );
        }
    }

    #[test]
    fn a_table_too_wide_to_align_is_left_ragged() {
        assert_eq!(render(RAGGED, 20), RAGGED.lines().collect::<Vec<_>>());
        let need = render(RAGGED, 80)[0].chars().count();
        assert_eq!(render(RAGGED, need - 1), RAGGED.lines().collect::<Vec<_>>());
        assert_ne!(render(RAGGED, need), RAGGED.lines().collect::<Vec<_>>());
    }

    /// `blocks.rs` must extend a header-only table over its delimiter row. Without
    /// that the table ends one line early and `align` refuses it.
    #[test]
    fn a_header_only_table_is_still_aligned() {
        let src = "| id | description |\n|---|---|\n";
        let out = render(src, 40);
        assert_ne!(out, src.lines().collect::<Vec<_>>(), "left unaligned");
        assert_eq!(
            out[0].chars().count(),
            out[1].chars().count(),
            "rule does not match the header: {out:?}"
        );
    }

    /// A blockquote can start on the line after the outer table ends; merged, the
    /// outer rule would pad the quoted rows.
    #[test]
    fn a_quoted_table_is_not_merged_into_the_one_above_it() {
        let src =
            "| a | bbbb |\n|---|---|\n| ccccc | d |\n> | qqqqqq | w |\n> |---|---|\n> | e | r |\n";
        assert_eq!(ext(src), [(1, 3), (4, 6)]);
        let out = render(src, 40);
        for (i, l) in out.iter().enumerate().skip(3) {
            assert!(
                l.starts_with("> "),
                "line {} lost its quote marker: {l:?}",
                i + 1
            );
        }
        assert!(
            !out[4].contains("- "),
            "rule padded with spaces: {:?}",
            out[4]
        );
        assert_pipes_line_up(&out[3..]);
    }

    fn ext(src: &str) -> Vec<(usize, usize)> {
        extents(&blocks::parse_tree(src))
            .into_iter()
            .map(|e| (e.from, e.to))
            .collect()
    }

    #[test]
    fn adjacent_tables_in_footnotes_stay_two_tables() {
        let src = "[^1]: | a | b |\n      |---|---|\n[^2]: | cccccc | d |\n      |---|---|\n\nx[^1][^2]\n";
        assert_eq!(ext(src), [(1, 2), (3, 4)]);
        let out = render(src, 80);
        for (i, l) in out.iter().enumerate().take(4) {
            if i % 2 == 1 {
                assert!(!l.contains("- "), "rule padded with spaces: {out:#?}");
            }
        }
        let w = |i: usize| out[i].chars().count();
        assert_eq!(w(0), w(1), "{out:#?}");
        assert_eq!(w(2), w(3), "{out:#?}");
        assert!(w(0) < w(2), "first table padded to the second: {out:#?}");
    }

    #[test]
    fn a_table_inside_a_list_item_is_aligned() {
        let src = "- x\n\n  | a | bbbb |\n  |---|---|\n  | ccccc | d |\n";
        assert_eq!(ext(src), [(3, 5)]);
        let out = render(src, 80);
        assert_ne!(out, src.lines().collect::<Vec<_>>(), "left unaligned");
        assert_pipes_line_up(&out[2..]);
    }

    fn assert_pipes_line_up(out: &[String]) {
        let bars: Vec<Vec<usize>> = out.iter().map(|l| super::bars(l)).collect();
        assert!(bars.windows(2).all(|w| w[0] == w[1]), "{out:#?}");
    }

    #[test]
    fn a_table_inside_a_container_is_aligned_from_its_first_pipe() {
        for src in [
            "> | a | bbbb |\n> |---|---|\n> | ccccc | d |\n",
            ">| a | bbbb |\n> |---|---|\n>  | ccccc | d |\n",
            "> > | a | bbbb |\n> > |---|---|\n> > | ccccc | d |\n",
            "> a | bbbb\n> ---|---\n> ccccc | d\n",
            "x[^1]\n\n[^1]: | a | bbbb |\n      |---|---|\n      | ccccc | d |\n",
        ] {
            let out = render(src, 80);
            let lines: Vec<&str> = src.lines().collect();
            assert_ne!(out, lines, "left unaligned: {src:?}");
            // The chrome may differ row to row and is never touched.
            let mut pipes = Vec::new();
            for (o, i) in out.iter().zip(&lines) {
                if !i.contains('|') {
                    continue;
                }
                let n = i.len() - i.trim_start_matches(['>', ' ']).len();
                let chrome = if i.starts_with("[^") {
                    "[^1]: "
                } else {
                    &i[..n]
                };
                assert!(o.starts_with(chrome), "{o:?} lost {chrome:?}");
                pipes.push(super::bars(&o[chrome.len()..]));
            }
            assert!(pipes.windows(2).all(|w| w[0] == w[1]), "{out:#?}");
        }
    }

    /// A row indented up to three spaces (GFM) is still in its table. Split off,
    /// the pieces lack a delimiter row and neither is aligned.
    #[test]
    fn a_row_indented_within_the_gfm_limit_stays_in_its_table() {
        for n in 0..=3 {
            let src = format!(
                "| id | description |\n|---|---|\n{}| 1 | short |\n| 22 | longer |\n",
                " ".repeat(n)
            );
            assert_eq!(ext(&src), [(1, 4)], "{n} spaces split the table");
            let out = render(&src, 80);
            let w = out[0].chars().count();
            assert!(
                !out[1].contains("- ") && out[1].ends_with("---|"),
                "{n} spaces: rule is not a rule: {:?}",
                out[1]
            );
            assert_eq!(out[1].chars().count(), w, "{n} spaces: {out:#?}");
            assert_eq!(out[3].chars().count(), w, "{n} spaces: {out:#?}");
            // Indentation markdown ignores is still on screen: insertion only.
            assert_eq!(out[2].chars().count(), w + n, "{n} spaces: {out:#?}");
        }
    }

    /// Four spaces is an indented code block, which ends the table above it.
    /// Pins comrak's side of the GFM limit.
    #[test]
    fn a_row_indented_past_the_gfm_limit_is_not_in_the_table() {
        let src = "| id | description |\n|---|---|\n    | 1 | short |\n| 22 | longer |\n";
        let lines: Vec<String> = src.lines().map(ToString::to_string).collect();
        let bs = blocks::parse(src);
        assert!(bs.iter().all(|b| b.kind != Kind::TableRow || b.end() <= 2));
        assert_eq!(ext(src), [(1, 2)]);
        let tables = Tables::new(&lines, &blocks::parse_tree(src));
        assert!((3..=4).all(|l| tables.pads(l, 80).is_none()));
    }

    /// A tab after `>` is the same container as a space, so it must not stop the
    /// depth count.
    #[test]
    fn quote_markers_are_compared_by_depth_not_by_their_spacing() {
        let one = ">| q | w |\n> |---|---|\n>\t| e | r |\n>  | t | y |\n";
        assert_eq!(ext(one), [(1, 4)]);

        let two = "> | q | w |\n> |---|---|\n>\t> | e | r |\n>\t> |---|---|\n";
        assert_eq!(ext(two), [(1, 2), (3, 4)]);
    }

    #[test]
    fn the_delimiter_row_is_padded_with_its_own_rule() {
        let rule = &render(RAGGED, 80)[1];
        assert!(!rule.contains("- "), "{rule}");
        assert!(rule.contains(":---"), "{rule}");
        assert!(rule.ends_with("---|"), "{rule}");
    }

    #[test]
    fn rows_that_disagree_about_separator_spacing_still_line_up() {
        let out = render("|a|bb|\n|---|---|\n| ccc | d |\n", 40);
        let at = |l: &String, s: &str| l.find(s).unwrap();
        assert_eq!(at(&out[0], "a"), at(&out[2], "ccc"));
        assert_eq!(at(&out[0], "bb"), at(&out[2], "d"));
    }

    #[test]
    fn the_delimiter_row_decides_which_way_a_column_is_padded() {
        let out = render("| a | a | a |\n|---|--:|:-:|\n| xxx | xxx | xxx |\n", 40);
        // left: content at the left edge; right: at the right; centre: neither.
        assert!(out[0].starts_with("| a   |"), "{}", out[0]);
        assert!(out[0].contains("|   a |"), "{}", out[0]);
        assert!(out[0].contains("|  a  |"), "{}", out[0]);
    }

    #[test]
    fn an_already_aligned_table_is_not_touched() {
        let src = "| a  | bb |\n| -- | -- |\n| cc | d  |\n";
        let lines: Vec<String> = src.lines().map(ToString::to_string).collect();
        let tables = Tables::new(&lines, &blocks::parse_tree(src));
        assert!((1..=3).all(|l| tables.pads(l, 80).is_none()));
    }

    #[test]
    fn a_delimiter_row_inside_a_code_fence_is_not_a_table() {
        let src = "```\n| a | b |\n|---|---|\n| c | dddddd |\n```\n";
        let lines: Vec<String> = src.lines().map(ToString::to_string).collect();
        let tables = Tables::new(&lines, &blocks::parse_tree(src));
        assert!((1..=5).all(|l| tables.pads(l, 80).is_none()));
    }

    #[test]
    fn an_escaped_pipe_does_not_open_a_column() {
        assert_eq!(bars(r"| a \| b | c |"), [0, 9, 13]);
    }

    #[test]
    fn a_row_with_too_few_cells_is_padded_as_far_as_it_goes() {
        let out = render("| a | b |\n|---|---|\n| cccc |\n| e | ffff |\n", 40);
        assert_eq!(super::bars(&out[2]), super::bars(&out[3])[..2]);
    }
}
