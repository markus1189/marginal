//! Line wrapping. `wrap_line` reports byte ranges, never strings: the source view
//! rebases marks onto each row, which is only correct if a row is a byte window
//! of the line. Do not swap in `Paragraph::wrap`: callers need the exact row
//! count, and `trim: true` eats the indentation.
//!
//! Every width here is one of two measures that disagree. `cells_claimed` is
//! `Span::width()`; `cells_drawn` is what the terminal draws, which adds a column
//! for each halfwidth dakuten (`ｶﾞ` is 1 claimed, 2 drawn). Fit a pane with
//! `cells_drawn`, the measure ratatui cuts by. Size a title with `cells_claimed`:
//! `shorten_path` relies on that, so do not tidy it to `cells_drawn`.

use ratatui::buffer::CellWidth as _;
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation as _;

pub fn cells_claimed(s: &str) -> usize {
    Span::raw(s).width()
}

pub fn cells_drawn(s: &str) -> usize {
    // Fast path past `cell_width`'s debug_assert on ASCII controls: callers measure
    // unsanitised text, so a stray `\x0c` reaches here.
    if s.len() == 1 {
        return 1;
    }
    usize::from(s.cell_width())
}

/// ratatui drops control-character graphemes, but every measure here charges them
/// a cell, and bidi overrides reorder the row. A replacement must keep the byte
/// length and take one cell, or JSON columns drift. `\n` stays: the peek overlay
/// splits on it.
pub const fn placeholder(c: char) -> Option<char> {
    match c {
        '\t' => Some(' '),
        '\n' => None,
        '\0'..='\x1f' | '\x7f' => Some('?'),
        '\u{80}'..='\u{9f}' | '\u{61c}' => Some('\u{bf}'),
        '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
            Some('\u{fffd}')
        }
        _ => None,
    }
}

pub fn visible(s: &str) -> String {
    s.chars().map(|c| placeholder(c).unwrap_or(c)).collect()
}

#[cfg(test)]
thread_local! {
    pub static WRAPPED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The `Src` pieces of a row concatenate to an in-order window of the line,
/// dropping nothing: `draw_source` and `cursor_row` rely on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    Src(usize, usize),
    /// No byte of its own: `anchor` names the byte whose style it borrows.
    Pad {
        n: usize,
        fill: char,
        anchor: usize,
    },
}

pub type Row = Vec<Piece>;

pub fn row_start(row: &Row) -> usize {
    row.iter()
        .find_map(|p| match *p {
            Piece::Src(s, _) => Some(s),
            Piece::Pad { .. } => None,
        })
        .unwrap_or(0)
}

pub fn row_end(row: &Row) -> usize {
    row.iter()
        .rev()
        .find_map(|p| match *p {
            Piece::Src(_, e) => Some(e),
            Piece::Pad { .. } => None,
        })
        .unwrap_or(0)
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in text.split('\n') {
        // Capped at half the pane so that `width - indent >= 1`.
        let indent = hang_indent(line).min(width / 2);
        let pad = " ".repeat(indent);
        for (i, (s, e)) in wrap_line(line, width, width - indent)
            .into_iter()
            .enumerate()
        {
            if i == 0 {
                out.push(line[s..e].to_string());
            } else {
                out.push(format!("{pad}{}", &line[s..e]));
            }
        }
    }
    out
}

pub fn wrap_source(line: &str, width: usize) -> (Vec<Row>, usize) {
    if width == 0 {
        return (vec![vec![Piece::Src(0, line.len())]], 0);
    }
    let indent = hang_indent(line).min(width / 2);
    let rows = wrap_line(line, width, width - indent)
        .into_iter()
        .map(|(s, e)| vec![Piece::Src(s, e)])
        .collect();
    (rows, indent)
}

