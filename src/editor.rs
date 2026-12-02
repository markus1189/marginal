//! The comment editor: a small multi-line buffer with readline bindings.
//!
//! Byte-indexed, and every cursor move lands on a character boundary. Two word
//! definitions, on purpose, matching readline: `C-w` is whitespace-delimited and
//! eats punctuation; `M-DEL`, `M-d`, `M-b` and `M-f` are alphanumeric. No kill
//! ring: killed text is gone.
//!
//! # History and the draft slot
//!
//! As in readline, the line being composed sits in a slot below the history, so
//! recalling an entry never costs the draft:
//!
//! * The first `C-p` that leaves the draft parks it; nothing typed afterwards
//!   overwrites it.
//! * `C-n` past the newest entry restores it and empties the slot. `submit` and
//!   `start_fresh` empty it too.
//! * `cancel` moves the parked draft and the composed buffer into the history.
//! * An edit to a recalled entry ends browsing but not the slot. The edit lives
//!   only while you stay on the entry; walking away discards it. This is a
//!   deliberate simplification, since losing the draft would be data loss.

#[derive(Debug, Default)]
pub struct Editor {
    text: String,
    /// Byte index, always on a character boundary.
    cursor: usize,
    history: Vec<String>,
    /// `None` while editing; `Some(i)` while browsing history.
    browsing: Option<usize>,
    /// The parked draft, from the `C-p` that parks it until the `C-n` that
    /// restores it. Separate from `browsing`: an edit ends browsing, not parking.
    stash: Option<String>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Cursor as `(row, byte column)`, both 0-based.
    pub fn row_col(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor];
        let row = before.matches('\n').count();
        let col = self.cursor - before.rfind('\n').map_or(0, |i| i + 1);
        (row, col)
    }

    pub fn rows(&self) -> Vec<&str> {
        self.text.split('\n').collect()
    }

    pub fn start_fresh(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.browsing = None;
        self.stash = None;
    }

    pub fn submit(&mut self) -> String {
        let out = self.text.clone();
        self.remember(&out);
        self.start_fresh();
        out
    }

    /// Adds `text` to the recall history without putting it in the buffer.
    pub fn remember(&mut self, text: &str) {
        if !text.trim().is_empty() && self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_string());
        }
    }

    /// Abandons the comment into the history instead of losing it: the parked
    /// draft and the composed buffer become entries, so the next `C-p` recalls
    /// them. An untouched recall is skipped, since the history holds it already.
    /// Returns whether anything was kept.
    pub fn cancel(&mut self) -> bool {
        let untouched_recall = self
            .browsing
            .is_some_and(|i| self.history.get(i) == Some(&self.text));
        let mut kept = false;
        let draft = self.stash.take();
        let shown = (!untouched_recall).then(|| std::mem::take(&mut self.text));
        for text in [draft, shown].into_iter().flatten() {
            if !text.trim().is_empty() && self.history.last() != Some(&text) {
                self.history.push(text);
                kept = true;
            }
        }
        self.start_fresh();
        kept
    }

    pub fn set(&mut self, s: &str) {
        self.text = s.to_string();
        self.cursor = self.text.len();
        self.browsing = None;
        self.stash = None;
    }

    fn prev(&self, i: usize) -> usize {
        let mut i = i.min(self.text.len());
        if i == 0 {
            return 0;
        }
        i -= 1;
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next(&self, i: usize) -> usize {
        let mut i = i.min(self.text.len());
        if i >= self.text.len() {
            return self.text.len();
        }
        i += 1;
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn char_before(&self, i: usize) -> Option<char> {
        self.text[..i].chars().next_back()
    }

    fn char_at(&self, i: usize) -> Option<char> {
        self.text[i..].chars().next()
    }

    // Movement does not end history browsing: the parked draft must stay
    // reachable by `C-n`.
    pub fn left(&mut self) {
        self.cursor = self.prev(self.cursor);
    }

    pub fn right(&mut self) {
        self.cursor = self.next(self.cursor);
    }

    /// `C-a`
    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    /// `C-e`
    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    /// Up: the row above, at the same character column or its end. `false` on
    /// the first row; the caller then falls back to history.
    pub fn up(&mut self) -> bool {
        let start = self.line_start();
        if start == 0 {
            return false;
        }
        let col = self.text[start..self.cursor].chars().count();
        let above = self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = self.at_column(above, start - 1, col);
        true
    }

    /// Down: the mirror of `up`; `false` on the last row.
    pub fn down(&mut self) -> bool {
        let end = self.line_end();
        if end == self.text.len() {
            return false;
        }
        let col = self.text[self.line_start()..self.cursor].chars().count();
        let below = end + 1;
        let below_end = self.text[below..]
            .find('\n')
            .map_or(self.text.len(), |i| below + i);
        self.cursor = self.at_column(below, below_end, col);
        true
    }

    fn at_column(&self, start: usize, end: usize, col: usize) -> usize {
        self.text[start..end]
            .char_indices()
            .nth(col)
            .map_or(end, |(i, _)| start + i)
    }

    /// `M-b`
    pub fn word_left(&mut self) {
        let mut i = self.cursor;
        while i > 0 && !self.char_before(i).is_some_and(is_word) {
            i = self.prev(i);
        }
        while i > 0 && self.char_before(i).is_some_and(is_word) {
            i = self.prev(i);
        }
        self.cursor = i;
    }

    /// `M-f`
    pub fn word_right(&mut self) {
        let mut i = self.cursor;
        let n = self.text.len();
        while i < n && !self.char_at(i).is_some_and(is_word) {
            i = self.next(i);
        }
        while i < n && self.char_at(i).is_some_and(is_word) {
            i = self.next(i);
        }
        self.cursor = i;
    }

    const fn browsing_off(&mut self) {
        self.browsing = None;
    }

    /// Deletes `start..end` and leaves the cursor at `start`. Ends browsing only
    /// when something was deleted: a kill aimed at an empty range is no edit, and
    /// ending browsing there would strand the parked draft.
    fn kill_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.text.replace_range(start..end, "");
        self.cursor = start;
        self.browsing_off();
    }

    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.browsing_off();
    }

    /// A bracketed paste, arriving as one string. Line endings become `\n` (a
    /// terminal sends `\r` for Enter inside a paste, and CRLF keeps both). Control
    /// characters other than tab are dropped: an escape sequence copied from a
    /// terminal does not belong in a comment the agent reads as markdown.
    pub fn paste(&mut self, s: &str) {
        let clean: String = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.browsing_off();
    }

    /// `C-j`
    pub fn newline(&mut self) {
        self.insert('\n');
    }

    pub fn backspace(&mut self) {
        self.kill_range(self.prev(self.cursor), self.cursor);
    }

    /// `C-d`
    pub fn delete_forward(&mut self) {
        self.kill_range(self.cursor, self.next(self.cursor));
    }

    /// `C-k` — to end of line, or swallow the newline when already there.
    pub fn kill_to_end(&mut self) {
        let e = self.line_end();
        if e == self.cursor {
            self.kill_range(e, self.next(e));
        } else {
            self.kill_range(self.cursor, e);
        }
    }

    /// `C-u` — readline's `unix-line-discard`: back to the start of the line,
    /// leaving whatever sits after the cursor.
    pub fn kill_to_start(&mut self) {
        self.kill_range(self.line_start(), self.cursor);
    }

    /// `C-w` — whitespace-delimited, so it takes punctuation with it.
    pub fn kill_word_back_ws(&mut self) {
        let mut i = self.cursor;
        while i > 0 && self.char_before(i).is_some_and(char::is_whitespace) {
            i = self.prev(i);
        }
        while i > 0 && !self.char_before(i).is_some_and(char::is_whitespace) {
            i = self.prev(i);
        }
        self.kill_range(i, self.cursor);
    }

    /// `M-DEL`
    pub fn kill_word_back(&mut self) {
        let start = self.cursor;
        self.word_left();
        self.kill_range(self.cursor, start);
    }

    /// `M-d`
    pub fn kill_word_forward(&mut self) {
        let start = self.cursor;
        self.word_right();
        let end = self.cursor;
        self.cursor = start;
        self.kill_range(start, end);
    }

    /// `C-p`
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let i = match self.browsing {
            None => {
                // Park only if the buffer is the draft. After an edit to a recalled
                // entry, browsing is off but the slot is full, and the screen shows
                // that entry: parking it would overwrite the draft.
                if self.stash.is_none() {
                    self.stash = Some(self.text.clone());
                }
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.browsing = Some(i);
        self.text = self.history[i].clone();
        self.cursor = self.text.len();
    }

    /// `C-n`
    pub fn history_next(&mut self) {
        let Some(i) = self.browsing else { return };
        if i + 1 >= self.history.len() {
            self.browsing = None;
            self.text = self.stash.take().unwrap_or_default();
        } else {
            self.browsing = Some(i + 1);
            self.text = self.history[i + 1].clone();
        }
        self.cursor = self.text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(text: &str, cursor: usize) -> Editor {
        let mut e = Editor::default();
        e.set(text);
        e.cursor = cursor;
        e
    }

    fn show(e: &Editor) -> String {
        let mut s = e.text.clone();
        s.insert(e.cursor, '|');
        s
    }

    #[test]
    fn typing_and_backspace() {
        let mut e = Editor::default();
        for c in "abc".chars() {
            e.insert(c);
        }
        assert_eq!(show(&e), "abc|");
        e.backspace();
        assert_eq!(show(&e), "ab|");
        e.left();
        e.insert('X');
        assert_eq!(show(&e), "aX|b");
    }

    #[test]
    fn backspace_at_the_start_is_a_no_op() {
        let mut e = ed("abc", 0);
        e.backspace();
        assert_eq!(show(&e), "|abc");
    }

    #[test]
    fn ctrl_a_and_ctrl_e_are_line_local() {
        let mut e = ed("first line\nsecond line", 15);
        e.home();
        assert_eq!(show(&e), "first line\n|second line");
        e.end();
        assert_eq!(show(&e), "first line\nsecond line|");
        e.home();
        e.left(); // across the newline
        e.home();
        assert_eq!(show(&e), "|first line\nsecond line");
    }

    #[test]
    fn ctrl_j_inserts_a_newline_without_committing() {
        let mut e = Editor::default();
        for c in "one".chars() {
            e.insert(c);
        }
        e.newline();
        for c in "two".chars() {
            e.insert(c);
        }
        assert_eq!(e.text(), "one\ntwo");
        assert_eq!(e.rows(), vec!["one", "two"]);
        assert_eq!(e.row_col(), (1, 3));
    }

    #[test]
    fn ctrl_u_kills_to_line_start_and_keeps_the_tail() {
        let mut e = ed("hello world", 6);
        e.kill_to_start();
        assert_eq!(show(&e), "|world");
    }

    #[test]
    fn ctrl_u_on_the_second_line_leaves_the_first_alone() {
        let mut e = ed("keep me\ndrop this", 13);
        e.kill_to_start();
        assert_eq!(show(&e), "keep me\n|this");
    }

    #[test]
    fn ctrl_k_kills_to_end_then_swallows_the_newline() {
        let mut e = ed("hello world", 5);
        e.kill_to_end();
        assert_eq!(show(&e), "hello|");

        let mut e = ed("one\ntwo", 3);
        e.kill_to_end(); // already at line end -> join the lines
        assert_eq!(show(&e), "one|two");
    }

    #[test]
    fn ctrl_w_is_whitespace_delimited_and_takes_punctuation() {
        let mut e = ed("call foo.bar()", 14);
        e.kill_word_back_ws();
        assert_eq!(show(&e), "call |");
    }

    #[test]
    fn ctrl_w_skips_trailing_whitespace_first() {
        let mut e = ed("one two   ", 10);
        e.kill_word_back_ws();
        assert_eq!(show(&e), "one |");
    }

    #[test]
    fn meta_del_stops_at_punctuation_unlike_ctrl_w() {
        let mut e = ed("call foo.bar()", 14);
        e.kill_word_back();
        assert_eq!(show(&e), "call foo.|");
        e.kill_word_back();
        assert_eq!(show(&e), "call |");
    }

    #[test]
    fn meta_d_kills_the_word_ahead() {
        // From the space before a word, readline takes the space with it.
        let mut e = ed("delete this word", 6);
        e.kill_word_forward();
        assert_eq!(show(&e), "delete| word");

        // Sitting on the word itself, only the word goes.
        let mut e = ed("delete this word", 7);
        e.kill_word_forward();
        assert_eq!(show(&e), "delete | word");
    }

    #[test]
    fn ctrl_d_deletes_forward_and_stops_at_the_end() {
        let mut e = ed("abc", 1);
        e.delete_forward();
        assert_eq!(show(&e), "a|c");
        e.end();
        e.delete_forward();
        assert_eq!(show(&e), "ac|");
    }

    #[test]
    fn word_motions_move_without_editing() {
        let mut e = ed("alpha beta gamma", 16);
        e.word_left();
        assert_eq!(show(&e), "alpha beta |gamma");
        e.word_left();
        assert_eq!(show(&e), "alpha |beta gamma");
        e.word_right();
        assert_eq!(show(&e), "alpha beta| gamma");
    }

    #[test]
    fn every_operation_respects_character_boundaries() {
        let mut e = ed("Prüfen köde ✓", 0);
        e.right();
        e.right();
        e.right(); // P, r, ü
        assert_eq!(e.cursor, 4);
        e.backspace();
        assert_eq!(e.text(), "Prfen köde ✓");
        e.end();
        e.kill_word_back_ws();
        assert_eq!(e.text(), "Prfen köde ");
        e.kill_word_back_ws();
        assert_eq!(e.text(), "Prfen ");
    }

    #[test]
    fn history_recalls_previous_comments_and_returns() {
        let mut e = Editor::default();
        e.set("first");
        e.submit();
        e.set("second");
        e.submit();

        e.set("draft");
        e.history_prev();
        assert_eq!(e.text(), "second");
        e.history_prev();
        assert_eq!(e.text(), "first");
        e.history_prev(); // clamped at the oldest
        assert_eq!(e.text(), "first");
        e.history_next();
        assert_eq!(e.text(), "second");
        e.history_next(); // back to what was being typed
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn a_cursor_motion_does_not_throw_away_the_stashed_draft() {
        for motion in [
            Editor::left,
            Editor::right,
            Editor::home,
            Editor::end,
            Editor::word_left,
            Editor::word_right,
        ] {
            let mut e = Editor::default();
            e.set("old comment");
            e.submit();

            e.set("my new draft");
            e.history_prev();
            assert_eq!(e.text(), "old comment");
            motion(&mut e);
            e.history_next();
            assert_eq!(e.text(), "my new draft", "draft lost by a cursor motion");
        }
    }

    /// The cursor sits where recall left it, or at line start after `C-a`.
    #[test]
    fn a_kill_that_kills_nothing_does_not_throw_away_the_stashed_draft() {
        let home = Editor::home as fn(&mut Editor);
        for (name, aim, kill) in [
            (
                "C-k at the end",
                None,
                Editor::kill_to_end as fn(&mut Editor),
            ),
            ("M-d at the end", None, Editor::kill_word_forward),
            ("C-u at the start", Some(home), Editor::kill_to_start),
            ("M-DEL at the start", Some(home), Editor::kill_word_back),
            ("C-w at the start", Some(home), Editor::kill_word_back_ws),
            ("C-d at the end", None, Editor::delete_forward),
            ("BS at the start", Some(home), Editor::backspace),
        ] {
            let mut e = Editor::default();
            e.set("old comment");
            e.submit();

            e.set("my new draft");
            e.history_prev();
            assert_eq!(e.text(), "old comment");
            if let Some(motion) = aim {
                motion(&mut e);
            }
            kill(&mut e);
            assert_eq!(e.text(), "old comment", "{name} was not a no-op");
            e.history_next();
            assert_eq!(e.text(), "my new draft", "draft lost by {name}");
        }
    }

    #[test]
    fn a_kill_that_kills_something_still_ends_browsing() {
        for (name, kill) in [
            ("C-k", Editor::kill_to_end as fn(&mut Editor)),
            ("C-u", Editor::kill_to_start),
            ("C-w", Editor::kill_word_back_ws),
            ("M-DEL", Editor::kill_word_back),
            ("C-d", Editor::delete_forward),
            ("BS", Editor::backspace),
        ] {
            let mut e = Editor::default();
            e.set("old comment");
            e.submit();

            e.set("my new draft");
            e.history_prev();
            e.word_left(); // "old |comment" — every kill above has a target
            kill(&mut e);
            assert_ne!(e.text(), "old comment", "{name} killed nothing");
            let after = e.text().to_string();
            e.history_next();
            assert_eq!(e.text(), after, "{name} left browsing on");
        }

        let mut e = Editor::default();
        e.set("old comment");
        e.submit();
        e.set("my new draft");
        e.history_prev();
        e.home();
        e.kill_word_forward();
        assert_eq!(e.text(), " comment");
        e.history_next();
        assert_eq!(e.text(), " comment", "M-d left browsing on");
    }

    #[test]
    fn history_ignores_blanks_and_immediate_repeats() {
        let mut e = Editor::default();
        e.set("  ");
        e.submit();
        e.set("same");
        e.submit();
        e.set("same");
        e.submit();
        e.history_prev();
        assert_eq!(e.text(), "same");
        e.history_prev();
        assert_eq!(e.text(), "same");
        assert_eq!(e.history.len(), 1);
    }

    #[test]
    fn typing_after_a_recall_stops_browsing() {
        let mut e = Editor::default();
        e.set("old");
        e.submit();
        e.set("new draft");
        e.history_prev();
        assert_eq!(e.text(), "old");
        e.insert('!');
        e.history_next();
        assert_eq!(e.text(), "old!");
    }

    /// The slot belongs to the draft alone: it is filled once, by the `C-p` that parks it.
    #[test]
    fn an_edit_to_a_recalled_comment_never_takes_the_drafts_slot() {
        let mut e = Editor::default();
        e.set("old");
        e.submit();

        e.set("my draft");
        e.history_prev();
        assert_eq!(e.text(), "old");
        e.insert('!'); // browsing off, draft still parked
        e.history_prev();
        assert_eq!(e.text(), "old", "the edit went into the history");
        e.history_next();
        assert_eq!(e.text(), "my draft", "the draft was overwritten");
    }

    #[test]
    fn the_draft_slot_is_refilled_by_the_next_walk_through_the_history() {
        let mut e = Editor::default();
        e.set("first");
        e.submit();
        e.set("second");
        e.submit();

        e.set("draft one");
        e.history_prev();
        e.history_prev();
        assert_eq!(e.text(), "first");
        e.history_next();
        e.history_next();
        assert_eq!(e.text(), "draft one");

        // Same buffer, edited, and away again: the slot holds the new text.
        e.insert('!');
        e.history_prev();
        assert_eq!(e.text(), "second");
        e.history_next();
        assert_eq!(e.text(), "draft one!");
    }

    #[test]
    fn walking_away_from_an_edited_comment_discards_the_edit() {
        let mut e = Editor::default();
        for c in ["first", "second"] {
            e.set(c);
            e.submit();
        }

        e.set("draft");
        e.history_prev();
        e.history_prev();
        assert_eq!(e.text(), "first");
        e.insert('!');
        assert_eq!(e.text(), "first!");

        e.history_prev();
        assert_eq!(e.text(), "second", "the walk did not restart at the newest");
        e.history_next();
        assert_eq!(e.text(), "draft");
        assert!(!e.history.iter().any(|h| h == "first!"));
    }

    #[test]
    fn a_paste_inserts_at_the_cursor_with_its_line_breaks_normalised() {
        let mut e = ed("see: .", 5);
        e.paste("one\r\ntwo\rthree\nfour");
        assert_eq!(show(&e), "see: one\ntwo\nthree\nfour|.");
        assert_eq!(e.rows().len(), 4);

        // Escape sequences and other controls go; tabs and non-ASCII stay.
        let mut e = Editor::default();
        e.paste("a\u{1b}[31mb\tü\u{7}");
        assert_eq!(show(&e), "a[31mb\tü|");
    }

    #[test]
    fn an_empty_paste_does_not_end_history_browsing() {
        let mut e = Editor::default();
        e.set("old");
        e.submit();
        e.set("draft");
        e.history_prev();
        e.paste("\u{1b}");
        e.history_next();
        assert_eq!(e.text(), "draft");

        e.history_prev();
        e.paste("!");
        e.history_next();
        assert_eq!(e.text(), "old!", "a real paste is an edit");
    }

    #[test]
    fn a_cancelled_draft_is_one_recall_away() {
        let mut e = Editor::default();
        e.set("older");
        e.submit();
        e.set("a long\nmulti-line\ndraft");
        assert!(e.cancel());
        assert!(e.text().is_empty(), "cancel must still clear the buffer");

        e.history_prev();
        assert_eq!(e.text(), "a long\nmulti-line\ndraft");
        e.history_prev();
        assert_eq!(e.text(), "older", "the cancelled draft displaced history");
    }

    #[test]
    fn cancelling_a_recall_keeps_the_parked_draft_not_a_duplicate() {
        let mut e = Editor::default();
        for c in ["first", "second"] {
            e.set(c);
            e.submit();
        }
        e.set("my draft");
        e.history_prev();
        e.history_prev();
        assert_eq!(e.text(), "first");
        assert!(e.cancel());
        assert_eq!(e.history, ["first", "second", "my draft"]);

        e.set("draft two");
        e.history_prev();
        e.insert('!');
        assert_eq!(e.text(), "my draft!");
        assert!(e.cancel());
        assert_eq!(
            e.history,
            ["first", "second", "my draft", "draft two", "my draft!"]
        );
    }

    #[test]
    fn cancelling_nothing_keeps_nothing() {
        let mut e = Editor::default();
        e.set("  \n ");
        assert!(!e.cancel());
        e.set("same");
        e.submit();
        e.set("same");
        assert!(!e.cancel());
        e.history_prev();
        assert!(!e.cancel());
        assert_eq!(e.history, ["same"]);
    }

    #[test]
    fn up_and_down_move_between_rows_and_stop_at_the_edges() {
        let mut e = ed("first row\nab\nthird row", 21); // "third ro|w"
        assert!(e.up());
        assert_eq!(
            show(&e),
            "first row\nab|\nthird row",
            "clamped to the row end"
        );
        assert!(e.up());
        assert_eq!(show(&e), "fi|rst row\nab\nthird row");
        assert!(!e.up(), "moved above the first row");
        assert_eq!(show(&e), "fi|rst row\nab\nthird row");
        assert!(e.down());
        assert!(e.down());
        assert_eq!(show(&e), "first row\nab\nth|ird row");
        assert!(!e.down(), "moved below the last row");

        // Characters, not bytes: two umlauts are two columns, four bytes.
        let mut e = ed("äöx\nabc", 4); // "äö|x"
        assert!(e.down());
        assert_eq!(show(&e), "äöx\nab|c");
        assert!(e.up());
        assert_eq!(show(&e), "äö|x\nabc");

        let mut e = ed("a\n\nb", 4);
        assert!(e.up());
        assert_eq!(show(&e), "a\n|\nb");
        assert!(!Editor::default().up() && !Editor::default().down());
    }

    #[test]
    fn submit_clears_the_buffer() {
        let mut e = Editor::default();
        e.set("something");
        assert_eq!(e.submit(), "something");
        assert_eq!(e.text(), "");
        assert_eq!(e.cursor, 0);
    }

    #[test]
    fn operations_on_an_empty_buffer_never_panic() {
        let mut e = Editor::default();
        e.left();
        e.right();
        e.home();
        e.end();
        e.backspace();
        e.delete_forward();
        e.kill_to_end();
        e.kill_to_start();
        e.kill_word_back();
        e.kill_word_back_ws();
        e.kill_word_forward();
        e.word_left();
        e.word_right();
        e.history_prev();
        e.history_next();
        assert_eq!(e.text(), "");
        assert_eq!(e.text().trim(), "");
    }
}
