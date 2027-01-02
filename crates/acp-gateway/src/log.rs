//! How much the gateway says on the terminal.
//!
//! By default it says what it is asked to do and anything that went wrong.
//! Everything else is its working, and is only said under `--verbose`.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

static VERBOSE: AtomicBool = AtomicBool::new(false);

/// How much of an incoming task its one-line summary shows, in characters.
const TASK_PREVIEW: usize = 200;

/// Turns `--verbose` on or off.
pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

/// Whether `--verbose` is on.
pub fn is_verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

/// Says a line on stderr. A terminal that is gone is no reason to stop.
pub fn say(line: &str) {
    let _gone = writeln!(std::io::stderr(), "{line}");
}

/// Prints a command's output on stdout.
pub fn print(text: &str) {
    let _gone = writeln!(std::io::stdout(), "{text}");
}

/// Says a line on stderr, but only under `--verbose`.
pub fn debug(line: impl FnOnce() -> String) {
    if is_verbose() {
        say(&line());
    }
}

/// Bytes as text, two digits each.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _never = write!(hex, "{byte:02x}");
    }
    hex
}

/// The start of `text`, with an ellipsis when that is not all of it.
pub fn shorten(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text` on one line, every run of spaces and line breaks as one space.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tag(task: Option<&str>) -> String {
    task.map_or_else(|| "task".to_owned(), |id| format!("task {id}"))
}

/// The one-line summary of a task AgentRQ hands over.
pub fn describe_ask(text: &str, task: Option<&str>) -> String {
    format!("[{}] {}", tag(task), shorten(&one_line(text), TASK_PREVIEW))
}

/// The line that says how a turn ended.
pub fn describe_finish(task: Option<&str>, stop_reason: &str) -> String {
    format!("[{}] Finished: {stop_reason}", tag(task))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_speaks_only_under_verbose() {
        let mut asked = 0;
        for on in [false, true, false] {
            set_verbose(on);
            debug(|| {
                asked += 1;
                "working".into()
            });
        }
        assert_eq!(asked, 1);
        print("printed");
    }

    #[test]
    fn a_task_is_summed_up_on_one_line() {
        assert_eq!(
            describe_ask("Fix the bug", Some("t1")),
            "[task t1] Fix the bug"
        );
        assert_eq!(describe_ask("  a\n\n b\t c ", None), "[task] a b c");
        assert_eq!(
            describe_ask(&"é".repeat(201), None),
            format!("[task] {}…", "é".repeat(200))
        );
        assert_eq!(
            describe_ask(&"é".repeat(200), None),
            format!("[task] {}", "é".repeat(200))
        );
        assert_eq!(
            describe_finish(Some("t1"), "end_turn"),
            "[task t1] Finished: end_turn"
        );
        assert_eq!(
            describe_finish(None, "cancelled"),
            "[task] Finished: cancelled"
        );
    }
}