/// Cells a continuation row is padded by, so text lines up under text, not under
/// a bullet or `>`. Display only: `wrap_line` ranges never contain padding.
pub fn hang_indent(line: &str) -> usize {
    // Spaces and `>` are one byte and one cell each, so bytes are cells here.
    let n = line.len() - line.trim_start_matches([' ', '>']).len();
    let rest = &line[n..];
    let spaces = |s: &str| s.len() - s.trim_start_matches(' ').len();

    if let Some(r) = rest.strip_prefix(['-', '*', '+']) {
        if r.starts_with(' ') {
            return n + 1 + spaces(r);
        }
    }
    let d = rest.chars().take_while(char::is_ascii_digit).count();
    if d > 0 {
        if let Some(r) = rest[d..].strip_prefix(['.', ')']) {
            if r.starts_with(' ') {
                return n + d + 1 + spaces(r);
            }
        }
    }
    n
}

fn units(line: &str) -> Vec<(usize, usize, usize)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let ws = i;
        while i < line.len() && b[i] != b' ' {
            i += 1;
            while i < line.len() && !line.is_char_boundary(i) {
                i += 1;
            }
        }
        let we = i;
        while i < line.len() && b[i] == b' ' {
            i += 1;
        }
        out.push((ws, we, i - we));
    }
    out
}

/// Per grapheme cluster, not per `char`: `✔\u{FE0F}` draws two cells but counts
/// one per char, so a row of them would pack to twice the pane.
fn prefix_cells(s: &str, limit: usize) -> usize {
    let (mut n, mut w) = (0usize, 0usize);
    for g in s.graphemes(true) {
        let cw = cells_drawn(g);
        if w + cw > limit {
            break;
        }
        w += cw;
        n += g.len();
    }
    n
}

