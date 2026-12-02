//! Markdown highlighting from the AST `blocks` already built: no second parser,
//! no regexes. Tags name a style; `ui` maps them to colours.
//!
//! Marks are emitted parent-before-child and the renderer lets later marks win,
//! so a `strong` run inside a blockquote overrides the quote's styling.

use crate::blocks::{Kind, TreeNode};

/// `(start_byte, end_byte, tag)` ranges for one line.
pub type LineMarks = Vec<(usize, usize, &'static str)>;

const fn tag_of(kind: Kind) -> Option<&'static str> {
    Some(match kind {
        Kind::Heading { .. } => "heading",
        Kind::Code => "code",
        Kind::CodeSpan => "code-span",
        Kind::Link => "link",
        Kind::Image => "image",
        Kind::Strong => "strong",
        Kind::Emph => "emph",
        Kind::Strike => "strike",
        Kind::Html | Kind::HtmlInline => "html",
        Kind::Hr => "hr",
        Kind::FrontMatter => "front-matter",
        Kind::BlockQuote => "quote",
        Kind::TableRow => "table",
        Kind::TableCell => "cell",
        // Paragraphs, lists, items and text runs carry no styling of their own;
        // tagging them would flatten everything nested inside.
        Kind::Document
        | Kind::Section { .. }
        | Kind::Paragraph
        | Kind::Table
        | Kind::Footnote
        | Kind::ListItem { .. }
        | Kind::List
        | Kind::Text => return None,
    })
}

/// Only sound for a heading comrak parsed as ATX: for a setext heading the same
/// run at the start column is text, not a marker.
fn heading_marker_len(line: &str) -> usize {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if hashes == 0 {
        return 0;
    }
    let rest = &line[hashes..];
    hashes + rest.len() - rest.trim_start_matches(' ').len()
}

/// Fallback for a list item with no content on its start line (`-` alone, or
/// `- [x]` with nothing after it). Otherwise `walk` uses comrak's child column.
/// Only a checkbox can follow the marker in that case, so the checkbox rule
/// below is never asked a question it can get wrong.
fn list_marker_len(line: &str, from: usize) -> usize {
    let Some(rest) = line.get(from..) else {
        return 0;
    };
    let mut i = 0;
    let b = rest.as_bytes();
    if b.first().is_some_and(|c| matches!(c, b'-' | b'*' | b'+')) {
        i = 1;
    } else {
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == 0 || !b.get(i).is_some_and(|c| matches!(c, b'.' | b')')) {
            return 0;
        }
        i += 1;
    }
    while b.get(i).is_some_and(|c| matches!(c, b' ' | b'\t')) {
        i += 1;
    }
    // Task checkbox. comrak's tasklist scanner requires whitespace or end of line
    // after the `]`; without it this is ordinary text. `[`, the marker and `]` are
    // ASCII, so `i += 3` stays on a char boundary.
    if b.get(i) == Some(&b'[')
        && b.get(i + 1)
            .is_some_and(|c| matches!(c, b' ' | b'x' | b'X'))
        && b.get(i + 2) == Some(&b']')
        && b.get(i + 3).is_none_or(|c| matches!(c, b' ' | b'\t'))
    {
        i += 3;
        while b.get(i).is_some_and(|c| matches!(c, b' ' | b'\t')) {
            i += 1;
        }
    }
    i
}

/// Container chrome at the head of a continuation line (quote markers,
/// indentation), capped at `lead`, the node's start column. comrak reports
/// continuation lines from column 1, so the cap keeps indentation deeper than
/// the node's own as content. Unlike `App::slice`, this also skips the spaces
/// that stand in for a list marker, which an underline would otherwise cover.
fn chrome_len(text: &str, lead: usize) -> usize {
    text.bytes()
        .take(lead)
        .take_while(|b| matches!(b, b'>' | b' ' | b'\t'))
        .count()
}

fn fence_at(line: &str, from: usize) -> Option<(u8, usize)> {
    let rest = line.get(from..)?.as_bytes();
    let c = *rest.first().filter(|c| matches!(c, b'`' | b'~'))?;
    let n = rest.iter().take_while(|b| **b == c).count();
    (n >= 3).then_some((c, n))
}

