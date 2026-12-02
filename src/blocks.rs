//! Markdown structure extraction.
//!
//! Two views of the same parse, for two different jobs:
//!
//! * [`parse`] — a flat list of *navigation units*, ordered by position. This
//!   is what `J`/`K` steps through and what block-wise selection joins.
//! * [`parse_tree`] — the full containment hierarchy, block **and** inline,
//!   which powers expand/contract selection. On top of comrak's nodes it adds
//!   one kind comrak has no node for, the heading `section` (see `sections`).
//!
//! # What the flat list guarantees, and what it does not
//!
//! Flat and ordered, always. Gapless and non-overlapping is the *goal* and the
//! common case, and two tests pin it —
//! `navigation_units_never_overlap` and
//! `navigation_units_cover_every_non_blank_line_exactly_once` — but they pin it
//! **over their fixtures**, not universally, and it is not universally true.
//! Known counterexamples, all reproduced with `--dump-blocks` and all left
//! standing here on purpose (each is its own fix, with its own test):
//!
//! * **Link reference definitions.** comrak builds no AST node for them, so
//!   `[a]: http://example.com` on its own line is in no unit. `# T` / `See [a].`
//!   / `[a]: …` / `Another.` yields units for L1, L3 and L7 — L5 is uncovered.
//! * **Indented code in a list item, after a sublist.** comrak's sourcepos for
//!   the item is short, and the guard in `walk_child` compares only
//!   `start.line`: a code block that *starts* on the item's last covered line
//!   but runs past it is neither inside the trimmed span nor walked. In
//!   `- item one` / `  - sub` / two lines of eight-space code / `- item two`,
//!   the second code line is uncovered.
//! * **Unreferenced footnote definitions.** `footnotes` is on in [`options`],
//!   and a definition nothing links to does not survive into the tree at all —
//!   so a document that is nothing but `[^fn]: …` parses to **zero** units, and
//!   one sitting between two paragraphs leaves its own line uncovered. A
//!   *referenced* definition's inner blocks come through normally.
//! * **A sublist opening on its parent's own line.** `- - a` gives two
//!   `list-item` units both spanning `L1-L1`: the trim in `walk_child` can only
//!   cut the parent back to `nested_start - 1`, and here that is the parent's
//!   own start line, so the two **overlap**.
//!
//! What the callers actually rely on is weaker and does hold: the list is flat,
//! ordered, and [`block_at`] never returns `None` for a non-empty list — a
//! cursor in a hole resolves to the nearest unit above it. That fallback is
//! why an uncovered line is quiet rather than fatal, and also why it is worth
//! knowing about: a comment typed on one is filed against a *different* unit's
//! lines and text.
//!
//! Positions come from comrak's sourcepos: 1-based line, 1-based **byte**
//! column, end inclusive. Byte, not character — verified against the line
//!
//!     Prüfen `köde`
//!
//! where the backtick is character 8 but comrak reports column 9. Every
//! consumer of `col` therefore has to respect char boundaries.
//!
//! They are not all *source* columns as comrak hands them over, though: inside
//! a table the extension rewrites the text before the inline parser sees it,
//! and the columns it then reports index the rewrite. [`PipeShift`] maps them
//! back, once per parse, so everything downstream of [`parse_tree`] — slices,
//! marks, the containment tree — indexes the file.

use comrak::nodes::{AstNode, NodeValue};
use comrak::{parse_document, Arena, Options};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: usize,
    /// 1-based byte column.
    pub col: usize,
}

impl Pos {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

/// An inclusive range of source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: Pos,
    pub end: Pos,
}

impl Span {
    pub fn contains(&self, p: Pos) -> bool {
        p >= self.start && p <= self.end
    }

    pub const fn touches_line(&self, line: usize) -> bool {
        line >= self.start.line && line <= self.end.line
    }

    /// Byte range `[start, end)` of this span within `line`, given that line's
    /// byte length. `None` when the span does not reach the line.
    pub fn byte_range_on(&self, line: usize, line_len: usize) -> Option<(usize, usize)> {
        if !self.touches_line(line) {
            return None;
        }
        let s = if line == self.start.line {
            self.start.col.saturating_sub(1)
        } else {
            0
        };
        let e = if line == self.end.line {
            self.end.col
        } else {
            line_len
        };
        Some((s.min(line_len), e.min(line_len)))
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// What a unit or tree node is. The numbers live in the variants they mean
/// something for: a heading's level and a list item's nesting depth are not
/// the same quantity, and every other kind has neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Document,
    /// Not a comrak node: a heading plus the siblings it governs (`sections`).
    Section {
        level: usize,
    },
    Paragraph,
    /// `setext` is true for a heading underlined with `===` or `---` rather
    /// than opened by a `#` run, so its first line has no marker on it.
    Heading {
        level: usize,
        setext: bool,
    },
    Code,
    Html,
    FrontMatter,
    Hr,
    Table,
    TableRow,
    TableCell,
    BlockQuote,
    Footnote,
    /// `depth` is 0 for a top-level item and one more per enclosing sublist.
    ListItem {
        depth: usize,
    },
    List,
    CodeSpan,
    Link,
    Image,
    Strong,
    Emph,
    Strike,
    HtmlInline,
    Text,
}

impl Kind {
    /// The name every external surface shows: `--dump-blocks`, the result
    /// JSON's `blockKind`, the status line and the feedback markdown.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Section { .. } => "section",
            Self::Paragraph => "paragraph",
            Self::Heading { .. } => "heading",
            Self::Code => "code",
            Self::Html => "html",
            Self::FrontMatter => "front-matter",
            Self::Hr => "hr",
            Self::Table => "table",
            Self::TableRow => "table-row",
            Self::TableCell => "table-cell",
            Self::BlockQuote => "blockquote",
            Self::Footnote => "footnote",
            Self::ListItem { .. } => "list-item",
            Self::List => "list",
            Self::CodeSpan => "code-span",
            Self::Link => "link",
            Self::Image => "image",
            Self::Strong => "strong",
            Self::Emph => "emph",
            Self::Strike => "strike",
            Self::HtmlInline => "html-inline",
            Self::Text => "text",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: usize,
    pub kind: Kind,
    pub span: Span,
}

impl Block {
    pub const fn start(&self) -> usize {
        self.span.start.line
    }
    pub const fn end(&self) -> usize {
        self.span.end.line
    }
    pub const fn contains_line(&self, line: usize) -> bool {
        self.span.touches_line(line)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub kind: Kind,
    pub span: Span,
    pub children: Vec<Self>,
}

/// The parser configuration every view of a document goes through. `app`'s tests
/// re-parse feedback markdown with it, so they see the same options.
pub fn options() -> Options<'static> {
    let mut o = Options::default();
    o.extension.table = true;
    o.extension.tasklist = true;
    o.extension.strikethrough = true;
    o.extension.autolink = true;
    o.extension.footnotes = true;
    // Without this, the `---` fences parse as a thematic break and a setext
    // underline. comrak only takes the block when it opens on line 1 and closes.
    o.extension.front_matter_delimiter = Some("---".to_owned());
    o
}

/// The document split into lines the way `CommonMark` ends them, which is how comrak
/// numbers `sourcepos`. Every vector a `sourcepos.line` indexes has to come from
/// here. `str::lines` splits on `\n` alone, so a lone `\r` would shift every later
/// line by one: comrak puts the paragraph of `"# H\rpara\r"` on line 2.
///
/// The terminator belongs to no line, so a byte column counts from the line's first
/// byte whichever ending precedes it, and no line can contain a `\r`.
pub fn source_lines(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = src;
    while !rest.is_empty() {
        let Some(i) = rest.find(['\r', '\n']) else {
            out.push(rest);
            break;
        };
        out.push(&rest[..i]);
        let term = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[i + term..];
    }
    out
}

/// Line-ending mixtures. Shared with `app`'s sweep, where a line vector out of step
/// with comrak reaches the user.
#[cfg(test)]
pub const MIXED_ENDINGS: &[&str] = &[
    "# H\rpara\r",
    "intro\rrest\n\n# Heading\n\n- item one\n- item two\n",
    "| a | b |\r|---|---|\r| 1 | 2 |\n\npara\n",
    "> quote line\r   lazy continuation\n\n- item\r\n- second\r",
    "```\ncode a\rcode b\n```\n\nafter the fence\n",
    "    indented\rnot indented any more\n",
    "- one\r  - nested\r\n\n  tail para\n",
    "prüfen `köde`\rzweite Zeile mit `Umlaut ö`\n",
    "text\r\r\nblank line between\n",
];

/// Oracle for `source_lines`: a second implementation, not a second call, so the
/// comparison cannot inherit a mistake.
#[cfg(test)]
pub fn normalised_lines(src: &str) -> Vec<String> {
    if src.is_empty() {
        return Vec::new();
    }
    let flat = src.replace("\r\n", "\n").replace('\r', "\n");
    flat.strip_suffix('\n')
        .unwrap_or(&flat)
        .split('\n')
        .map(ToString::to_string)
        .collect()
}

fn line_len(lines: &[&str], line: usize) -> usize {
    lines.get(line.saturating_sub(1)).map_or(0, |l| l.len())
}

/// comrak reports a block that ends at the start of the next line as end column
/// 0 on that line. Pull it back onto the last line the block occupies, and never
/// run past the file.
fn norm(sp: comrak::nodes::Sourcepos, lines: &[&str]) -> Span {
    let total = lines.len().max(1);
    let start = Pos::new(sp.start.line.clamp(1, total), sp.start.column.max(1));
    let end = if sp.end.column == 0 && sp.end.line > sp.start.line {
        let l = (sp.end.line - 1).clamp(start.line, total);
        Pos::new(l, line_len(lines, l).max(1))
    } else {
        let l = sp.end.line.clamp(start.line, total);
        Pos::new(l, sp.end.column.max(1).min(line_len(lines, l).max(1)))
    };
    Span {
        start,
        end: end.max(start),
    }
}

/// One run of text comrak's table extension unescaped before it parsed the
/// inlines inside it, and the source columns of the backslashes that cost it.
#[derive(Debug)]
struct Unescaped {
    line: usize,
    /// 1-based byte column of the run's first byte, in the source.
    start: usize,
    /// 1-based byte column of its last byte, in the source.
    end: usize,
    /// Source columns of the dropped backslashes, ascending. Never empty.
    dropped: Vec<usize>,
}

/// The map from the inline columns comrak reports back to source columns, for
/// the runs its table extension unescapes. Empty for any document without a
/// table, which is why it is built once per parse and consulted per node.
///
/// # What comrak does
///
/// `\|` is how GFM puts a literal pipe in a table cell. comrak's
/// `parser::table::unescape_pipes` drops that backslash **before** the inline
/// parser sees the text, so inline columns after it come out one byte short per
/// escape, while the cell's own `sourcepos` stays in source coordinates. On
///
/// ```text
/// | Meldung (`"ERROR" \| "TIMEOUT"`) per E-Mail |
/// ```
///
/// the text run `) per E-Mail` is reported at columns 33..44, which slices to
/// `` `) per E-Mai `` and cuts the selection a letter short.
///
/// The shift starts over in each cell, because comrak anchors each cell's inlines
/// at its own start column. Only `\|` is resolved by the block parser, behind the
/// inline parser's back, so no other escape shifts. A paragraph absorbed above a
/// table's header row goes through the same `unescape_pipes` call and shifts too;
/// the newline ends the run.
#[derive(Debug)]
struct PipeShift {
    /// Sorted by `(line, start)`, and never overlapping: table cells are
    /// disjoint by construction and a preface line is never a row.
    runs: Vec<Unescaped>,
}

impl PipeShift {
    /// Identity outside an unescaped run, and identity for the `column: 0`
    /// end-of-block sentinel `norm` still has to recognise.
    fn source_column(&self, line: usize, col: usize) -> usize {
        let upto = self
            .runs
            .partition_point(|r| (r.line, r.start) <= (line, col));
        let Some(run) = self.runs[..upto]
            .last()
            .filter(|r| r.line == line && col <= r.end)
        else {
            return col;
        };
        // Each dropped backslash at or before `out` is a byte the inline parser
        // never counted; stepping past one can uncover the next.
        let mut out = col;
        for &d in &run.dropped {
            if d > out {
                break;
            }
            out += 1;
        }
        out
    }
}

/// The backslashes `unescape_pipes` drops from `line`, as 1-based source byte
/// columns: a transcription of its loop, so `\\|` drops nothing. Scanning the whole
/// line is sound because a backslashed `|` is never a cell delimiter, so the flag
/// is always clear where one run ends.
fn dropped_backslashes(line: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut after_backslash = false;
    for (i, c) in line.char_indices() {
        if after_backslash {
            if c == '|' {
                // The backslash is the byte before, so `i` is its 1-based column.
                out.push(i);
            }
            after_backslash = false;
        } else if c == '\\' {
            after_backslash = true;
        }
    }
    out
}

/// True for the paragraph comrak split off a table's container (the `preface` of
/// `try_inserting_table_header_paragraph`). A table cannot otherwise interrupt a
/// paragraph, so a table starting on the next line is that split.
fn is_table_preface<'a>(para: &'a AstNode<'a>) -> bool {
    let end = para.data.borrow().sourcepos.end.line;
    para.next_sibling().is_some_and(|next| {
        let d = next.data.borrow();
        matches!(d.value, NodeValue::Table(_)) && d.sourcepos.start.line == end + 1
    })
}

