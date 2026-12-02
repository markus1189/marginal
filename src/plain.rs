//! The fallback backend: a document no format-specific parser owns.
//!
//! One rule: a *paragraph* is a maximal run of consecutive non-blank lines, the
//! only structure every plain-text format agrees on. Navigation, selection,
//! commenting and the result JSON work from that alone. There is no syntax to
//! highlight and no hierarchy deeper than the three levels below.
//!
//! Unlike the markdown backend, `blocks`'s two coverage properties hold here for
//! every input, not just the fixtures: the units partition the line vector. None
//! of the counterexamples in `blocks`'s module doc apply, because there are no
//! constructs whose span could come out wrong.
//!
//! `document` > `paragraph` > `text`, one `text` node per line. `+`/`-` widen and
//! narrow along that, and `w`/`b` step between line starts. Word motion is not
//! modelled: no parser reported words, and inventing them would be a second,
//! lexical answer where markdown has an AST.
//!
//! # Known limitations, all inherent to knowing nothing
//!
//! * A heading with no blank line under it joins the paragraph below it. In
//!   LaTeX, `\section{Intro}` on the line above its first sentence is one unit
//!   with that sentence, and nothing in the bytes says it should not be.
//! * `blocks::questions` skips verbatim spans, and there are none here, so a `?`
//!   inside `\verb|x?|` or a `.. code-block::` is a stop that a format-specific
//!   backend would have suppressed.

use crate::blocks::{source_lines, Block, Kind, Pos, Span, TreeNode};
use crate::highlight::LineMarks;

/// The last column of `line`: 1-based, inclusive, a **byte** offset, never 0.
/// An empty line still has column 1 to end on. Same rule as `blocks::norm`, so
/// `App::slice` and the result JSON read plain and markdown spans alike.
fn end_col(lines: &[&str], line: usize) -> usize {
    lines
        .get(line.saturating_sub(1))
        .map_or(1, |l| l.len().max(1))
}

/// Maximal runs of consecutive non-blank lines, as 1-based inclusive
/// `(first, last)` pairs.
///
/// "Blank" is whitespace-only, the test `blocks`'s coverage property uses. A
/// narrower test here would leave some line in no unit, and the cursor would
/// fall back through `blocks::block_at` to a unit the reviewer was not looking
/// at.
fn runs(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let l = i + 1;
        match out.last_mut() {
            Some(last) if last.1 + 1 == l => last.1 = l,
            _ => out.push((l, l)),
        }
    }
    out
}

fn span_of(lines: &[&str], (first, last): (usize, usize)) -> Span {
    Span {
        start: Pos::new(first, 1),
        end: Pos::new(last, end_col(lines, last)),
    }
}

pub fn parse(src: &str) -> Vec<Block> {
    let lines = source_lines(src);
    runs(&lines)
        .into_iter()
        .enumerate()
        .map(|(id, run)| Block {
            id,
            kind: Kind::Paragraph,
            span: span_of(&lines, run),
        })
        .collect()
}

