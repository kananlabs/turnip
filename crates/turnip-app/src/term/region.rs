//! The live region has one anchor: its top row. All output starts there,
//! and every repaint returns there. Only writing new content may scroll.

use std::io::{self, Write};

use crossterm::{cursor, queue, terminal};

use super::StyledLine;

#[derive(Default)]
pub(super) struct Region {
    rows: usize,
    cursor_row: usize,
    /// Rows currently painted in the live region, used for incremental updates.
    painted: Vec<StyledLine>,
    painted_width: usize,
}

/// Hard-wrap without changing spaces (input and code must retain them).
pub(super) fn wrap_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut column = 0;
    for mut ch in text.chars() {
        let mut cells = turnip_core::text::char_width(ch).unwrap_or(0);
        if cells > width {
            ch = '�';
            cells = 1;
        }
        if column + cells > width {
            rows.push(String::new());
            column = 0;
        }
        rows.last_mut().unwrap().push(ch);
        column += cells;
    }
    rows
}

/// Expand logical lines before counting rows. Never let untrusted text send
/// cursor commands, or let an embedded newline bypass the row accounting.
fn screen_lines(lines: &[StyledLine], width: usize) -> Vec<StyledLine> {
    let mut rows = Vec::new();
    for line in lines {
        let text = turnip_core::text::sanitize_str(&line.text);
        for logical in text.split('\n') {
            let wrapped = if line.hard_wrap {
                wrap_line(logical, width)
            } else {
                turnip_core::text::wrap_line(logical, width)
            };
            rows.extend(
                wrapped
                    .into_iter()
                    .map(|row| StyledLine::styled(row, line.style)),
            );
        }
    }
    rows
}

impl Region {
    fn top(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.cursor_row > 0 {
            queue!(out, cursor::MoveUp(self.cursor_row as u16))?;
        }
        queue!(out, cursor::MoveToColumn(0))?;
        self.cursor_row = 0;
        Ok(())
    }