/// Source ranges of every run comrak unescaped, as `(line, start, end)` in
/// 1-based byte columns.
fn unescaped_runs<'a>(
    node: &'a AstNode<'a>,
    lines: &[&str],
    nest: usize,
    out: &mut Vec<(usize, usize, usize)>,
) {
    // `walk_tree` builds nothing below the cap, so there is nothing to correct.
    if nest >= MAX_DEPTH {
        return;
    }
    for child in node.children() {
        {
            let data = child.data.borrow();
            let sp = data.sourcepos;
            match &data.value {
                // A cell is one line by construction; if a future comrak breaks
                // that, degrade to no correction rather than a wrong one.
                NodeValue::TableCell if sp.start.line == sp.end.line => {
                    out.push((sp.start.line, sp.start.column, sp.end.column));
                }
                NodeValue::Paragraph if is_table_preface(child) => {
                    for l in sp.start.line..=sp.end.line {
                        out.push((l, 1, line_len(lines, l)));
                    }
                }
                _ => {}
            }
        }
        unescaped_runs(child, lines, nest + 1, out);
    }
}

fn pipe_shift<'a>(root: &'a AstNode<'a>, lines: &[&str]) -> PipeShift {
    let mut ranges = Vec::new();
    unescaped_runs(root, lines, 0, &mut ranges);
    ranges.sort_unstable();

    let mut runs: Vec<Unescaped> = Vec::new();
    let mut scanned: Option<(usize, Vec<usize>)> = None;
    for (line, start, end) in ranges {
        let Some(text) = line.checked_sub(1).and_then(|i| lines.get(i)) else {
            continue;
        };
        if !matches!(&scanned, Some((l, _)) if *l == line) {
            scanned = Some((line, dropped_backslashes(text)));
        }
        let Some((_, all)) = &scanned else { continue };
        let dropped: Vec<usize> = all
            .iter()
            .copied()
            .filter(|c| *c >= start && *c <= end)
            .collect();
        if !dropped.is_empty() {
            runs.push(Unescaped {
                line,
                start,
                end,
                dropped,
            });
        }
    }
    PipeShift { runs }
}

const fn kind_of(v: &NodeValue, depth: usize) -> Option<Kind> {
    Some(match v {
        NodeValue::Paragraph => Kind::Paragraph,
        NodeValue::Heading(h) => Kind::Heading {
            level: h.level as usize,
            setext: h.setext,
        },
        NodeValue::CodeBlock(_) => Kind::Code,
        NodeValue::HtmlBlock(_) => Kind::Html,
        NodeValue::FrontMatter(_) => Kind::FrontMatter,
        NodeValue::ThematicBreak => Kind::Hr,
        NodeValue::Table(_) => Kind::Table,
        NodeValue::TableRow(_) => Kind::TableRow,
        NodeValue::TableCell => Kind::TableCell,
        NodeValue::BlockQuote => Kind::BlockQuote,
        NodeValue::FootnoteDefinition(_) => Kind::Footnote,
        NodeValue::Item(_) | NodeValue::TaskItem(_) => Kind::ListItem { depth },
        NodeValue::List(_) => Kind::List,
        NodeValue::Code(_) => Kind::CodeSpan,
        NodeValue::Link(_) => Kind::Link,
        NodeValue::Image(_) => Kind::Image,
        NodeValue::Strong => Kind::Strong,
        NodeValue::Emph => Kind::Emph,
        NodeValue::Strikethrough => Kind::Strike,
        NodeValue::HtmlInline(_) => Kind::HtmlInline,
        NodeValue::Text(_) => Kind::Text,
        _ => return None,
    })
}

const fn is_list(v: &NodeValue) -> bool {
    matches!(v, NodeValue::List(_) | NodeValue::DescriptionList)
}

/// How deep any walk descends. A node this far down is a leaf: its own span
/// stays, its children are not visited.
///
/// Every walk recurses (comrak's AST, `TreeNode`, and the derived `Drop`, `Clone`
/// and `PartialEq`): a line of 50,000 `>` overflowed the 8 MiB main stack. Capping
/// where the tree is built bounds every consumer; the cost is a coarser unit, not a
/// lost line.
pub const MAX_DEPTH: usize = 1000;