/// Offsets are grapheme boundaries: a break inside a cluster splits an emoji sequence.
fn break_points(word: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut prev_wide = false;
    for (i, g) in word.grapheme_indices(true) {
        let wide = cells_drawn(g) > 1;
        if wide && prev_wide && i > 0 {
            out.push(i);
        }
        prev_wide = wide;
        if matches!(
            g,
            "/" | "-" | "_" | "." | "," | ";" | ":" | "?" | "&" | "=" | "#"
        ) {
            let after = i + g.len();
            if after < word.len() {
                out.push(after);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Trailing spaces stay outside every range, so they overhang rather than take a row.
pub fn wrap_line(line: &str, first: usize, rest: usize) -> Vec<(usize, usize)> {
    #[cfg(test)]
    WRAPPED_BYTES.with(|n| n.set(n.get() + line.len()));
    if first == 0 || rest == 0 {
        return Vec::new();
    }
    let units = units(line);
    if units.is_empty() {
        return vec![(0, 0)];
    }

    let mut rows: Vec<(usize, usize)> = Vec::new();
    let (mut start, mut cur_end, mut w, mut limit) = (0usize, 0usize, 0usize, first);
    macro_rules! brk {
        ($at:expr) => {
            if cur_end > start {
                rows.push((start, cur_end));
                limit = rest;
                start = $at;
                cur_end = $at;
                w = 0;
            } else {
                // Nothing placed yet, so `start..$at` is this line's indentation. It
                // needs no row of its own, but a byte in no row is a mark the source
                // view cannot find.
                let mut p = start;
                while cells_drawn(&line[p..$at]) >= limit {
                    let n = prefix_cells(&line[p..$at], limit);
                    if n == 0 {
                        break;
                    }
                    rows.push((p, p + n));
                    limit = rest;
                    p += n;
                }
                start = p;
                cur_end = p;
                w = cells_drawn(&line[p..$at]);
            }
        };
    }

    for (s, e, sp) in units {
        let ww = cells_drawn(&line[s..e]);
        if w > 0 && w + ww > limit {
            brk!(s);
        }
        if w + ww > limit {
            let mut prev = s;
            let stops = break_points(&line[s..e])
                .into_iter()
                .map(|b| s + b)
                .chain(std::iter::once(e));
            for bp in stops {
                let sw = cells_drawn(&line[prev..bp]);
                if w > 0 && w + sw > limit {
                    brk!(prev);
                }
                // `w + sw`, not `sw`: a no-op `brk!` leaves the indentation in `w`.
                if w + sw > limit {
                    let mut j = prev;
                    for g in line[prev..bp].graphemes(true) {
                        let cw = cells_drawn(g);
                        // Not `brk!`: this loop sets `cur_end` on every character itself.
                        if w > 0 && w + cw > limit {
                            if j > start {
                                rows.push((start, j));
                                limit = rest;
                            }
                            start = j;
                            w = 0;
                        }
                        w += cw;
                        j += g.len();
                        cur_end = j;
                    }
                } else {
                    w += sw;
                    cur_end = bp;
                }
                prev = bp;
            }
        } else {
            w += ww;
            cur_end = e;
        }
        w += sp;
    }
    rows.push((start, cur_end));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_measures_part_company_at_the_halfwidth_sound_marks() {
        for s in [
            "",
            "abc",
            "日本語",
            "e\u{301}",
            "ｶ\u{3099}",
            "ガ",
            "✔\u{FE0F}",
        ] {
            assert_eq!(
                cells_claimed(s),
                cells_drawn(s),
                "the two measures should agree on {s:?}"
            );
        }
        for (s, claimed, drawn) in [("ｶﾞ", 1, 2), ("ﾊﾟ", 1, 2), ("あﾞ", 2, 3)] {
            assert_eq!(cells_claimed(s), claimed, "claimed width of {s:?}");
            assert_eq!(cells_drawn(s), drawn, "drawn width of {s:?}");
        }
    }

    #[test]
    fn cells_drawn_answers_for_a_control_byte_rather_than_asserting_on_it() {
        for b in 0u8..=0x7f {
            let mut buf = [0u8; 4];
            let s = char::from(b).encode_utf8(&mut buf);
            assert_eq!(cells_drawn(s), 1, "one-byte {b:#04x}");
        }
        let line: String = (0u8..0x20)
            .filter(|&b| b != b'\r' && b != b'\n')
            .map(char::from)
            .collect();
        let rows = wrap_line(&line, 4, 4);
        let kept: String = rows.iter().map(|&(s, e)| &line[s..e]).collect();
        assert_eq!(kept, line, "control bytes dropped by the wrapper");
    }

    #[test]
    fn a_wrapped_row_fits_the_pane_in_the_cells_the_terminal_draws() {
        let line = "ｶﾞ".repeat(200);
        assert_eq!(
            wrap_line(&line, 34, 34).len(),
            12,
            "200 two-cell clusters do not fit in 6 rows of 34 cells"
        );
        for width in 1usize..=60 {
            let rows = wrap_line(&line, width, width);
            for &(s, e) in &rows {
                let seg = &line[s..e];
                assert!(
                    cells_drawn(seg) <= width || seg.graphemes(true).count() == 1,
                    "width {width}: a row of {} drawn cells in a {width}-cell pane",
                    cells_drawn(seg)
                );
            }
            let kept: String = rows.iter().map(|&(s, e)| &line[s..e]).collect();
            assert_eq!(kept, line, "dropped bytes at width {width}");
        }
    }

    #[test]
    fn wrap_preserves_every_character_and_the_indentation() {
        for width in [1usize, 3, 12, 40] {
            let text = "    - a nested item with several words\nand a second line";
            let rows = wrap(text, width);
            let rebuilt: String = rows.join("").replace(' ', "");
            assert_eq!(rebuilt, text.replace([' ', '\n'], ""), "width {width}");
            assert!(
                rows[0].starts_with(' ') || width < 4,
                "lost indent at {width}"
            );
            for r in &rows {
                assert!(
                    cells_drawn(r) <= width || width == 0,
                    "row over width: {r:?}"
                );
            }
        }
    }

    #[test]
    fn a_break_never_spends_a_row_on_the_space_it_broke_at() {
        assert_eq!(wrap("abcde fghij", 5), ["abcde", "fghij"]);
        assert!(!wrap("the quick brown fox jumps over the lazy dog", 9)
            .iter()
            .any(|r| r.trim().is_empty()));
    }

    #[test]
    fn trailing_space_does_not_invent_a_row() {
        assert_eq!(wrap("hello ", 5), ["hello"]);
        assert_eq!(wrap("ab  ", 5), ["ab"]);
        assert_eq!(wrap("a\n\nb", 5), ["a", "", "b"]);
    }

    #[test]
    fn continuation_rows_line_up_under_the_text_not_the_bullet() {
        let rows = wrap("    - a nested item with several words", 20);
        assert_eq!(rows[0], "    - a nested item");
        for r in &rows[1..] {
            assert!(r.starts_with("      "), "{r:?}");
            assert!(cells_drawn(r) <= 20, "{r:?}");
        }
        assert_eq!(wrap("12. ordered item here", 12)[1], "    item");
        assert_eq!(wrap("> quoted text that runs on", 12)[1], "  text that");
    }

    #[test]
    fn an_over_wide_word_breaks_at_its_own_separators_first() {
        let rows = wrap("see https://example.dev/a/very/long/path here", 12);
        assert!(rows.iter().any(|r| r.ends_with('/')), "{rows:?}");
        for r in &rows {
            assert!(cells_drawn(r) <= 12, "{r:?}");
        }
        assert!(wrap(&"x".repeat(30), 10).len() >= 3);
    }

    #[test]
    fn wrap_line_ranges_are_ordered_windows_into_the_source_line() {
        for line in [
            "    - a nested item with several words",
            "see https://example.dev/a/very/long/path here",
            "日本語のテキストはここで折り返す",
            "trailing spaces   ",
            "",
        ] {
            for width in [1usize, 4, 12, 40] {
                let rows = wrap_line(line, width, width);
                assert_eq!(rows[0].0, 0, "uncovered head in {line:?} at {width}");
                let mut prev = 0;
                for &(s, e) in &rows {
                    assert!(s <= e && e <= line.len(), "{line:?} {width} {s}..{e}");
                    assert!(s >= prev, "rows go backwards in {line:?} at {width}");
                    assert!(line.is_char_boundary(s) && line.is_char_boundary(e));
                    assert!(
                        cells_drawn(&line[s..e]) <= width || line[s..e].chars().count() == 1,
                        "over width: {:?}",
                        &line[s..e]
                    );
                    prev = e;
                }
                let kept: String = rows.iter().map(|&(s, e)| &line[s..e]).collect();
                assert_eq!(
                    kept.replace(' ', ""),
                    line.replace(' ', ""),
                    "dropped text in {line:?} at {width}"
                );
            }
        }
    }

    #[test]
    fn an_over_wide_first_word_keeps_the_lines_indentation() {
        let fits = |line: &str, first: usize, rest: usize| {
            let rows = wrap_line(line, first, rest);
            assert_eq!(
                rows[0].0, 0,
                "uncovered indent, {line:?} at {first}: {rows:?}"
            );
            let kept: String = rows.iter().map(|&(s, e)| &line[s..e]).collect();
            assert_eq!(kept, line, "dropped bytes, {line:?} at {first}");
            for (i, &(s, e)) in rows.iter().enumerate() {
                let limit = if i == 0 { first } else { rest };
                assert!(
                    cells_drawn(&line[s..e]) <= limit,
                    "over width, {line:?} at {first}/{rest}: row {i} is {:?}",
                    &line[s..e]
                );
            }
        };

        let line = "        https://example.com/some/long/path";
        // Widths 9 to 13: the carried indentation plus `https:` fits each segment
        // alone but not summed, so only the sum check catches it.
        for width in [9usize, 10, 11, 12, 13, 20, 34, 42, 48] {
            fits(line, width, width);
        }
        assert!(wrap(line, 48)[0].starts_with("        "), "lost the indent");

        fits("     abcdefgh", 8, 8);
        fits("  x本", 3, 2);
    }

    #[test]
    fn indentation_that_cannot_share_with_even_one_character_takes_a_row() {
        assert_eq!(wrap_line("  本", 3, 3), [(0, 2), (2, 5)]);
    }

    #[test]
    fn indentation_wider_than_the_pane_spills_into_its_own_rows() {
        let line = "          x";
        let rows = wrap_line(line, 4, 4);
        assert_eq!(rows[0].0, 0);
        let kept: String = rows.iter().map(|&(s, e)| &line[s..e]).collect();
        assert_eq!(kept, line);
        for &(s, e) in &rows {
            assert!(
                cells_drawn(&line[s..e]) <= 4,
                "over width: {:?}",
                &line[s..e]
            );
        }
    }

    #[test]
    fn wrap_hard_cuts_a_word_wider_than_the_pane() {
        let rows = wrap("see https://example.dev/a/very/long/path/indeed here", 12);
        assert!(rows.len() > 3, "{rows:?}");
        for r in &rows {
            assert!(cells_drawn(r) <= 12, "{r:?}");
        }
    }

    #[test]
    fn wrap_survives_multibyte_and_a_zero_width_pane() {
        assert_eq!(wrap("Prüfen köde — ✓ fertig", 0), [] as [String; 0]);
        let rows = wrap("Prüfen köde — ✓ fertig", 7);
        for r in &rows {
            assert!(cells_drawn(r) <= 7, "{r:?}");
        }
    }

    #[test]
    fn a_placeholder_keeps_the_byte_length_and_takes_one_cell() {
        let mut replaced = 0;
        for c in (0u32..0x3000).filter_map(char::from_u32) {
            if let Some(p) = placeholder(c) {
                replaced += 1;
                assert_eq!(p.len_utf8(), c.len_utf8(), "{c:?} -> {p:?}");
                let mut buf = [0u8; 4];
                assert_eq!(cells_drawn(p.encode_utf8(&mut buf)), 1, "{p:?}");
                assert_eq!(cells_claimed(p.encode_utf8(&mut buf)), 1, "{p:?}");
            }
        }
        // 32 C0 minus `\n`, DEL, 32 C1, ALM, LRM/RLM, 7 at U+2028, 4 isolates.
        assert_eq!(replaced, 31 + 1 + 32 + 1 + 2 + 7 + 4);
        let line = "a\tb\x07c\u{85}d\u{202e}e\u{2067}f";
        assert_eq!(visible(line).len(), line.len());
        assert_eq!(visible(line), "a b?c¿d\u{fffd}e\u{fffd}f");
        // ZWJ is not a control and must survive, or emoji families split.
        assert_eq!(visible("👩\u{200d}👩"), "👩\u{200d}👩");
    }

    #[test]
    fn a_row_of_emoji_sequences_fits_the_pane_it_was_wrapped_for() {
        for (unit, cells) in [
            ("✔\u{FE0F}", 2),
            ("1\u{FE0F}\u{20E3}", 2),
            ("👩\u{200D}👩\u{200D}👧\u{200D}👦", 2),
            ("e\u{301}", 1),
        ] {
            assert_eq!(cells_drawn(unit), cells, "{unit:?}");
            let line = unit.repeat(12);
            for width in [2usize, 3, 5, 6, 7, 11, 24] {
                let rows = wrap_line(&line, width, width);
                let mut kept = String::new();
                for &(s, e) in &rows {
                    let seg = &line[s..e];
                    assert!(
                        cells_drawn(seg) <= width,
                        "{unit:?} at {width}: a row of {} cells",
                        cells_drawn(seg)
                    );
                    assert!(seg.graphemes(true).all(|g| g == unit), "split cluster");
                    kept.push_str(seg);
                }
                assert_eq!(kept, line, "{unit:?} at {width}: dropped bytes");
                assert_eq!(
                    rows.len(),
                    12usize.div_ceil(width / cells),
                    "{unit:?} at {width}"
                );
            }
        }
    }
}