fn is_diff_fence(line: &str, from: usize, (_, n): (u8, usize)) -> bool {
    line.get(from + n..)
        .and_then(|info| info.split_whitespace().next())
        .is_some_and(|w| w.eq_ignore_ascii_case("diff") || w.eq_ignore_ascii_case("patch"))
}

/// `@@ -a,b +c,d @@` → `(b, d)`. `None` for a header this cannot read; the
/// caller then treats the hunk as having no known end.
fn hunk_counts(header: &str) -> Option<(usize, usize)> {
    let mut it = header.split_whitespace().skip(1);
    let count = |s: &str, sign: char| -> Option<usize> {
        let s = s.strip_prefix(sign)?;
        s.split_once(',').map_or(Some(1), |(_, n)| n.parse().ok())
    };
    Some((count(it.next()?, '-')?, count(it.next()?, '+')?))
}

/// Per-line tags for a ```` ```diff ```` or ```` ```patch ```` fence body:
/// `diff-add`, `diff-del`, `diff-hunk`, and `diff-meta` for the `---`/`+++` pair.
/// Emitted after the fence's `code` mark so they win over it.
///
/// A removed line starting `--` reads as `---`, like a file header. As `git
/// apply` decides it: inside a hunk whose header gave counts, a line is body
/// until those counts run out. Outside one, `---` is a header only when `+++`
/// follows. The second case is what the bare hunk bodies from the
/// `/marginal-diff` launcher need.
fn diff_marks(code: &TreeNode, lines: &[&str], out: &mut [LineMarks]) {
    let span = code.span;
    let lead = span.start.col - 1;
    let opener = lines.get(span.start.line - 1).copied().unwrap_or("");
    let Some(fence) = fence_at(opener, lead) else {
        return; // an indented code block has no info string
    };
    if !is_diff_fence(opener, lead, fence) {
        return;
    }
    // The last line is a closing fence unless the block ran to the end of
    // its container unclosed.
    let body_of = |l: usize| {
        let text = lines.get(l - 1).copied().unwrap_or("");
        let a = chrome_len(text, lead);
        (text, a)
    };
    let mut last = span.end.line;
    if last > span.start.line {
        let (text, a) = body_of(last);
        let t = text[a..].trim_matches([' ', '\t']);
        if t.len() >= fence.1 && t.bytes().all(|b| b == fence.0) {
            last -= 1;
        }
    }

    // Lines left in the current hunk, old side and new side; `None` for a
    // hunk whose header did not say.
    let mut hunk: Option<Option<(usize, usize)>> = None;
    let mut l = span.start.line + 1;
    while l <= last {
        let (text, a) = body_of(l);
        let body = &text[a..];
        let len = text.len();
        let next = (l < last).then(|| {
            let (t, b) = body_of(l + 1);
            &t[b..]
        });
        let tag = if body.starts_with("@@") {
            hunk = Some(hunk_counts(body));
            "diff-hunk"
        } else if let Some(Some((o, n))) = hunk
            .as_mut()
            .filter(|h| matches!(h, Some((o, n)) if *o + *n > 0))
        {
            match body.as_bytes().first() {
                Some(b'+') => {
                    *n = n.saturating_sub(1);
                    "diff-add"
                }
                Some(b'-') => {
                    *o = o.saturating_sub(1);
                    "diff-del"
                }
                Some(b'\\') => "",
                _ => {
                    *o = o.saturating_sub(1);
                    *n = n.saturating_sub(1);
                    ""
                }
            }
        } else if body.starts_with("---") && next.is_some_and(|n| n.starts_with("+++")) {
            let (t, b) = body_of(l + 1);
            add(out, l, a, len, "diff-meta");
            add(out, l + 1, b, t.len(), "diff-meta");
            hunk = None;
            l += 2;
            continue;
        } else if body.starts_with('+') {
            "diff-add"
        } else if body.starts_with('-') {
            "diff-del"
        } else {
            ""
        };
        if !tag.is_empty() {
            add(out, l, a, len, tag);
        }
        l += 1;
    }
}

fn add(out: &mut [LineMarks], line: usize, a: usize, b: usize, tag: &'static str) {
    if b > a {
        if let Some(row) = out.get_mut(line.saturating_sub(1)) {
            row.push((a, b, tag));
        }
    }
}