fn walk_flat<'a>(
    node: &'a AstNode<'a>,
    lines: &[&str],
    depth: usize,
    nest: usize,
    out: &mut Vec<Block>,
) {
    for child in node.children() {
        walk_child(child, lines, depth, nest + 1, out);
    }
}

/// One child of a container, as navigation units. Split out of `walk_flat` so a
/// list item's trailing blocks go through the same rules, not a thinner copy.
fn walk_child<'a>(
    child: &'a AstNode<'a>,
    lines: &[&str],
    depth: usize,
    nest: usize,
    out: &mut Vec<Block>,
) {
    let value = child.data.borrow().value.clone();
    let span = norm(child.data.borrow().sourcepos, lines);

    if nest >= MAX_DEPTH {
        if let Some(kind) = kind_of(&value, depth) {
            push(out, kind, span);
        }
        return;
    }

    // Containers that are navigated *through*, not annotated as a unit. The
    // container itself stays reachable via expand-selection.
    if is_list(&value)
        || matches!(
            value,
            NodeValue::BlockQuote | NodeValue::FootnoteDefinition(_)
        )
    {
        walk_flat(child, lines, depth, nest, out);
        return;
    }

    // A table navigates by row. comrak emits no node for the delimiter row, so each
    // row stretches to just before the next: the block list stays gapless and
    // `|---|---|` lands in the header row.
    if matches!(value, NodeValue::Table(_)) {
        let rows: Vec<_> = child.children().collect();
        for (j, row) in rows.iter().enumerate() {
            let mut rs = norm(row.data.borrow().sourcepos, lines);
            if let Some(next) = rows.get(j + 1) {
                let next_line = norm(next.data.borrow().sourcepos, lines).start.line;
                if next_line > rs.end.line + 1 {
                    let l = next_line - 1;
                    rs.end = Pos::new(l, line_len(lines, l).max(1));
                }
            } else if span.end.line > rs.end.line {
                // No next row to stretch towards: the last row takes the delimiter
                // row under a header-only table, which comrak gives no node.
                rs.end = Pos::new(span.end.line, line_len(lines, span.end.line).max(1));
            }
            push(out, Kind::TableRow, rs);
        }
        return;
    }

    let Some(kind) = kind_of(&value, depth) else {
        return;
    };

    if matches!(kind, Kind::ListItem { .. }) {
        // The item's span runs through its sublist, so trim it to keep them from
        // overlapping. Blocks after the sublist must be walked here, or `block_at`
        // files their lines under the sublist's last leaf.
        //
        // A table is cut the same way, unless it opens on the item's own line
        // (`- | a |`): there is nothing to trim to, so the item keeps it whole.
        let first = span.start.line;
        let nested = child
            .children()
            .find(|c| {
                let d = c.data.borrow();
                is_list(&d.value)
                    || (matches!(d.value, NodeValue::Table(_)) && d.sourcepos.start.line > first)
            })
            .map(|c| norm(c.data.borrow().sourcepos, lines).start.line);

        let mut s = span;
        if let Some(ns) = nested {
            let l = ns.saturating_sub(1).max(s.start.line);
            s.end = Pos::new(l, line_len(lines, l).max(1));
        }
        push(out, kind, s);
        for grandchild in child.children() {
            if is_list(&grandchild.data.borrow().value) {
                walk_flat(grandchild, lines, depth + 1, nest + 1, out);
            } else if norm(grandchild.data.borrow().sourcepos, lines).start.line > s.end.line {
                walk_child(grandchild, lines, depth, nest + 1, out);
            }
        }
        return;
    }

    push(out, kind, span);
}

fn push(out: &mut Vec<Block>, kind: Kind, span: Span) {
    out.push(Block {
        id: out.len(),
        kind,
        span,
    });
}

/// The flat list of navigation units, ordered by position, ids renumbered.
pub fn parse(src: &str) -> Vec<Block> {
    let lines = source_lines(src);
    let arena = Arena::new();
    let root = parse_document(&arena, src, &options());

    let mut out = Vec::new();
    walk_flat(root, &lines, 0, 0, &mut out);
    out.sort_by_key(|b| (b.span.start, b.span.end));
    for (i, b) in out.iter_mut().enumerate() {
        b.id = i;
    }
    out
}

/// Index of the block containing `line`, else the nearest one above it, so the
/// cursor never falls into a hole between blocks.
pub fn block_at(blocks: &[Block], line: usize) -> Option<usize> {
    if blocks.is_empty() {
        return None;
    }
    if let Some(i) = blocks.iter().position(|b| b.contains_line(line)) {
        return Some(i);
    }
    blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.end() < line)
        .map(|(i, _)| i)
        .next_back()
        .or(Some(0))
}

/// Counts `depth` exactly as `walk_child` does, so tree and flat list items
/// carry equal `Kind`s.
fn walk_tree<'a>(
    node: &'a AstNode<'a>,
    lines: &[&str],
    shift: &PipeShift,
    nest: usize,
    depth: usize,
) -> Vec<TreeNode> {
    let mut out = Vec::new();
    // A node at the cap stays in the tree, as a leaf.
    if nest >= MAX_DEPTH {
        return out;
    }
    let in_item = matches!(
        node.data.borrow().value,
        NodeValue::Item(_) | NodeValue::TaskItem(_)
    );
    for child in node.children() {
        let value = child.data.borrow().value.clone();
        let kind = kind_of(&value, depth);
        let mut sp = child.data.borrow().sourcepos;
        // Only the inline columns are measured against unescaped text; the
        // block spans a run is anchored to would be broken by the same move.
        if kind.is_some_and(is_inline) {
            sp.start.column = shift.source_column(sp.start.line, sp.start.column);
            sp.end.column = shift.source_column(sp.end.line, sp.end.column);
        }
        let span = norm(sp, lines);
        let kid_depth = if in_item && is_list(&value) {
            depth + 1
        } else {
            depth
        };
        let kids = walk_tree(child, lines, shift, nest + 1, kid_depth);
        match kind {
            Some(kind) => out.push(TreeNode {
                kind,
                span,
                children: kids,
            }),
            // Soft/hard breaks and similar: splice their children in rather
            // than inventing a level of hierarchy nobody asked for.
            None => out.extend(kids),
        }
    }
    out
}

/// The whole document as a containment hierarchy.
pub fn parse_tree(src: &str) -> TreeNode {
    let lines = source_lines(src);
    let total = lines.len().max(1);
    let arena = Arena::new();
    let root = parse_document(&arena, src, &options());
    let shift = pipe_shift(root, &lines);
    let mut top = walk_tree(root, &lines, &shift, 0, 0);
    // comrak moves footnote definitions to the end of the document, so its
    // child order is not source order. Sections group by position, so they
    // need source order; nothing else reads the order of siblings.
    top.sort_by_key(|n| (n.span.start, n.span.end));
    TreeNode {
        kind: Kind::Document,
        span: Span {
            start: Pos::new(1, 1),
            end: Pos::new(total, line_len(&lines, total).max(1)),
        },
        children: sections(top),
    }
}

/// Tier 2: the top-level blocks grouped under their headings. A section runs from
/// its heading through every sibling up to the next heading of the same level or
/// shallower, so `## B` inside `# A` nests. It ends on its last child, since the
/// blank lines before the next heading belong to no one, and it starts at column 1
/// so an indented heading does not make `App::slice` trim indentation off the quote.
///
/// Only direct document children open one: a section cannot end inside a container
/// it did not start in. Pure grouping, so the flat units are unaffected.
fn sections(children: Vec<TreeNode>) -> Vec<TreeNode> {
    fn close(open: &mut Vec<TreeNode>, out: &mut Vec<TreeNode>) {
        let Some(mut s) = open.pop() else { return };
        if let Some(last) = s.children.last() {
            s.span.end = last.span.end;
        }
        match open.last_mut() {
            Some(parent) => parent.children.push(s),
            None => out.push(s),
        }
    }

    let mut out = Vec::new();
    let mut open: Vec<TreeNode> = Vec::new();
    for c in children {
        if let Kind::Heading { level, .. } = c.kind {
            while open
                .last()
                .is_some_and(|s| matches!(s.kind, Kind::Section { level: l } if l >= level))
            {
                close(&mut open, &mut out);
            }
            open.push(TreeNode {
                kind: Kind::Section { level },
                span: Span {
                    start: Pos::new(c.span.start.line, 1),
                    end: c.span.end,
                },
                children: vec![c],
            });
        } else if let Some(s) = open.last_mut() {
            s.children.push(c);
        } else {
            out.push(c);
        }
    }
    while !open.is_empty() {
        close(&mut open, &mut out);
    }
    out
}

