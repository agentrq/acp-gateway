//! One line on the terminal that shows how far a download is.

use std::io::{IsTerminal as _, Write as _};
use std::time::{Duration, Instant};

/// How often it is drawn at most.
const EVERY: Duration = Duration::from_millis(100);
/// How wide the bar may be. Below the first there is none.
const BAR: std::ops::RangeInclusive<usize> = 8..=32;
/// How wide a terminal is that does not say.
const COLUMNS: usize = 80;

/// A download, as the terminal shows it. Where there is no terminal it shows
/// nothing: a file would get every drawing, one after the other.
#[derive(Debug)]
pub struct Progress {
    label: String,
    began: Instant,
    shown: bool,
    drawn: Option<Instant>,
    width: usize,
}

impl Progress {
    /// Begins to show a download as `label`.
    pub fn new(label: String) -> Self {
        Self {
            label,
            began: Instant::now(),
            shown: std::io::stderr().is_terminal(),
            drawn: None,
            width: 0,
        }
    }

    /// So much has come, of so much if that is known.
    pub fn update(&mut self, received: u64, total: Option<u64>) {
        if self.drawn.is_none_or(|drawn| drawn.elapsed() >= EVERY) {
            self.draw(received, total);
        }
    }

    /// All has come. The line stays as a record of it.
    pub fn finish(mut self, received: u64) {
        self.draw(received, Some(received));
        if self.shown {
            show("\n");
        }
        self.drawn = None;
    }

    fn draw(&mut self, received: u64, total: Option<u64>) {
        if !self.shown {
            return;
        }
        let columns = terminal_size::terminal_size_of(std::io::stderr());
        let columns = columns.map_or(COLUMNS, |(width, _)| usize::from(width.0));
        let line = line(&self.label, received, total, self.began.elapsed(), columns);
        // What is left of a longer line before it is written over.
        show(&format!("\r{line:<width$}", width = self.width));
        self.width = line.chars().count();
        self.drawn = Some(Instant::now());
    }
}

/// A download that failed takes its line with it: it would look nearly done.
impl Drop for Progress {
    fn drop(&mut self) {
        if self.drawn.is_some() {
            show(&format!("\r{:width$}\r", "", width = self.width));
        }
    }
}

fn show(text: &str) {
    let mut stderr = std::io::stderr();
    let _gone = stderr
        .write_all(text.as_bytes())
        .and_then(|()| stderr.flush());
}

/// A number of bytes as people read it.
#[expect(clippy::cast_precision_loss, reason = "one decimal is shown")]
fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut units = ["KB", "MB", "GB", "TB"].into_iter();
    let mut unit = "B";
    while value >= 1024.0
        && let Some(next) = units.next()
    {
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// How fast it comes; nothing before that can be told.
fn rate(bytes: u64, took: Duration) -> Option<String> {
    let per_second = u128::from(bytes) * 1000 / Some(took.as_millis()).filter(|ms| *ms > 0)?;
    let per_second = u64::try_from(per_second).unwrap_or(u64::MAX);
    (bytes > 0).then(|| format!("{}/s", size(per_second)))
}

/// The whole line, no wider than the terminal: one that wraps cannot be drawn
/// over. The numbers say more than the bar, and how far more than how fast.
fn line(label: &str, received: u64, total: Option<u64>, took: Duration, columns: usize) -> String {
    let columns = if columns == 0 { COLUMNS } else { columns };
    let rate = rate(received, took);
    let join = |parts: &[Option<&str>]| {
        let parts: Vec<&str> = parts.iter().copied().flatten().collect();
        parts.join(" ")
    };
    let Some(total) = total.filter(|total| *total > 0) else {
        let line = join(&[Some(label), Some(&size(received)), rate.as_deref()]);
        return line.chars().take(columns).collect();
    };
    let received = received.min(total);
    let percent = format!("{}%", u128::from(received) * 100 / u128::from(total));
    let counts = format!("{}/{}", size(received), size(total));
    let numbers = join(&[Some(&percent), Some(&counts), rate.as_deref()]);
    let taken = label.chars().count() + numbers.len() + 4;
    let room = columns.saturating_sub(taken).min(*BAR.end());
    let line = if room >= *BAR.start() {
        let part = u128::from(received) * 2 * room as u128 / u128::from(total);
        let filled = usize::try_from(part.div_ceil(2)).unwrap_or(room).min(room);
        let bar = "█".repeat(filled) + &"░".repeat(room - filled);
        format!("{label} [{bar}] {numbers}")
    } else if taken - 3 <= columns {
        join(&[Some(label), Some(&numbers)])
    } else {
        join(&[Some(label), Some(&percent), Some(&counts)])
    };
    line.chars().take(columns).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn sizes_are_for_people() {
        for (bytes, text) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1536, "1.5 KB"),
            (5 * MB, "5.0 MB"),
            (3 << 30, "3.0 GB"),
            (2048 << 40, "2048.0 TB"),
        ] {
            assert_eq!(size(bytes), text);
        }
        assert_eq!(rate(MB, SECOND * 2).as_deref(), Some("512.0 KB/s"));
        assert_eq!(rate(MB, Duration::ZERO), None);
        assert_eq!(rate(0, SECOND), None);
    }

    #[test]
    fn a_line_fits_the_terminal() {
        let half = |columns| line("x 1", MB, Some(2 * MB), SECOND, columns);
        assert_eq!(
            half(200),
            format!(
                "x 1 [{}{}] 50% 1.0 MB/2.0 MB 1.0 MB/s",
                "█".repeat(16),
                "░".repeat(16)
            )
        );
        assert_eq!(half(0).chars().count(), 65, "as wide as usual");
        assert_eq!(half(41), "x 1 [████░░░░] 50% 1.0 MB/2.0 MB 1.0 MB/s");
        assert_eq!(half(40), "x 1 50% 1.0 MB/2.0 MB 1.0 MB/s");
        assert_eq!(half(29), "x 1 50% 1.0 MB/2.0 MB");
        assert_eq!(half(9), "x 1 50% 1");
        assert_eq!(line("x", MB, None, SECOND, 80), "x 1.0 MB 1.0 MB/s");
        assert_eq!(line("x", MB, None, SECOND, 8), "x 1.0 MB");
        assert_eq!(line("x", 0, Some(0), SECOND, 80), "x 0 B");
        let nearly = line("x", 999, Some(1000), SECOND, 200);
        assert!(nearly.contains("] 99% "), "{nearly}");
        let over = line("x", 3 * MB, Some(2 * MB), SECOND, 200);
        assert!(over.contains("] 100% 2.0 MB/2.0 MB"), "{over}");
    }

    #[test]
    fn without_a_terminal_it_shows_nothing() {
        let mut progress = Progress::new("x".into());
        progress.shown = false;
        progress.update(1, None);
        assert!(progress.drawn.is_none());
        progress.finish(1);
    }
}