fn walk(node: &TreeNode, lines: &[&str], out: &mut Vec<LineMarks>) {
    for child in &node.children {
        let span = child.span;

        if let Some(tag) = tag_of(child.kind) {
            let lead = span.start.col - 1;
            for line in span.start.line..=span.end.line {
                let text = lines.get(line - 1).copied().unwrap_or("");
                if let Some((a, b)) = span.byte_range_on(line, text.len()) {
                    let a = if line == span.start.line {
                        a
                    } else {
                        chrome_len(text, lead)
                    };
                    add(out, line, a, b, tag);
                }
            }
        }

        // Markers get their own, dimmer tag. Pushed after the node's own mark
        // so they win, and before the children so real content still wins.
        match child.kind {
            // ATX only: a setext heading's first line is text, so its `#` run is
            // not a marker. comrak knows which form it parsed; the run cannot tell.
            Kind::Heading { setext: false, .. } => {
                // From the heading's start: it may be indented or sit in a container.
                let l = lines.get(span.start.line - 1).copied().unwrap_or("");
                let from = span.start.col - 1;
                let n = l.get(from..).map_or(0, heading_marker_len);
                add(out, span.start.line, from, from + n, "heading-marker");
            }
            Kind::Code => diff_marks(child, lines, out),
            Kind::ListItem { .. } => {
                // The marker ends where the first child starts: comrak's column
                // already sits after the bullet, its padding and any task checkbox.
                // Re-deciding the checkbox with a byte scan disagreed with comrak.
                let l = lines.get(span.start.line - 1).copied().unwrap_or("");
                let from = span.start.col - 1;
                let to = child
                    .children
                    .first()
                    .filter(|c| c.span.start.line == span.start.line)
                    .map_or_else(
                        // No content on this line to end the marker: `-` alone,
                        // or `- [x]` with nothing after it.
                        || from + list_marker_len(l, from),
                        |c| c.span.start.col - 1,
                    )
                    .min(l.len());
                add(out, span.start.line, from, to, "list-marker");
            }
            _ => {}
        }

        walk(child, lines, out);
    }
}