/// Every node containing `pos`, innermost first, ending at the document.
/// Consecutive identical spans collapse to the outermost label: expanding from a
/// paragraph to its only text run would otherwise look like nothing happened.
pub fn containment_stack(root: &TreeNode, pos: Pos) -> Vec<(&'static str, Span)> {
    fn go(n: &TreeNode, pos: Pos, out: &mut Vec<(&'static str, Span)>) {
        if !n.span.contains(pos) {
            return;
        }
        for c in &n.children {
            go(c, pos, out);
        }
        out.push((n.kind.label(), n.span));
    }
    let mut raw = Vec::new();
    go(root, pos, &mut raw);

    let mut out: Vec<(&'static str, Span)> = Vec::with_capacity(raw.len());
    for entry in raw {
        match out.last_mut() {
            Some(last) if last.1 == entry.1 => *last = entry,
            _ => out.push(entry),
        }
    }
    out
}

const fn is_inline(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::CodeSpan
            | Kind::Link
            | Kind::Image
            | Kind::Strong
            | Kind::Emph
            | Kind::Strike
            | Kind::HtmlInline
            | Kind::Text
    )
}

/// Start of the next inline node strictly after `from`, in document order.
///
/// Reaches past the pane's right edge without a viewport offset: a long line has
/// only a handful of inline starts.
pub fn next_inline(root: &TreeNode, from: Pos) -> Option<Pos> {
    fold_inline(root, |p| p > from, Pos::min)
}

pub fn prev_inline(root: &TreeNode, from: Pos) -> Option<Pos> {
    fold_inline(root, |p| p < from, Pos::max)
}

fn fold_inline(
    root: &TreeNode,
    keep: impl Fn(Pos) -> bool,
    pick: impl Fn(Pos, Pos) -> Pos,
) -> Option<Pos> {
    fn go(
        n: &TreeNode,
        keep: &impl Fn(Pos) -> bool,
        pick: &impl Fn(Pos, Pos) -> Pos,
        best: &mut Option<Pos>,
    ) {
        if is_inline(n.kind) && keep(n.span.start) {
            *best = Some(best.map_or(n.span.start, |b| pick(b, n.span.start)));
        }
        for c in &n.children {
            go(c, keep, pick, best);
        }
    }
    let mut best = None;
    go(root, &keep, &pick, &mut best);
    best
}

/// Kinds whose interior is not prose: a `?` in one is punctuation in another
/// language (glob, regex, query string), and stopping on it costs the reader's trust.
const fn is_verbatim(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Code | Kind::CodeSpan | Kind::Html | Kind::HtmlInline | Kind::FrontMatter
    )
}

/// Kinds that hold inline content — the only place prose, and so a question,
/// can be. Every other byte of the file is markup or something the parser
/// consumed without building a node: a link reference definition, or a
/// footnote definition nothing cites.
const fn is_prose(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Paragraph | Kind::Heading { .. } | Kind::TableCell
    )
}

fn question_spans(n: &TreeNode, prose: &mut Vec<Span>, verbatim: &mut Vec<Span>) {
    if is_verbatim(n.kind) {
        verbatim.push(n.span);
        return;
    }
    if is_prose(n.kind) {
        prose.push(n.span);
    }
    for c in &n.children {
        question_spans(c, prose, verbatim);
    }
}

/// Characters allowed between a `?` and the end of the sentence. `Is it?)` and
/// `*Really?*` are questions; the run has to end at whitespace all the same.
const CLOSERS: [char; 12] = [')', ']', '}', '"', '\'', '»', '”', '’', '*', '_', '~', '`'];

/// Every `?` that ends a sentence, in document order.
///
/// The rule is `?` followed by whitespace or end-of-line, optionally through closing
/// punctuation. Deliberately not `?\b`, which would select `example.com?q=1`.
/// Verbatim spans are skipped, and so is every byte outside prose (see `is_prose`).
///
/// Takes the parsed tree, as `highlight::marks` does, so there is one comrak pass.
/// Lines come from [`source_lines`]: a bare `\r` would shift line and column.
pub fn questions(root: &TreeNode, src: &str) -> Vec<Pos> {
    let (mut prose, mut skip) = (Vec::new(), Vec::new());
    question_spans(root, &mut prose, &mut skip);

    let mut out = Vec::new();
    for (i, text) in source_lines(src).into_iter().enumerate() {
        // '?' is one byte, so `b + 1` is always a character boundary.
        for (b, _) in text.char_indices().filter(|&(_, c)| c == '?') {
            let pos = Pos::new(i + 1, b + 1);
            if !prose.iter().any(|s: &Span| s.contains(pos))
                || skip.iter().any(|s: &Span| s.contains(pos))
            {
                continue;
            }
            let tail = text[b + 1..].trim_start_matches(CLOSERS);
            if tail.is_empty() || tail.starts_with(char::is_whitespace) {
                out.push(pos);
            }
        }
    }
    out
}

/// Whether the list marker at `from` within `line` is an ordinal (`1.` or `1)`)
/// rather than a bullet. Asked only where comrak already started an item, so a
/// lexical peek suffices. `CommonMark` starts a new list when the marker type
/// changes, so one probe answers for the whole list.
fn ordinal_marker(line: &str, from: usize) -> bool {
    let Some(rest) = line.get(from..) else {
        return false;
    };
    let b = rest.as_bytes();
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    digits > 0
        && b.get(digits).is_some_and(|c| matches!(c, b'.' | b')'))
        && b.get(digits + 1).is_none_or(|c| matches!(c, b' ' | b'\t'))
}

