//! How an agent's stdout becomes the lines it meant.

/// The longest line either side may send.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// A complete line, or that one was dropped.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// A line, without its end.
    Text(String),
    /// A line longer than the limit was dropped.
    Oversize,
}

/// Turns what is read into complete lines: the agent speaks newline-delimited
/// JSON. A line that outgrows the limit before its end arrives is dropped
/// whole, rather than held in memory for ever.
pub struct LineSplitter {
    max: usize,
    rest: Vec<u8>,
    skipping: bool,
}

impl LineSplitter {
    /// A splitter for lines of at most `max` bytes.
    pub fn new(max: usize) -> Self {
        Self {
            max,
            rest: Vec::new(),
            skipping: false,
        }
    }

    /// Takes what was read, and hands each line over as it becomes complete.
    pub fn push(&mut self, chunk: &[u8], mut line: impl FnMut(Line)) {
        let mut pieces = chunk.split(|&byte| byte == b'\n');
        // What follows the last line end has no end yet.
        let unfinished = pieces.next_back().unwrap_or_default();
        for piece in pieces {
            if std::mem::take(&mut self.skipping) {
                continue;
            }
            self.rest.extend_from_slice(piece);
            let bytes = std::mem::take(&mut self.rest);
            let bytes = bytes.strip_suffix(b"\r").unwrap_or(&bytes);
            if bytes.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(bytes).into_owned();
            line(if text.len() > self.max {
                Line::Oversize
            } else {
                Line::Text(text)
            });
        }
        if self.skipping {
            return;
        }
        self.rest.extend_from_slice(unfinished);
        if self.rest.len() > self.max {
            self.rest = Vec::new();
            self.skipping = true;
            line(Line::Oversize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of each chunk in turn, a dropped one as `!`.
    fn split(max: usize, chunks: &[&str]) -> Vec<Vec<String>> {
        let mut splitter = LineSplitter::new(max);
        let each = |chunk: &&str| {
            let mut lines = Vec::new();
            splitter.push(chunk.as_bytes(), |line| {
                lines.push(match line {
                    Line::Text(text) => text,
                    Line::Oversize => "!".into(),
                });
            });
            lines
        };
        chunks.iter().map(each).collect()
    }

    #[test]
    fn lines_are_put_together_from_chunks() {
        assert_eq!(
            split(99, &["a\nb", "c\n", "", "d"]),
            [vec!["a"], vec!["bc"], vec![], vec![]]
        );
        assert_eq!(
            split(99, &["x\r\n\n\r\n\n", "y\r", "\n"]),
            [vec!["x"], vec![], vec!["y"]]
        );
    }

    #[test]
    fn a_line_past_the_limit_is_dropped_once_and_alone() {
        assert_eq!(
            split(4, &["ok\nabcdef", "ghi", "jkl\nnext\n", "more\n"]),
            [vec!["ok", "!"], vec![], vec!["next"], vec!["more"]]
        );
        assert_eq!(
            split(4, &["ok\ntoolong\nend\n", "文档\nok2\n"]),
            [vec!["ok", "!", "end"], vec!["!", "ok2"]]
        );
        assert_eq!(split(4, &["1234\n"]), [["1234"]]);
    }

    #[test]
    fn characters_survive_being_cut_and_broken_ones_are_replaced() {
        let mut lines = Vec::new();
        let mut splitter = LineSplitter::new(99);
        for chunk in [&b"\xe6\x96"[..], b"\x87\n\xff\n"] {
            splitter.push(chunk, |line| lines.push(line));
        }
        assert_eq!(
            lines,
            [Line::Text("文".into()), Line::Text("\u{fffd}".into())]
        );
    }
}