pub fn parse_tree(src: &str) -> TreeNode {
    let lines = source_lines(src);
    let total = lines.len().max(1);
    TreeNode {
        kind: Kind::Document,
        span: Span {
            start: Pos::new(1, 1),
            end: Pos::new(total, end_col(&lines, total)),
        },
        children: runs(&lines)
            .into_iter()
            .map(|run| TreeNode {
                kind: Kind::Paragraph,
                span: span_of(&lines, run),
                children: (run.0..=run.1)
                    .map(|l| TreeNode {
                        kind: Kind::Text,
                        span: span_of(&lines, (l, l)),
                        children: Vec::new(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// Nothing to tag, but one entry per source line regardless: that is
/// `highlight::marks`'s contract, and `ui` indexes it by line number.
pub fn marks(src: &str) -> Vec<LineMarks> {
    vec![LineMarks::new(); source_lines(src).len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::{block_at, containment_stack, next_inline, prev_inline, MIXED_ENDINGS};

    /// A LaTeX fragment. Nothing in it is parsed as LaTeX, which is the point.
    const TEX: &str = "\
\\section{Introduction}

This is a paragraph that runs
across two source lines.

\\begin{itemize}
  \\item first
  \\item second
\\end{itemize}
";

    fn flat(src: &str) -> Vec<(&'static str, usize, usize)> {
        parse(src)
            .into_iter()
            .map(|b| (b.kind.label(), b.start(), b.end()))
            .collect()
    }

    #[test]
    fn a_paragraph_is_a_run_of_non_blank_lines() {
        assert_eq!(
            flat(TEX),
            vec![
                ("paragraph", 1, 1),
                ("paragraph", 3, 4),
                ("paragraph", 6, 9),
            ]
        );
    }

    /// Structural here, so the corpus is not the whole claim. It still matters
    /// for the mixed line endings that put `source_lines` and `str::lines` out
    /// of step.
    #[test]
    fn every_non_blank_line_is_in_exactly_one_unit() {
        for src in [
            TEX,
            "",
            "\n\n\n",
            "one line",
            "no trailing newline",
            "   \nleading blank\n",
            "a\r\rb\n",
            "tabs\t\n \t \nafter a whitespace-only line\n",
        ]
        .into_iter()
        .chain(MIXED_ENDINGS.iter().copied())
        {
            let bs = parse(src);
            for (i, line) in source_lines(src).into_iter().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let n = bs.iter().filter(|b| b.contains_line(i + 1)).count();
                assert_eq!(n, 1, "line {} {line:?} is in {n} units of {src:?}", i + 1);
            }
        }
    }

    #[test]
    fn units_never_overlap_and_stay_ordered() {
        for src in [TEX, "a\nb\n\nc\n"]
            .into_iter()
            .chain(MIXED_ENDINGS.iter().copied())
        {
            for w in parse(src).windows(2) {
                assert!(w[0].span.end < w[1].span.start, "{:?} {:?}", w[0], w[1]);
            }
        }
    }

    /// A span ends at the line's **byte** length, so a multi-byte line ends past
    /// its character count, and `App::slice` cuts on that number. Getting it
    /// wrong panics on the first umlaut instead of answering wrongly.
    #[test]
    fn a_span_ends_on_the_last_byte_of_its_line_not_the_last_character() {
        let src = "prüfen\n";
        let b = parse(src);
        assert_eq!(b[0].span.end.col, 7, "6 characters, 7 bytes");
        assert_eq!(&src[b[0].span.start.col - 1..b[0].span.end.col], "prüfen");
    }

    #[test]
    fn a_document_with_nothing_in_it_has_no_units_but_still_has_a_tree() {
        for src in ["", "\n", "   \n\t\n"] {
            assert!(parse(src).is_empty(), "{src:?}");
            assert_eq!(block_at(&parse(src), 1), None, "{src:?}");
            let t = parse_tree(src);
            assert_eq!(t.kind.label(), "document");
            assert!(t.children.is_empty(), "{src:?}");
            assert_eq!(t.span.start, Pos::new(1, 1), "{src:?}");
        }
    }

    #[test]
    fn contracting_narrows_from_the_paragraph_to_the_line_under_the_cursor() {
        let t = parse_tree(TEX);
        let kinds: Vec<_> = containment_stack(&t, Pos::new(4, 3))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(kinds, vec!["text", "paragraph", "document"]);
    }

    /// Identical spans collapse to the outermost label, so expansion always
    /// visibly moves.
    #[test]
    fn identical_spans_collapse_so_expansion_always_visibly_moves() {
        let t = parse_tree("just one line\n");
        let kinds: Vec<_> = containment_stack(&t, Pos::new(1, 3))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(kinds, vec!["document"]);
    }

    #[test]
    fn a_cursor_on_a_blank_line_still_resolves_to_the_document() {
        let t = parse_tree(TEX);
        let stack = containment_stack(&t, Pos::new(2, 1));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].0, "document");
    }

    /// `text` is inline, so `w`/`b` have nodes to walk. `next_inline` and
    /// `prev_inline` must agree on line starts, or one of them strands the cursor.
    #[test]
    fn inline_motions_step_between_line_starts_and_terminate() {
        let t = parse_tree(TEX);
        let mut p = Pos::new(1, 1);
        let mut seen = Vec::new();
        while let Some(next) = next_inline(&t, p) {
            seen.push(next);
            p = next;
        }
        assert_eq!(
            seen,
            vec![
                Pos::new(3, 1),
                Pos::new(4, 1),
                Pos::new(6, 1),
                Pos::new(7, 1),
                Pos::new(8, 1),
                Pos::new(9, 1),
            ],
            "blank lines have no node, so they are stepped over"
        );
        assert_eq!(next_inline(&t, p), None);
        assert_eq!(prev_inline(&t, Pos::new(3, 1)), Some(Pos::new(1, 1)));
        assert_eq!(prev_inline(&t, Pos::new(1, 1)), None);
    }

    #[test]
    fn there_is_nothing_to_highlight_but_one_entry_per_line_all_the_same() {
        let m = marks(TEX);
        assert_eq!(m.len(), source_lines(TEX).len());
        assert!(m.iter().all(Vec::is_empty));
    }
}