pub fn marks(tree: &TreeNode, src: &str) -> Vec<LineMarks> {
    let lines = crate::blocks::source_lines(src);
    let mut out = vec![LineMarks::new(); lines.len()];
    walk(tree, &lines, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::parse_tree;

    fn tags(src: &str, line: usize) -> LineMarks {
        marks(&parse_tree(src), src)
            .get(line - 1)
            .cloned()
            .unwrap_or_default()
    }

    /// Compares whole mark lists, not `contains`: `contains` cannot see a mark
    /// that should not be there.
    fn every_case(cases: &[(&str, LineMarks)]) {
        let bad: Vec<String> = cases
            .iter()
            .filter(|(src, want)| tags(src, 1) != *want)
            .map(|(src, want)| format!("{src:?}\n    want {want:?}\n     got {:?}", tags(src, 1)))
            .collect();
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn heading_is_tagged_and_its_hashes_are_separate() {
        assert_eq!(
            tags("## Steps here\n", 1),
            vec![(0, 13, "heading"), (0, 3, "heading-marker")]
        );
    }

    #[test]
    fn a_heading_that_is_not_flush_left_still_has_a_marker() {
        every_case(&[
            (
                "## Steps\n",
                vec![(0, 8, "heading"), (0, 3, "heading-marker")],
            ),
            (
                "  # Indented\n",
                vec![(2, 12, "heading"), (2, 4, "heading-marker")],
            ),
            (
                "   # three spaces\n",
                vec![(3, 17, "heading"), (3, 5, "heading-marker")],
            ),
            ("    # four spaces\n", vec![(4, 17, "code")]),
            (
                "> # Quoted\n",
                vec![
                    (0, 10, "quote"),
                    (2, 10, "heading"),
                    (2, 4, "heading-marker"),
                ],
            ),
            (
                "- # In a list item\n",
                vec![
                    (0, 2, "list-marker"),
                    (2, 18, "heading"),
                    (2, 4, "heading-marker"),
                ],
            ),
        ]);
    }

    #[test]
    fn a_setext_heading_has_no_hashes_to_dim() {
        every_case(&[
            ("Setext\n===\n", vec![(0, 6, "heading")]),
            ("#hashtag\n===\n", vec![(0, 8, "heading")]),
            ("  #not-atx\n  ---\n", vec![(2, 10, "heading")]),
            (
                "> #hashtag\n> ===\n",
                vec![(0, 10, "quote"), (2, 10, "heading")],
            ),
            (
                "> ####### seven\n> ===\n",
                vec![(0, 15, "quote"), (2, 15, "heading")],
            ),
            (
                "- #hashtag\n  ===\n",
                vec![(0, 2, "list-marker"), (2, 10, "heading")],
            ),
        ]);
    }

    #[test]
    fn list_marker_is_separated_from_the_item_text() {
        let src = "- item a\n";
        assert!(tags(src, 1).contains(&(0, 2, "list-marker")));
    }

    #[test]
    fn task_checkbox_counts_as_part_of_the_marker() {
        every_case(&[
            ("- [ ] Add validation\n", vec![(0, 6, "list-marker")]),
            ("- [x] Done\n", vec![(0, 6, "list-marker")]),
            ("- [X] Done\n", vec![(0, 6, "list-marker")]),
            ("1. [x] ordered\n", vec![(0, 7, "list-marker")]),
            (
                "> - [x] quoted\n",
                vec![(0, 14, "quote"), (2, 8, "list-marker")],
            ),
        ]);
        assert_eq!(
            tags("- outer\n  - [x] inner\n", 2),
            vec![(2, 8, "list-marker")]
        );
    }

    #[test]
    fn a_checkbox_needs_whitespace_after_it_to_be_one() {
        every_case(&[
            // Not checkboxes: comrak parsed every one of these as a plain item
            // whose text starts at the `[`.
            ("- [x]and\n", vec![(0, 2, "list-marker")]),
            ("- [a] text\n", vec![(0, 2, "list-marker")]),
            ("- [x](b) t\n", vec![(0, 2, "list-marker"), (2, 8, "link")]),
            // Five spaces after the bullet: an indented code block, not a task.
            (
                "-     [x] a\n",
                vec![(0, 6, "list-marker"), (6, 11, "code")],
            ),
            ("-\t[x] a\n", vec![(0, 6, "list-marker")]),
            ("- [x]\ttab after\n", vec![(0, 6, "list-marker")]),
            // comrak's scanner consumes exactly one space after the `]`; the
            // second belongs to the paragraph, whose text is " a".
            ("-  [x]  a\n", vec![(0, 7, "list-marker")]),
            // No child on this line to measure against, so the byte scan answers.
            ("- [x]\n", vec![(0, 5, "list-marker")]),
            ("-\n", vec![(0, 1, "list-marker")]),
        ]);
    }

    #[test]
    fn a_one_character_link_label_is_not_a_checkbox() {
        assert_eq!(tags("- [a] text\n", 1), vec![(0, 2, "list-marker")]);
        assert_eq!(tags("- [ab] text\n", 1), vec![(0, 2, "list-marker")]);
    }

    #[test]
    fn ordered_list_markers_are_recognised() {
        assert!(tags("1. first\n", 1).contains(&(0, 3, "list-marker")));
        assert!(tags("12) twelfth\n", 1).contains(&(0, 4, "list-marker")));
    }

    #[test]
    fn nested_item_marker_starts_at_its_own_indent() {
        let src = "- outer\n  - inner\n";
        let m = tags(src, 2);
        assert!(m.contains(&(2, 4, "list-marker")), "{m:?}");
    }

    #[test]
    fn inline_spans_are_tagged_with_their_delimiters() {
        let src = "Use `code` and **bold** and *soft*.\n";
        let m = tags(src, 1);
        assert!(m
            .iter()
            .any(|(a, b, t)| *t == "code-span" && &src[*a..*b] == "`code`"));
        assert!(m
            .iter()
            .any(|(a, b, t)| *t == "strong" && &src[*a..*b] == "**bold**"));
        assert!(m
            .iter()
            .any(|(a, b, t)| *t == "emph" && &src[*a..*b] == "*soft*"));
    }

    #[test]
    fn links_are_tagged_across_label_and_target() {
        let src = "See [the docs](https://example.com) now.\n";
        let m = tags(src, 1);
        assert!(m
            .iter()
            .any(|(a, b, t)| *t == "link" && &src[*a..*b] == "[the docs](https://example.com)"));
    }

    #[test]
    fn a_fence_is_tagged_on_every_line_including_both_delimiters() {
        let src = "```go\nfmt.Println()\n```\n";
        for line in 1..=3 {
            assert!(
                tags(src, line).iter().any(|(_, _, t)| *t == "code"),
                "line {line} untagged"
            );
        }
    }

    #[test]
    fn a_heading_inside_a_fence_is_code_not_heading() {
        let src = "```\n# not a heading\n```\n";
        let m = tags(src, 2);
        assert!(m.iter().any(|(_, _, t)| *t == "code"));
        assert!(!m.iter().any(|(_, _, t)| t.starts_with("heading")));
    }

    #[test]
    fn nested_emphasis_is_emitted_after_its_container_so_it_wins() {
        let src = "> quoted **bold** text\n";
        let m = tags(src, 1);
        let quote = m.iter().position(|(_, _, t)| *t == "quote").unwrap();
        let strong = m.iter().position(|(_, _, t)| *t == "strong").unwrap();
        assert!(quote < strong, "container must come first: {m:?}");
    }

    #[test]
    fn table_cells_are_emitted_after_their_row() {
        let src = "| a | b |\n|---|---|\n| 1 | 2 |\n";
        let m = tags(src, 1);
        let row = m.iter().position(|(_, _, t)| *t == "table").unwrap();
        let cell = m.iter().position(|(_, _, t)| *t == "cell").unwrap();
        assert!(row < cell, "{m:?}");
    }

    #[test]
    fn multibyte_lines_produce_valid_byte_ranges() {
        let src = "Prüfen `köde` — ✓ fertig.\n";
        for (a, b, _) in tags(src, 1) {
            assert!(
                src.is_char_boundary(a) && src.is_char_boundary(b),
                "{a}..{b}"
            );
        }
    }

    #[test]
    fn every_mark_stays_within_its_line() {
        let srcs = [
            "# H\n\nPara with `code`.\n\n- item\n\n> quote\n",
            // A bare `\r` ends a line for comrak but not for `str::lines`: a line
            // vector built from the latter runs short and marks paint the wrong text.
            "intro\rrest\n\n# H\n\n| a | b |\r|---|---|\n\n- item\n",
        ];
        for src in srcs {
            let lines = crate::blocks::source_lines(src);
            for (i, row) in marks(&parse_tree(src), src).iter().enumerate() {
                for (a, b, t) in row {
                    assert!(a <= b, "inverted {t} on line {} of {src:?}", i + 1);
                    assert!(
                        *b <= lines[i].len(),
                        "{t} overruns line {} of {src:?}",
                        i + 1
                    );
                }
            }
        }
    }

    /// Asserts on the covered text: that alone shows each mark landed on its line.
    #[test]
    fn a_marker_mark_covers_the_marker_it_was_measured_from() {
        let src = "intro\rrest\n\n## Heading here\n\n- item one\n\n3. ordinal\n";
        let lines = crate::blocks::source_lines(src);
        assert_eq!(lines.len(), 8, "{lines:?}");
        let mut found: Vec<(&str, &str)> = Vec::new();
        for (i, row) in marks(&parse_tree(src), src).iter().enumerate() {
            for (a, b, t) in row {
                if t.ends_with("marker") {
                    found.push((t, &lines[i][*a..*b]));
                }
            }
        }
        assert_eq!(
            found,
            vec![
                ("heading-marker", "## "),
                ("list-marker", "- "),
                ("list-marker", "3. ")
            ]
        );
    }

    #[test]
    fn continuation_lines_leave_the_container_chrome_to_the_container() {
        let q = "> ```\n> code\n>   indented\n> ```\n";
        assert_eq!(tags(q, 2), vec![(0, 6, "quote"), (2, 6, "code")]);
        assert_eq!(tags(q, 3), vec![(0, 12, "quote"), (2, 12, "code")]);
        assert_eq!(tags(q, 4), vec![(0, 5, "quote"), (2, 5, "code")]);
        assert_eq!(
            tags("> > ```\n> > x\n> > ```\n", 2),
            vec![(0, 5, "quote"), (2, 5, "quote"), (4, 5, "code")]
        );
        // Code opening with `>` stays code: the cap is the fence's lead.
        assert_eq!(
            tags("> ```\n> > not a quote\n> ```\n", 2),
            vec![(0, 15, "quote"), (2, 15, "code")]
        );
        let l = "- see [the\n  docs](u) now\n";
        assert_eq!(tags(l, 2), vec![(2, 10, "link")]);
        assert_eq!(tags("- title\n  ===\n", 2), vec![(2, 5, "heading")]);
        // A lazy continuation repeats no chrome and loses nothing.
        assert_eq!(
            tags("> para [a\nlazy](u)\n", 2),
            vec![(0, 8, "quote"), (0, 8, "link")]
        );
    }

    fn diff_tags(src: &str) -> Vec<Vec<(usize, usize, &'static str)>> {
        marks(&parse_tree(src), src)
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .filter(|m| m.2.starts_with("diff-"))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_diff_fence_colours_added_removed_hunk_and_header_lines() {
        let src = "```diff\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n```\n";
        assert_eq!(
            diff_tags(src),
            vec![
                vec![],
                vec![(0, 7, "diff-meta")],
                vec![(0, 7, "diff-meta")],
                vec![(0, 15, "diff-hunk")],
                vec![],
                vec![(0, 4, "diff-del")],
                vec![(0, 4, "diff-add")],
                vec![],
            ]
        );
        for open in ["```patch", "```DIFF", "``` diff title=x", "~~~diff"] {
            let close = if open.starts_with('~') { "~~~" } else { "```" };
            let src = format!("{open}\n+a\n-b\n{close}\n");
            let t = diff_tags(&src);
            assert_eq!(t[1], vec![(0, 2, "diff-add")], "{open}");
            assert_eq!(t[2], vec![(0, 2, "diff-del")], "{open}");
            assert!(t[3].is_empty(), "closing fence tagged: {open}");
        }
    }

    #[test]
    fn only_a_diff_or_patch_fence_is_coloured_as_a_diff() {
        for src in [
            "```sh\n+a\n-b\n```\n",
            "```\n+a\n-b\n```\n",
            "    +a\n    -b\n",
            "- a\n- b\n",
            "```diffx\n+a\n```\n",
        ] {
            assert!(diff_tags(src).iter().all(Vec::is_empty), "{src:?}");
        }
    }

    #[test]
    fn a_removed_line_starting_with_dashes_is_not_a_file_header() {
        let counted = "```diff\n@@ -1,2 +1,1 @@\n--- a SQL comment\n+++ not a header\n```\n";
        let t = diff_tags(counted);
        assert_eq!(t[2], vec![(0, 17, "diff-del")]);
        assert_eq!(t[3], vec![(0, 16, "diff-add")]);
        let bare = "```diff\n context\n--- gone\n+kept\n```\n";
        let t = diff_tags(bare);
        assert_eq!(t[2], vec![(0, 8, "diff-del")]);
        assert_eq!(t[3], vec![(0, 5, "diff-add")]);
        let two = "```diff\n@@ -1 +1 @@\n-a\n+b\n--- a/y\n+++ b/y\n@@ -3 +3 @@\n-c\n```\n";
        let t = diff_tags(two);
        assert_eq!(t[4], vec![(0, 7, "diff-meta")]);
        assert_eq!(t[5], vec![(0, 7, "diff-meta")]);
        assert_eq!(t[6], vec![(0, 11, "diff-hunk")]);
        assert_eq!(t[7], vec![(0, 2, "diff-del")]);
    }

    #[test]
    fn a_diff_fence_in_a_container_is_tagged_past_its_chrome() {
        let t = diff_tags("> ```diff\n> +a\n> -b\n> ```\n");
        assert_eq!(t[1], vec![(2, 4, "diff-add")]);
        assert_eq!(t[2], vec![(2, 4, "diff-del")]);
        let t = diff_tags("- item\n\n  ```diff\n  +a\n  ```\n");
        assert_eq!(t[3], vec![(2, 4, "diff-add")]);
        let t = diff_tags("```diff\n+a\n-b\n");
        assert_eq!(t[2], vec![(0, 2, "diff-del")]);
    }

    #[test]
    fn front_matter_is_tagged_as_one_block() {
        let src = "---\ntitle: x\n---\n\nbody\n";
        assert_eq!(tags(src, 1), vec![(0, 3, "front-matter")]);
        assert_eq!(tags(src, 2), vec![(0, 8, "front-matter")]);
        assert_eq!(tags(src, 3), vec![(0, 3, "front-matter")]);
    }

    #[test]
    fn empty_input_yields_no_marks() {
        assert_eq!(
            marks(&parse_tree(""), ""),
            [] as [Vec<(usize, usize, &str)>; 0]
        );
    }
}