    pub fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.top(out)?;
        if self.rows > 0 || !self.painted.is_empty() {
            queue!(out, terminal::Clear(terminal::ClearType::FromCursorDown))?;
        }
        self.rows = 0;
        self.painted.clear();
        self.painted_width = 0;
        Ok(())
    }

    #[cfg(test)]
    pub fn push(
        &mut self,
        out: &mut impl Write,
        lines: &[StyledLine],
        width: usize,
    ) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        self.clear(out)?;
        for line in screen_lines(lines, width) {
            out.write_all(line.render().as_bytes())?;
            out.write_all(b"\r\n")?;
        }
        Ok(())
    }

    /// Commit finished scrollback lines and repaint the live region as one
    /// frame, so the terminal never sees an erased live region in between.
    pub fn frame(
        &mut self,
        out: &mut impl Write,
        committed: &[StyledLine],
        live: &[StyledLine],
        (width, height): (usize, usize),
    ) -> io::Result<()> {
        if !committed.is_empty() {
            self.clear(out)?;
            for line in screen_lines(committed, width.max(1)) {
                out.write_all(line.render().as_bytes())?;
                out.write_all(b"\r\n")?;
            }
        }
        self.render(out, live, (width, height))
    }

    /// Rewrite every visible row. Used initially, after a width change, and
    /// when the region grows past the rows previously painted.
    fn repaint_all(
        &mut self,
        out: &mut impl Write,
        visible: &[StyledLine],
        width: usize,
    ) -> io::Result<()> {
        self.clear(out)?;
        for (index, line) in visible.iter().enumerate() {
            if index > 0 {
                out.write_all(b"\r\n")?;
            }
            out.write_all(line.render().as_bytes())?;
        }
        self.rows = visible.len();
        self.painted = visible.to_vec();
        self.painted_width = width;
        self.cursor_row = self.rows.saturating_sub(1);
        self.top(out)
    }

    pub fn render(
        &mut self,
        out: &mut impl Write,
        lines: &[StyledLine],
        (width, height): (usize, usize),
    ) -> io::Result<()> {
        let width = width.max(1);
        let rows = screen_lines(lines, width);
        let visible = &rows[rows.len().saturating_sub(height.max(1))..];

        // Growing past the previous painted rows, or a resize, can scroll the
        // screen. Fall back to the full repaint path there; steady updates
        // stay within the existing region and only rewrite changed rows.
        if width != self.painted_width || visible.len() > self.painted.len() {
            return self.repaint_all(out, visible, width);
        }

        self.top(out)?;
        let mut current_row = 0usize;
        for index in 0..self.painted.len() {
            let next = visible.get(index);
            let old = &self.painted[index];
            let changed = next.is_some_and(|line| line != old);
            let removed = next.is_none();
            if !changed && !removed {
                continue;
            }
            if index > current_row {
                queue!(out, cursor::MoveDown((index - current_row) as u16))?;
                current_row = index;
            }
            queue!(out, cursor::MoveToColumn(0))?;
            queue!(out, terminal::Clear(terminal::ClearType::UntilNewLine))?;
            if let Some(line) = next {
                out.write_all(line.render().as_bytes())?;
            }
        }
        self.rows = visible.len();
        self.painted = visible.to_vec();
        self.cursor_row = current_row;
        self.top(out)
    }

    pub fn cursor(
        &mut self,
        out: &mut impl Write,
        row: usize,
        column: usize,
        width: usize,
    ) -> io::Result<()> {
        self.top(out)?;
        self.cursor_row = row.min(self.rows.saturating_sub(1));
        if self.cursor_row > 0 {
            queue!(out, cursor::MoveDown(self.cursor_row as u16))?;
        }
        queue!(
            out,
            cursor::MoveToColumn(column.min(width.saturating_sub(1)) as u16)
        )?;
        Ok(())
    }

    pub fn finish(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.top(out)?;
        if self.rows > 1 {
            queue!(out, cursor::MoveDown(self.rows as u16 - 1))?;
        }
        out.write_all(b"\r\n")?;
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Screen {
        region: Region,
        parser: vt100::Parser,
        bytes: Vec<u8>,
        size: (usize, usize),
    }

    impl Screen {
        fn new(width: usize, height: usize) -> Self {
            Self {
                region: Region::default(),
                parser: vt100::Parser::new(height as u16, width as u16, 100),
                bytes: Vec::new(),
                size: (width, height),
            }
        }

        fn flush(&mut self) {
            self.parser.process(&self.bytes);
            self.bytes.clear();
        }

        fn process(&mut self, bytes: &[u8]) {
            self.parser.process(bytes);
        }

        fn render(&mut self, lines: &[StyledLine]) {
            self.region
                .render(&mut self.bytes, lines, self.size)
                .unwrap();
            self.flush();
        }

        fn cursor(&mut self, row: usize, column: usize) {
            self.region
                .cursor(&mut self.bytes, row, column, self.size.0)
                .unwrap();
            self.flush();
        }

        fn push(&mut self, text: &str) {
            self.region
                .push(&mut self.bytes, &[StyledLine::plain(text)], self.size.0)
                .unwrap();
            self.flush();
        }

        fn contents(&self) -> String {
            self.parser.screen().contents()
        }
    }

    #[test]
    fn wrapped_region_does_not_walk_or_scroll_on_repaint() {
        let mut screen = Screen::new(12, 8);
        screen.push("transcript");
        let lines = [
            StyledLine::plain("a long picker title that wraps"),
            StyledLine::plain("/filter"),
        ];
        screen.render(&lines);
        screen.cursor(3, 4);
        let expected = screen.contents();
        let cursor = screen.parser.screen().cursor_position();
        for _ in 0..100 {
            screen.render(&lines);
            screen.cursor(3, 4);
            assert_eq!(screen.contents(), expected);
            assert_eq!(screen.parser.screen().cursor_position(), cursor);
        }
        assert!(screen.contents().starts_with("transcript\n"));
    }

    #[test]
    fn full_screen_region_can_shrink_and_grow_without_scrolling() {
        let mut screen = Screen::new(8, 4);
        let large: Vec<_> = ["one", "two", "three", "four"]
            .map(StyledLine::plain)
            .into();
        screen.render(&large);
        let expected = screen.contents();
        for _ in 0..100 {
            screen.render(&[StyledLine::plain("short")]);
            assert_eq!(screen.contents(), "short");
            screen.render(&large);
            assert_eq!(screen.contents(), expected);
        }
    }

    #[test]
    fn repaint_at_the_bottom_does_not_add_scrollback() {
        let mut screen = Screen::new(10, 4);
        screen.push("history 1\nhistory 2\nhistory 3");
        let lines = [
            StyledLine::plain("title"),
            StyledLine::plain("filter"),
            StyledLine::plain("item"),
        ];
        screen.render(&lines);
        let expected = screen.contents();
        let mut history = screen.parser.screen().clone();
        history.set_scrollback(usize::MAX);
        let scrollback = history.scrollback();
        assert!(scrollback > 0);
        for _ in 0..100 {
            screen.render(&lines);
            assert_eq!(screen.contents(), expected);
        }
        let mut history = screen.parser.screen().clone();
        history.set_scrollback(usize::MAX);
        assert_eq!(history.scrollback(), scrollback);
    }

    #[test]
    fn resizing_keeps_subsequent_repaints_stable() {
        let mut screen = Screen::new(30, 10);
        let lines = [
            StyledLine::plain("a long title with details"),
            StyledLine::plain("filter"),
            StyledLine::plain("item"),
        ];
        screen.render(&lines);
        screen.cursor(1, 4);
        screen.size = (8, 4);
        screen.parser.screen_mut().set_size(4, 8);
        screen.render(&lines);
        let expected = screen.contents();
        for _ in 0..20 {
            screen.render(&lines);
            assert_eq!(screen.contents(), expected);
        }
    }

    #[test]
    fn push_erases_the_live_region_before_committing_content() {
        let mut screen = Screen::new(20, 8);
        screen.push("history");
        screen.render(&[
            StyledLine::plain("old long status"),
            StyledLine::plain("old input"),
        ]);
        screen.cursor(1, 4);
        screen.push("new");
        screen.render(&[StyledLine::plain("prompt")]);
        assert_eq!(screen.contents(), "history\nnew\nprompt");
    }

    #[test]
    fn embedded_newlines_and_controls_cannot_escape_row_accounting() {
        let mut screen = Screen::new(10, 6);
        let lines = [StyledLine::plain("first\n\x1b[2Jsecond\r\nthird\t!")];
        screen.render(&lines);
        let expected = screen.contents();
        for _ in 0..10 {
            screen.render(&lines);
            assert_eq!(screen.contents(), expected);
        }
        assert!(expected.starts_with("first\nsecond\nthird"));
    }

    #[test]
    fn prose_wraps_at_word_boundaries_live_and_in_scrollback() {
        let mut screen = Screen::new(9, 6);
        screen.render(&[StyledLine::plain("alpha beta gamma")]);
        assert_eq!(screen.contents(), "alpha\nbeta\ngamma");
        screen.push("alpha beta gamma");
        screen.render(&[StyledLine::plain("input")]);
        assert_eq!(screen.contents(), "alpha\nbeta\ngamma\ninput");
    }

    #[test]
    fn overflow_is_clipped_in_physical_rows() {
        let mut screen = Screen::new(5, 3);
        let lines = [
            StyledLine::plain("aaaaabbbbbcccccddddd"),
            StyledLine::plain("last"),
        ];
        screen.render(&lines);
        assert_eq!(screen.region.rows, 3);
        assert_eq!(screen.contents(), "ccccc\nddddd\nlast");
        for _ in 0..10 {
            screen.render(&lines);
            assert_eq!(screen.contents(), "ccccc\nddddd\nlast");
        }
    }

    #[test]
    fn steady_repaint_only_rewrites_changed_rows() {
        let mut screen = Screen::new(20, 8);
        screen.render(&[
            StyledLine::plain("status a"),
            StyledLine::plain("> hi"),
        ]);
        let mut bytes = Vec::new();
        screen
            .region
            .render(
                &mut bytes,
                &[StyledLine::plain("status b"), StyledLine::plain("> hi")],
                screen.size,
            )
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("status b"));
        assert!(!text.contains("> hi"));
        assert!(!text.contains("\x1b[J"));
        screen.process(&bytes);
        assert_eq!(screen.contents(), "status b\n> hi");
    }

    #[test]
    fn frame_commits_and_repaints_together() {
        let mut screen = Screen::new(20, 8);
        screen.render(&[StyledLine::plain("old status")]);
        let mut bytes = Vec::new();
        screen
            .region
            .frame(
                &mut bytes,
                &[StyledLine::plain("tool result")],
                &[StyledLine::plain("new status"), StyledLine::plain("> ")],
                screen.size,
            )
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(text.matches("\x1b[J").count(), 1);
        screen.process(&bytes);
        assert_eq!(screen.contents(), "tool result\nnew status\n> ");
    }

    #[test]
    fn cursor_placement_is_absolute_within_the_region_and_clamped() {
        let mut screen = Screen::new(10, 5);
        screen.render(&[StyledLine::plain("a"), StyledLine::plain("b")]);
        screen.cursor(1, 4);
        screen.cursor(1, 4);
        assert_eq!(screen.parser.screen().cursor_position(), (1, 4));
        screen.cursor(100, 100);
        assert_eq!(screen.parser.screen().cursor_position(), (1, 9));
        screen.render(&[]);
        assert_eq!(screen.contents(), "");
        assert_eq!(screen.parser.screen().cursor_position(), (0, 0));
    }
}