/// The first line of every item of every top-level ordered list, in document order.
///
/// Three filters, because a plain ordinal-line scan made rings too long to walk:
///
/// - **ordered only.** Bullets are how every document on disk writes every aside.
/// - **top level only.** Sub-steps are reachable by `J`; they are not the decisions
///   the enumeration offers.
/// - **two items or more.** A lone `1.` is a sentence that happens to start with a digit.
///
/// Taken from the tree, not a line scan, which gets two shapes wrong (checked
/// against comrak): `Released in\n2019. It was a year.\n3. Then this.` is one
/// paragraph, since a list only interrupts a paragraph when it starts at 1; and a
/// fenced `1. not a step` is code, which needs no verbatim-span machinery.
///
/// Emitted at the marker column, where the item's unit starts, so `Enter` on a step
/// annotates that step. A backend without `list` nodes yields nothing, which is how
/// the plain backend opts out.
pub fn steps(root: &TreeNode, src: &str) -> Vec<Pos> {
    fn go(n: &TreeNode, lines: &[&str], nested: bool, out: &mut Vec<Pos>) {
        for c in &n.children {
            let list = c.kind == Kind::List;
            if list && !nested {
                let items: Vec<&TreeNode> = c
                    .children
                    .iter()
                    .filter(|k| matches!(k.kind, Kind::ListItem { .. }))
                    .collect();
                let ordered = items.first().is_some_and(|i| {
                    let l = lines.get(i.span.start.line - 1).copied().unwrap_or("");
                    ordinal_marker(l, i.span.start.col - 1)
                });
                if ordered && items.len() >= 2 {
                    out.extend(items.iter().map(|i| i.span.start));
                }
            }
            go(c, lines, nested || list, out);
        }
    }

    let lines = source_lines(src);
    let mut out = Vec::new();
    go(root, &lines, false, &mut out);
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_lines(src: &str) -> Vec<usize> {
        steps(&parse_tree(src), src)
            .into_iter()
            .map(|p| p.line)
            .collect()
    }

    #[test]
    fn the_items_of_a_top_level_ordered_list_are_steps() {
        let src = "Plan:\n\n1. first\n2. second\n3. third\n";
        assert_eq!(step_lines(src), vec![3, 4, 5]);
    }

    #[test]
    fn a_step_is_emitted_at_the_marker_column_of_its_unit() {
        let src = "1. first\n2. second\n";
        let found = steps(&parse_tree(src), src);
        let units: Vec<Span> = parse(src).into_iter().map(|b| b.span).collect();
        assert_eq!(found, vec![units[0].start, units[1].start]);
        assert_eq!(found[0], Pos::new(1, 1));
    }

    #[test]
    fn both_ordinal_markers_count() {
        assert_eq!(step_lines("1) first\n2) second\n"), vec![1, 2]);
        assert_eq!(step_lines("8. eight\n9. nine\n10. ten\n"), vec![1, 2, 3]);
    }

    #[test]
    fn bullets_are_not_steps() {
        assert_eq!(step_lines("- one\n- two\n"), [] as [usize; 0]);
        assert_eq!(step_lines("* one\n* two\n"), [] as [usize; 0]);
        assert_eq!(step_lines("- [ ] 1. one\n- [ ] 2. two\n"), [] as [usize; 0]);
    }

    #[test]
    fn a_lone_ordinal_item_is_not_an_enumeration() {
        assert_eq!(step_lines("1. the only one\n"), [] as [usize; 0]);
    }

    #[test]
    fn a_nested_ordered_list_adds_no_stops() {
        let src = "1. one\n2. two\n   1. nested a\n   2. nested b\n3. three\n";
        assert_eq!(step_lines(src), vec![1, 2, 5], "only the outer three");
    }

    #[test]
    fn an_ordered_list_inside_a_blockquote_is_top_level() {
        assert_eq!(step_lines("> 1. quoted one\n> 2. quoted two\n"), vec![1, 2]);
    }

    #[test]
    fn ordinals_that_do_not_open_a_list_item_are_not_steps() {
        let src = "Released in\n2019. It was a year.\n3. Then this.\n";
        assert_eq!(parse(src).len(), 1, "one paragraph, not three items");
        assert_eq!(step_lines(src), [] as [usize; 0]);
    }

    #[test]
    fn a_fenced_block_full_of_ordinals_holds_no_steps() {
        let src = "Steps:\n\n```sh\n1. not a step\n2. also not\n```\n";
        assert_eq!(step_lines(src), [] as [usize; 0]);
    }

    #[test]
    fn a_second_enumeration_lower_down_is_walked_too() {
        let src = "1. a\n2. b\n\nProse between.\n\n1. c\n2. d\n";
        assert_eq!(step_lines(src), vec![1, 2, 6, 7]);
    }

    #[test]
    fn the_plain_backend_yields_no_steps() {
        let src = "1. first\n2. second\n";
        assert_eq!(steps(&crate::plain::parse_tree(src), src), [] as [Pos; 0]);
    }

    const DOC: &str = "\
# Heading

Para one
still para.

- item a
- item b
  - nested

```go
# not a heading
```

| a | b |
|---|---|
| 1 | 2 |
";

    fn flat(src: &str) -> Vec<(&'static str, usize, usize)> {
        parse(src)
            .into_iter()
            .map(|b| (b.kind.label(), b.start(), b.end()))
            .collect()
    }

    #[test]
    fn extracts_expected_navigation_units() {
        assert_eq!(
            flat(DOC),
            vec![
                ("heading", 1, 1),
                ("paragraph", 3, 4),
                ("list-item", 6, 6),
                ("list-item", 7, 7),
                ("list-item", 8, 8),
                ("code", 10, 12),
                ("table-row", 14, 15),
                ("table-row", 16, 16),
            ]
        );
    }

    #[test]
    fn tier1_table_navigates_by_row_not_as_one_lump() {
        let rows: Vec<_> = parse(DOC)
            .into_iter()
            .filter(|b| b.kind.label() == "table-row")
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].start(), rows[0].end()), (14, 15));
        assert_eq!((rows[1].start(), rows[1].end()), (16, 16));
        assert!(!parse(DOC).iter().any(|b| b.kind.label() == "table"));
    }

    #[test]
    fn a_header_only_table_still_owns_its_delimiter_row() {
        let src = "| name | description |\n|---|---|\n\n# H\n";
        assert_eq!(
            flat(src),
            vec![("table-row", 1, 2), ("heading", 4, 4)],
            "delimiter row left uncovered"
        );
    }

    #[test]
    fn tier1_blockquote_navigates_by_inner_block() {
        let src = "> First para.\n>\n> Second para.\n";
        assert_eq!(flat(src), vec![("paragraph", 1, 1), ("paragraph", 3, 3)]);
        assert!(!parse(src).iter().any(|b| b.kind.label() == "blockquote"));
    }

    const TABLES_IN_ITEMS: &[&str] = &[
        "- x\n  | a | b |\n  |---|---|\n  | 1 | 2 |\n",
        "- x\n\n  | a | b |\n  |---|---|\n  | 1 | 2 |\n\n  after\n- y\n",
        "- | a | b |\n  |---|---|\n  | 1 | 2 |\n- y\n",
        "1. x\n   | a | b |\n   |---|---|\n   - sub\n",
    ];

    #[test]
    fn a_table_in_a_list_item_navigates_by_row() {
        assert_eq!(
            flat(TABLES_IN_ITEMS[0]),
            vec![
                ("list-item", 1, 1),
                ("table-row", 2, 3),
                ("table-row", 4, 4)
            ]
        );
        assert_eq!(
            flat(TABLES_IN_ITEMS[1]),
            vec![
                ("list-item", 1, 2),
                ("table-row", 3, 4),
                ("table-row", 5, 5),
                ("paragraph", 7, 7),
                ("list-item", 8, 8)
            ]
        );
        assert_eq!(
            flat(TABLES_IN_ITEMS[2]),
            vec![("list-item", 1, 3), ("list-item", 4, 4)]
        );
    }

    #[test]
    fn navigation_units_never_overlap() {
        for src in [
            DOC,
            "> quote\n\n| a |\n|---|\n| 1 |\n",
            "- a\n  - b\n    - c\n",
        ]
        .into_iter()
        .chain(TABLES_IN_ITEMS.iter().copied())
        {
            let bs = parse(src);
            for w in bs.windows(2) {
                assert!(
                    w[0].span.end < w[1].span.start,
                    "overlap: {:?} then {:?}",
                    w[0],
                    w[1]
                );
            }
        }
    }

    #[test]
    fn navigation_units_cover_every_non_blank_line_exactly_once() {
        for src in [
            DOC,
            "> quote\n\n| a |\n|---|\n| 1 |\n",
            "- a\n  - b\n    - c\n",
            "1. Bump the version\n   - Cargo.toml\n   - flake.nix\n\n   Remember the lock file.\n\n2. Tag and push\n",
            "- item\n\n  - sub\n\n  ```\n  code\n  ```\n",
            "- item\n  - sub\n\n  tail para\n\n  | a | b |\n  |---|---|\n  | 1 | 2 |\n",
        ]
        .into_iter()
        .chain(MIXED_ENDINGS.iter().copied())
        .chain(TABLES_IN_ITEMS.iter().copied())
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

    /// A 2 MiB thread, a quarter of main's, so overflow fails here whatever
    /// `RUST_MIN_STACK` says.
    #[test]
    fn a_pathologically_deep_document_does_not_overflow_the_stack() {
        fn depth(n: &TreeNode) -> usize {
            1 + n.children.iter().map(depth).max().unwrap_or(0)
        }
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| {
                for src in [
                    format!("{} x?\n", ">".repeat(50_000)),
                    format!("{}x\n", "- ".repeat(50_000)),
                    format!("{}x\n\nafter\n", "> - ".repeat(20_000)),
                ] {
                    let bs = parse(&src);
                    assert!(!bs.is_empty(), "the deep block is still a unit");
                    let tree = parse_tree(&src);
                    assert!(depth(&tree) <= MAX_DEPTH + 1, "tree not capped");
                    let _ = crate::highlight::marks(&tree, &src);
                    let _ = questions(&tree, &src);
                    let _ = steps(&tree, &src);
                    let _ = containment_stack(&tree, Pos::new(1, 1));
                    let _ = next_inline(&tree, Pos::new(1, 1));
                    let _ = tree.clone() == tree;
                    // Every line is still in some unit: the capped container
                    // is a leaf, not a hole.
                    for (i, l) in source_lines(&src).iter().enumerate() {
                        if !l.trim().is_empty() {
                            assert!(bs.iter().any(|b| b.contains_line(i + 1)), "L{}", i + 1);
                        }
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// comrak reports the block at `1:1` through the closing delimiter, whatever
    /// the line ending or BOM.
    #[test]
    fn yaml_front_matter_is_one_unit_and_not_markdown() {
        for src in [
            "---\ntitle: x?\n---\n\nbody\n",
            "---\r\ntitle: x?\r\n---\r\n\r\nbody\r\n",
            "\u{feff}---\ntitle: x?\n---\n\nbody\n",
        ] {
            assert_eq!(
                flat(src),
                vec![("front-matter", 1, 3), ("paragraph", 5, 5)],
                "{src:?}"
            );
            assert!(questions(&parse_tree(src), src).is_empty(), "{src:?}");
        }
        // Only a closed block on line 1 is front matter. Two bare rules are
        // still two rules, and a `---` pair lower down is markdown as before.
        assert_eq!(flat("---\n---\n"), vec![("hr", 1, 1), ("hr", 2, 2)]);
        assert_eq!(
            flat("para\n\n---\ntitle: x\n---\n"),
            vec![("paragraph", 1, 1), ("hr", 3, 3), ("heading", 4, 5)]
        );
    }

    #[test]
    fn fence_contents_are_not_headings() {
        assert!(!parse(DOC)
            .iter()
            .any(|b| b.kind.label() == "heading" && b.start() == 11));
    }

    #[test]
    fn code_block_includes_both_fences() {
        let c = parse(DOC)
            .into_iter()
            .find(|b| b.kind.label() == "code")
            .unwrap();
        assert_eq!((c.start(), c.end()), (10, 12));
    }

    #[test]
    fn nested_item_does_not_overlap_its_parent() {
        let items: Vec<_> = parse(DOC)
            .into_iter()
            .filter(|b| b.kind.label() == "list-item")
            .collect();
        assert_eq!(items.len(), 3);
        assert_eq!((items[1].start(), items[1].end()), (7, 7));
        assert_eq!((items[2].start(), items[2].end()), (8, 8));
    }

    #[test]
    fn task_items_are_list_items() {
        let src = "- [ ] Add validation\n- [x] Write tests\n";
        assert_eq!(flat(src), vec![("list-item", 1, 1), ("list-item", 2, 2)]);
    }

    #[test]
    fn blocks_never_run_past_end_of_file() {
        let b = parse("para with no trailing newline");
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].start(), b[0].end()), (1, 1));
    }

    #[test]
    fn block_at_finds_container_and_falls_back_upward() {
        let b = parse(DOC);
        assert_eq!(b[block_at(&b, 1).unwrap()].kind.label(), "heading");
        assert_eq!(b[block_at(&b, 11).unwrap()].kind.label(), "code");
        assert_eq!(b[block_at(&b, 5).unwrap()].kind.label(), "paragraph");
    }

    #[test]
    fn empty_document_has_no_blocks() {
        assert_eq!(parse(""), [] as [Block; 0]);
        assert_eq!(block_at(&[], 1), None);
    }

    #[test]
    fn crlf_line_endings_do_not_shift_ranges() {
        assert_eq!(
            flat("# H\r\n\r\npara\r\n"),
            vec![("heading", 1, 1), ("paragraph", 3, 3)]
        );
    }

    #[test]
    fn source_lines_ends_a_line_where_commonmark_does() {
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("a", &["a"]),
            ("a\n", &["a"]),
            ("a\n\n", &["a", ""]),
            ("a\nb\n", &["a", "b"]),
            ("a\r\nb\r\n", &["a", "b"]),
            ("a\rb\r", &["a", "b"]),
            // A trailing lone `\r` ends the line it is on; it is not content.
            ("para\r", &["para"]),
            // `\r\r\n` is two endings — a bare `\r`, then a `\r\n` — so the
            // line between them is empty. Pairing greedily would lose it.
            ("a\r\r\nb\n", &["a", "", "b"]),
            ("a\n\rb\n", &["a", "", "b"]),
            ("prüfen\rköde\n", &["prüfen", "köde"]),
        ];
        for (src, want) in cases {
            assert_eq!(source_lines(src), *want, "{src:?}");
        }
    }

    #[test]
    fn a_lone_carriage_return_ends_a_line_the_way_a_newline_does() {
        assert_eq!(
            flat("# H\rpara\r"),
            vec![("heading", 1, 1), ("paragraph", 2, 2)]
        );
        // …and all three endings in one document, which is what a file edited
        // on two machines actually looks like.
        assert_eq!(
            flat("# H\r\n\r\npara\rtail\n"),
            vec![("heading", 1, 1), ("paragraph", 3, 4)]
        );
    }

    #[test]
    fn source_lines_agrees_with_normalising_the_endings_first() {
        for src in MIXED_ENDINGS {
            assert_eq!(source_lines(src), normalised_lines(src), "{src:?}");
        }
    }

    // Two paragraphs, so the document strictly contains the first one. With a
    // single paragraph the two spans are identical and collapse into one entry.
    const INLINE: &str =
        "Use `parse_document` and the [comrak docs](https://docs.rs) now.\n\nSecond paragraph.\n";

    #[test]
    fn tree_reaches_inline_nodes_with_columns() {
        let t = parse_tree(INLINE);
        let stack = containment_stack(&t, Pos::new(1, 32)); // inside "comrak docs"
        let kinds: Vec<_> = stack.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec!["text", "link", "paragraph", "document"]);
    }

    #[test]
    fn expanding_from_a_link_label_widens_to_the_whole_link() {
        let t = parse_tree(INLINE);
        let stack = containment_stack(&t, Pos::new(1, 32));
        let (_, label) = stack[0];
        let (_, link) = stack[1];
        // the label excludes the brackets; the link includes them and the url
        assert!(link.start < label.start && link.end > label.end);
        assert_eq!(link.start.col, 30);
    }

    #[test]
    fn code_span_is_reachable_and_includes_its_backticks() {
        let t = parse_tree(INLINE);
        let stack = containment_stack(&t, Pos::new(1, 8));
        let (kind, span) = stack.iter().find(|(k, _)| *k == "code-span").unwrap();
        assert_eq!(*kind, "code-span");
        assert_eq!(span.start.col, 5);
        assert_eq!(
            &INLINE[span.start.col - 1..span.end.col],
            "`parse_document`"
        );
    }

    #[test]
    fn identical_spans_collapse_so_expansion_always_visibly_moves() {
        let t = parse_tree("Just one paragraph.\n");
        let stack = containment_stack(&t, Pos::new(1, 3));
        let kinds: Vec<_> = stack.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec!["document"]);
    }

    #[test]
    fn columns_are_byte_offsets_not_character_offsets() {
        let src = "Prüfen `köde` hier.\n";
        let t = parse_tree(src);
        let stack = containment_stack(&t, Pos::new(1, 10));
        let (_, span) = stack.iter().find(|(k, _)| *k == "code-span").unwrap();
        assert_eq!(span.start.col, 9);
        assert_eq!(&src[span.start.col - 1..span.end.col], "`köde`");
    }

    #[test]
    fn table_cells_are_reachable_through_the_hierarchy() {
        let t = parse_tree(DOC);
        let kinds: Vec<_> = containment_stack(&t, Pos::new(14, 3))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert!(kinds.contains(&"table-cell"));
        assert!(kinds.contains(&"table-row"));
        assert!(kinds.contains(&"table"));
    }

    /// Slices raw on purpose: a corrected column inside a character must panic here,
    /// not round quietly.
    fn inline_slices(src: &str) -> Vec<(&'static str, String)> {
        fn go(n: &TreeNode, lines: &[&str], out: &mut Vec<(&'static str, String)>) {
            if is_inline(n.kind) && n.span.start.line == n.span.end.line {
                let line = lines[n.span.start.line - 1];
                out.push((
                    n.kind.label(),
                    line[n.span.start.col - 1..n.span.end.col].to_string(),
                ));
            }
            for c in &n.children {
                go(c, lines, out);
            }
        }
        let lines = source_lines(src);
        let mut out = Vec::new();
        go(&parse_tree(src), &lines, &mut out);
        out
    }

    fn slices(src: &str) -> Vec<String> {
        inline_slices(src).into_iter().map(|(_, s)| s).collect()
    }

    /// Expected values are read off comrak 0.54, not assumed.
    #[test]
    fn an_escaped_pipe_does_not_shift_what_an_inline_span_quotes() {
        // One escape: the run holding it, and everything after it in the cell.
        assert_eq!(
            slices("| a \\| b | c *em* d |\n|---|---|\n"),
            ["a \\| b", "c ", "*em*", "em", " d"]
        );
        // Two: the shift accumulates, one byte per escape.
        assert_eq!(
            slices("| a \\| b \\| c *em* tail | z |\n|---|---|\n"),
            ["a \\| b \\| c ", "*em*", "em", " tail", "z"]
        );
        // A code span is unescaped with everything else — the rewrite happens
        // before anything knows a code span is there.
        assert_eq!(
            slices("| `x \\| y` then *em* z |\n|---|\n"),
            ["`x \\| y`", " then ", "*em*", "em", " z"]
        );
        // An escape as the last thing in the cell still moves its own run's end.
        assert_eq!(
            slices("| a *em* b \\| |\n|---|\n"),
            ["a ", "*em*", "em", " b \\|"]
        );
        assert_eq!(
            slices("| \\| | *em* b |\n|---|---|\n"),
            ["|", "*em*", "em", " b"]
        );
        // Inside a container, where the columns start further right.
        assert_eq!(
            slices("> | a \\| b *em* c |\n> |---|\n"),
            ["a \\| b ", "*em*", "em", " c"]
        );
    }

    /// Counting a whole row's escapes, not one cell's, would push later cells right.
    #[test]
    fn the_shift_stops_at_the_edge_of_the_cell_that_causes_it() {
        assert_eq!(
            slices("| a \\| b | c *em* d |\n|---|---|\n"),
            ["a \\| b", "c ", "*em*", "em", " d"]
        );
        assert_eq!(
            slices("| a \\| b | c \\| d *em* e |\n|---|---|\n"),
            ["a \\| b", "c \\| d ", "*em*", "em", " e"]
        );
        // And it does not carry into the next row either.
        assert_eq!(
            slices("| h |\n|---|\n| a \\| b *em* c |\n| p *em* q |\n"),
            ["h", "a \\| b ", "*em*", "em", " c", "p ", "*em*", "em", " q"]
        );
    }

    /// The correction must fire for `\|` and for nothing else.
    #[test]
    fn only_the_pipe_escape_shifts_a_column() {
        assert_eq!(
            slices("| a \\* b \\_ c \\\\ d \\[ e *em* f |\n|---|\n"),
            ["a \\* b \\_ c \\\\ d \\[ e ", "*em*", "em", " f"]
        );
        // `\\|` is an escaped *backslash* and then a pipe. comrak's own state
        // machine clears its flag on the second backslash and drops nothing.
        assert_eq!(
            slices("| a \\\\| b *em* c |\n|---|\n"),
            ["a \\\\| b ", "*em*", "em", " c"]
        );
        // The same escape outside a table is never unescaped at all.
        for src in [
            "para a \\| b *em* c\n",
            "# head a \\| b *em* c\n",
            "- item a \\| b *em* c\n",
        ] {
            let got = slices(src);
            assert!(got.contains(&"*em*".to_string()), "{src:?} -> {got:?}");
            assert!(
                got.iter().any(|s| s.ends_with("a \\| b ")),
                "{src:?} -> {got:?}"
            );
        }
    }

    #[test]
    fn a_paragraph_a_table_absorbed_shifts_the_same_way_a_cell_does() {
        assert_eq!(
            slices("intro \\| text *em* tail\n| a | b |\n|---|---|\n"),
            ["intro \\| text ", "*em*", "em", " tail", "a", "b"]
        );
        assert_eq!(
            slices("first \\| line *em* one\nsecond *em* line\n| a | b |\n|---|---|\n"),
            [
                "first \\| line ",
                "*em*",
                "em",
                " one",
                "second ",
                "*em*",
                "em",
                " line",
                "a",
                "b"
            ]
        );
        assert_eq!(
            slices("first *em* line\nsecond \\| line *em* two\n| a | b |\n|---|---|\n"),
            [
                "first ",
                "*em*",
                "em",
                " line",
                "second \\| line ",
                "*em*",
                "em",
                " two",
                "a",
                "b"
            ]
        );
        // A paragraph with a blank line under it is not a preface — the table
        // never touched its text, and correcting it would break it.
        assert_eq!(
            slices("intro \\| text *em* tail\n\n| a | b |\n|---|---|\n"),
            ["intro \\| text ", "*em*", "em", " tail", "a", "b"]
        );
    }

    #[test]
    fn a_corrected_column_is_still_a_byte_offset_on_a_boundary() {
        assert_eq!(
            slices("| Prüfen \\| köde *em* x |\n|---|\n"),
            ["Prüfen \\| köde ", "*em*", "em", " x"]
        );
        // The escape immediately before a multi-byte character, so the shift
        // has to step over the whole of it.
        assert_eq!(
            slices("| \\| ö *em* ü |\n|---|\n"),
            ["| ö ", "*em*", "em", " ü"]
        );
    }

    /// Oracle: the same text outside a table, where comrak unescapes nothing, so
    /// this cannot pass by agreeing with the correction it checks.
    #[test]
    fn a_cell_quotes_what_the_same_text_quotes_outside_a_table() {
        const BODIES: [&str; 8] = [
            "plain text",
            "a *em* b",
            "a **strong** b",
            "a `code` b",
            "see [lbl](http://x) end",
            "a ~~gone~~ b",
            "Prüfen `köde` ü",
            "a <b>x</b> c",
        ];
        // Both escapes that move a column and every neighbouring shape that
        // must not: an escaped backslash, escapes the inline parser owns.
        const ESCAPES: [&str; 6] = ["", " \\| ", " \\* ", " \\\\| ", " \\\\ ", " \\[ "];

        let mut checked = 0;
        for body in BODIES {
            for head in ESCAPES {
                for tail in ESCAPES {
                    let cell = format!("{head}{body}{tail}");
                    let reference = cell.trim_matches(|c: char| c == ' ' || c == '\t');
                    let doc = format!("|{cell}| second *em* cell |\n|---|---|\n");
                    let want = slices(reference);
                    let got = slices(&doc);
                    assert!(
                        got.starts_with(&want),
                        "cell {cell:?}\n  in a table: {got:?}\n  standalone: {want:?}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, BODIES.len() * ESCAPES.len() * ESCAPES.len());
    }

    fn stack_of(src: &str, pos: Pos) -> Vec<(&'static str, usize, usize)> {
        containment_stack(&parse_tree(src), pos)
            .into_iter()
            .map(|(k, s)| (k, s.start.line, s.end.line))
            .collect()
    }

    const SECTIONS: &str = "\
intro

# A

a para

## B

b para

### C

c para

## D

d para

# E

e para
";

    #[test]
    fn expanding_from_content_walks_out_through_nested_sections() {
        assert_eq!(
            stack_of(SECTIONS, Pos::new(13, 1)),
            vec![
                ("paragraph", 13, 13),
                ("section", 11, 13),
                ("section", 7, 13),
                ("section", 3, 17),
                ("document", 1, 21),
            ]
        );
        assert_eq!(
            stack_of(SECTIONS, Pos::new(7, 4)),
            vec![
                ("text", 7, 7),
                ("heading", 7, 7),
                ("section", 7, 13),
                ("section", 3, 17),
                ("document", 1, 21),
            ]
        );
        assert_eq!(
            stack_of(SECTIONS, Pos::new(1, 1)),
            vec![("paragraph", 1, 1), ("document", 1, 21)]
        );
    }

    #[test]
    fn a_section_ends_at_the_next_heading_of_its_level_or_shallower() {
        let t = parse_tree(SECTIONS);
        let top: Vec<_> = t
            .children
            .iter()
            .map(|n| (n.kind.label(), n.span.start.line, n.span.end.line))
            .collect();
        assert_eq!(
            top,
            vec![("paragraph", 1, 1), ("section", 3, 17), ("section", 19, 21)]
        );
        // Levels may skip: `###` straight under `#` is still inside it, and a
        // later `##` closes the `###` but not the `#`.
        let src = "# A\n\n### C\n\nc\n\n## B\n\nb\n";
        assert_eq!(
            stack_of(src, Pos::new(9, 1)),
            vec![("paragraph", 9, 9), ("section", 7, 9), ("document", 1, 9)],
            "the # section covers the whole document and collapses into it"
        );
        assert_eq!(
            stack_of(src, Pos::new(5, 1))[1..],
            [("section", 3, 5), ("document", 1, 9)]
        );
    }

    #[test]
    fn a_footnote_definition_stays_in_the_section_it_is_written_in() {
        let src = "# A\n\nx[^1]\n\n[^1]: note\n\n# B\n\ny\n";
        let stack = stack_of(src, Pos::new(5, 7));
        assert!(stack.contains(&("footnote", 5, 5)), "{stack:?}");
        assert!(stack.contains(&("section", 1, 5)), "{stack:?}");
    }

    #[test]
    fn a_heading_inside_a_container_opens_no_section() {
        fn any_section(n: &TreeNode) -> bool {
            n.kind.label() == "section" || n.children.iter().any(any_section)
        }
        for src in [
            "> # Q\n>\n> quoted\n\nafter\n",
            "- # L\n\n  item text\n\nafter\n",
        ] {
            assert!(!any_section(&parse_tree(src)), "{src:?}");
        }
    }

    /// Includes a list inside a quote inside an item, which `walk_child` does not count.
    #[test]
    fn tree_and_flat_list_items_agree_on_depth() {
        fn items(n: &TreeNode, out: &mut Vec<(Pos, Kind)>) {
            if matches!(n.kind, Kind::ListItem { .. }) {
                out.push((n.span.start, n.kind));
            }
            for c in &n.children {
                items(c, out);
            }
        }
        let src = "- a\n  - b\n    - c\n  > - q\n- - d\n";
        let mut tree = Vec::new();
        items(&parse_tree(src), &mut tree);
        let flat: Vec<_> = parse(src)
            .into_iter()
            .map(|b| (b.span.start, b.kind))
            .collect();
        tree.sort_by_key(|(p, _)| *p);
        assert_eq!(tree.len(), 6);
        for t in &tree {
            assert!(flat.contains(t), "{t:?} not among {flat:?}");
        }
    }

    #[test]
    fn setext_and_indented_headings_open_sections_from_column_one() {
        let src = "Title\n=====\n\npara\n\n  ## Sub\n\n    code\n";
        let t = parse_tree(src);
        let s = &t.children[0];
        assert_eq!(
            (s.kind, s.span.start),
            (Kind::Section { level: 1 }, Pos::new(1, 1))
        );
        let sub = s
            .children
            .iter()
            .find(|c| c.kind.label() == "section")
            .unwrap();
        assert_eq!(
            (sub.kind, sub.span.start),
            (Kind::Section { level: 2 }, Pos::new(6, 1))
        );
        assert_eq!(sub.span.end.line, 8);
    }

    #[test]
    fn sections_leave_the_navigation_units_alone() {
        let kinds: Vec<_> = parse(SECTIONS).iter().map(|b| b.kind.label()).collect();
        assert!(!kinds.contains(&"section"));
        assert_eq!(kinds.len(), 11);
    }

    #[test]
    fn stack_is_strictly_widening_and_ends_at_the_document() {
        let t = parse_tree(DOC);
        let stack = containment_stack(&t, Pos::new(3, 2));
        assert_eq!(stack.last().unwrap().0, "document");
        for w in stack.windows(2) {
            assert!(w[1].1.start <= w[0].1.start && w[1].1.end >= w[0].1.end);
            assert_ne!(w[0].1, w[1].1, "identical spans should have been collapsed");
        }
    }

    #[test]
    fn stack_outside_any_content_still_yields_the_document() {
        let t = parse_tree(DOC);
        let stack = containment_stack(&t, Pos::new(2, 1));
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].0, "document");
    }

    #[test]
    fn byte_range_on_line_clips_to_the_line() {
        let s = Span {
            start: Pos::new(2, 3),
            end: Pos::new(4, 5),
        };
        assert_eq!(s.byte_range_on(1, 10), None);
        assert_eq!(s.byte_range_on(2, 10), Some((2, 10)));
        assert_eq!(s.byte_range_on(3, 10), Some((0, 10)));
        assert_eq!(s.byte_range_on(4, 10), Some((0, 5)));
        assert_eq!(s.byte_range_on(4, 3), Some((0, 3)));
        assert_eq!(s.byte_range_on(5, 10), None);
    }

    #[test]
    fn inline_motions_step_through_the_nodes_of_a_line() {
        let t = parse_tree(INLINE);
        let mut p = Pos::new(1, 1);
        let mut cols = Vec::new();
        while let Some(next) = next_inline(&t, p) {
            cols.push((next.line, next.col));
            p = next;
        }
        assert!(cols.contains(&(1, 5)), "the code span: {cols:?}");
        assert!(cols.contains(&(1, 30)), "the link: {cols:?}");
        assert!(cols.iter().any(|(l, _)| *l == 3), "{cols:?}");
    }

    #[test]
    fn inline_motions_are_inverses_and_terminate() {
        let t = parse_tree(INLINE);
        let a = next_inline(&t, Pos::new(1, 1)).unwrap();
        let b = next_inline(&t, a).unwrap();
        assert_eq!(prev_inline(&t, b), Some(a));
        // nothing before the first node, nothing after the last
        assert_eq!(prev_inline(&t, Pos::new(1, 1)), None);
        let mut last = Pos::new(1, 1);
        while let Some(n) = next_inline(&t, last) {
            last = n;
        }
        assert_eq!(next_inline(&t, last), None);
    }

    #[test]
    fn inline_motions_reach_a_node_far_past_the_right_edge_of_any_pane() {
        let filler = "word ".repeat(45);
        let src = format!("{filler}[label](https://example.dev) tail.\n");
        let t = parse_tree(&src);
        let link = next_inline(&t, Pos::new(1, 2)).unwrap();
        assert!(link.col > 200, "expected a far column, got {}", link.col);
        let stack = containment_stack(&t, link);
        assert!(
            stack.iter().any(|(k, _)| *k == "link"),
            "cursor should land inside the link: {stack:?}"
        );
    }

    #[test]
    fn inline_motions_on_a_file_without_inline_content_do_nothing() {
        let t = parse_tree("---\n");
        assert_eq!(next_inline(&t, Pos::new(1, 1)), None);
        assert_eq!(prev_inline(&t, Pos::new(9, 9)), None);
    }

    const QDOC: &str = "\
Should I add validation?

Two on one line? Or not? Yes.

A glob `ls *.rs?` is quiet, and https://docs.rs/?q=1 too.

```sh
test -f x && echo ?
```

Is it worth it (really?) and \"is it?\" too.

Really??
";

    fn qlines(src: &str) -> Vec<usize> {
        questions(&parse_tree(src), src)
            .iter()
            .map(|p| p.line)
            .collect()
    }

    #[test]
    fn questions_are_sentence_terminators_not_every_question_mark() {
        assert_eq!(qlines(QDOC), vec![1, 3, 3, 11, 11, 13]);
    }

    #[test]
    fn a_question_mark_inside_a_code_span_or_block_is_not_a_question() {
        assert!(!qlines(QDOC).contains(&5), "code span on line 5");
        assert!(!qlines(QDOC).contains(&8), "fenced block on line 8");
    }

    #[test]
    fn a_definition_the_parser_consumed_holds_no_questions() {
        for src in [
            "[a]: http://x.com?q \"why? not\"\n\npara\n",
            "> [a]: http://x.com \"why? not\"\n",
            "[^fn]: really? yes\n\npara\n",
            "- item\n\n  [a]: /u \"is it? no\"\n",
        ] {
            assert!(qlines(src).is_empty(), "{src:?}: {:?}", qlines(src));
        }
        // A footnote something *does* cite is prose, and keeps its question.
        assert_eq!(qlines("x[^fn]\n\n[^fn]: really? yes\n"), vec![3]);
        assert_eq!(qlines("# Why? Because\n"), vec![1]);
        assert_eq!(qlines("| a |\n|---|\n| why? not |\n"), vec![3]);
        // And the plain backend's paragraphs, which are the only nodes it has.
        let src = "Is this plain? yes\n";
        assert_eq!(
            questions(&crate::plain::parse_tree(src), src),
            vec![Pos::new(1, 14)]
        );
    }

    #[test]
    fn a_query_string_is_not_a_question() {
        assert_eq!(
            qlines("See https://docs.rs/?q=1 for more.\n"),
            [] as [usize; 0]
        );
    }

    #[test]
    fn closing_punctuation_may_sit_between_the_mark_and_the_space() {
        assert_eq!(qlines("Is it (really?) so?\n"), vec![1, 1]);
        assert_eq!(qlines("She asked \"why?\" twice.\n"), vec![1]);
        assert_eq!(qlines("*Really?* he said.\n"), vec![1]);
    }

    /// Only the last mark of a run terminates the sentence, so `??` is one
    /// stop, not two on the same word.
    #[test]
    fn a_run_of_question_marks_yields_one_stop() {
        let q = questions(&parse_tree("Really??\n"), "Really??\n");
        assert_eq!(q, vec![Pos::new(1, 8)]);
    }

    #[test]
    fn columns_are_byte_offsets_so_umlauts_do_not_shift_them() {
        let src = "Wieso Ünicode?\n";
        let q = questions(&parse_tree(src), src);
        assert_eq!(q, vec![Pos::new(1, src.find('?').unwrap() + 1)]);
    }

    #[test]
    fn a_question_after_a_bare_carriage_return_is_on_the_line_it_is_on() {
        let src = "x\ry? yes\n";
        assert_eq!(questions(&parse_tree(src), src), vec![Pos::new(2, 2)]);
        let src = "# Heading\r\n\r\nIs it?\rAnd this one?\n";
        assert_eq!(
            questions(&parse_tree(src), src),
            vec![Pos::new(3, 6), Pos::new(4, 13)]
        );
    }

    /// A position measured against a different line split fails this without anyone
    /// predicting which line it lands on.
    #[test]
    fn every_reported_position_names_a_question_mark_in_the_line_it_names() {
        let corpus: Vec<String> = MIXED_ENDINGS
            .iter()
            .map(|s| format!("{s}\nAnd a trailing question?\n"))
            .chain(
                [
                    QDOC,
                    "x\ry? yes\n",
                    "Is it?\rReally?\r\nOr not?\n",
                    "prüfen — köde?\rzweite Zeile ö?\n",
                    "no questions here at all\r\n",
                ]
                .iter()
                .map(ToString::to_string),
            )
            .collect();

        for src in &corpus {
            let lines = source_lines(src);
            for p in questions(&parse_tree(src), src) {
                let line = lines
                    .get(p.line - 1)
                    .unwrap_or_else(|| panic!("{src:?}: {p:?} names no line"));
                assert_eq!(
                    line.as_bytes().get(p.col - 1).copied(),
                    Some(b'?'),
                    "{src:?}: {p:?} names {line:?}"
                );
            }
        }
    }
}
