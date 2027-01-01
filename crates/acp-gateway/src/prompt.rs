//! Asking whoever is at the terminal. Questions go to stderr: stdout is for
//! what a command prints.

use std::io::{IsTerminal as _, Write as _};

/// Whether someone is at the terminal to answer.
pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Whether a question can be asked while the gateway goes on with its work. The
/// system suspends one that runs in the background when it touches the terminal.
pub fn can_ask() -> bool {
    is_interactive() && in_foreground()
}

#[cfg(unix)]
fn in_foreground() -> bool {
    // A terminal that does not know of jobs suspends nobody.
    rustix::termios::tcgetpgrp(std::io::stdin())
        .map_or(true, |group| group == rustix::process::getpgrp())
}

#[cfg(not(unix))]
fn in_foreground() -> bool {
    true
}

/// Shows `question` and waits for a line. Nothing comes back when the person
/// gave up. The question is over when this is dropped, and a second one waits
/// until the first is answered. What was typed before counts for nothing.
pub async fn ask(question: &str) -> Option<String> {
    let mut lines = lines::LINES.lock().await;
    // The terminal has to be ready first: what is typed into a terminal that
    // still takes lines is cut where its line is full.
    let ready = lines.ready()?;
    show(question.as_bytes());
    let mut asked = Asked { answered: false };
    let answer = lines.next(&ready).await;
    asked.answered = true;
    answer
}

/// Makes sure that nothing here reads the terminal, for a program that will.
/// The terminal is put back as it was once the result is dropped: a program
/// that is ended while it reads keys leaves it that way.
pub async fn hand_over() -> Option<impl Drop> {
    lines::LINES.lock().await.hand_over().await
}

fn show(bytes: &[u8]) {
    let mut stderr = std::io::stderr();
    let _gone = stderr.write_all(bytes).and_then(|()| stderr.flush());
}

/// Ends the line of a question nobody answered.
struct Asked {
    answered: bool,
}

impl Drop for Asked {
    fn drop(&mut self) {
        if !self.answered {
            show(b"\n");
        }
    }
}

/// Reads keys itself: a terminal hands over lines of 1,024 bytes at most on a
/// Mac, and the address of a sign-in can be longer.
#[cfg(unix)]
mod lines {
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::termios::{
        LocalModes, OptionalActions, QueueSelector, SpecialCodeIndex, Termios, tcflush, tcgetattr,
        tcsetattr,
    };
    use tokio::sync::Mutex;

    /// How often a key is looked for. It is soon enough to type by.
    const TICK: Duration = Duration::from_millis(20);

    pub(super) static LINES: Mutex<Lines> = Mutex::const_new(Lines);

    pub(super) struct Lines;

    impl Lines {
        /// A question that is over reads no more.
        #[allow(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            clippy::unused_self
        )] // As on Windows.
        pub(super) async fn hand_over(&mut self) -> Option<Keys> {
            let _gone = tcflush(std::io::stdin(), QueueSelector::IFlush);
            tcgetattr(std::io::stdin()).ok().map(Keys)
        }

        /// Has the terminal hand over keys for as long as this is kept.
        #[expect(clippy::unused_self, reason = "only one question may do it")]
        pub(super) fn ready(&mut self) -> Option<Keys> {
            Keys::start()
        }

        pub(super) async fn next(&mut self, _keys: &Keys) -> Option<String> {
            let mut line = Line::default();
            let mut read = [0; 1024];
            loop {
                // Another program may have the terminal take lines again, where
                // reading waits for one, and everything else with it.
                if !typed() {
                    tokio::time::sleep(TICK).await;
                    continue;
                }
                match rustix::io::read(std::io::stdin(), &mut read) {
                    Ok(0) | Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {
                        tokio::time::sleep(TICK).await;
                    }
                    Ok(length) => {
                        for &byte in &read[..length] {
                            match line.press(byte) {
                                Pressed::More(echo) => super::show(&echo),
                                Pressed::Over(answer) => {
                                    super::show(b"\n");
                                    return answer;
                                }
                            }
                        }
                    }
                    Err(_) => return None,
                }
            }
        }
    }

    /// Whether there is something to read, if only that the terminal is gone.
    fn typed() -> bool {
        let stdin = std::io::stdin();
        let mut waits = [PollFd::new(&stdin, PollFlags::IN)];
        poll(&mut waits, Some(&Timespec::default())) != Ok(0)
    }

    /// How the terminal was before it handed over every key as it is pressed,
    /// and is again once this is dropped.
    pub(super) struct Keys(Termios);

    impl Keys {
        fn start() -> Option<Self> {
            let usual = tcgetattr(std::io::stdin()).ok()?;
            let mut keys = usual.clone();
            keys.local_modes
                .remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG);
            // A read comes back at once, with nothing when no key was pressed.
            keys.special_codes[SpecialCodeIndex::VMIN] = 0;
            keys.special_codes[SpecialCodeIndex::VTIME] = 0;
            tcsetattr(std::io::stdin(), OptionalActions::Flush, &keys).ok()?;
            Some(Self(usual))
        }
    }

    impl Drop for Keys {
        fn drop(&mut self) {
            let _gone = tcsetattr(std::io::stdin(), OptionalActions::Now, &self.0);
        }
    }

    /// What a key did.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Pressed {
        /// The line goes on, and this is to be shown.
        More(Vec<u8>),
        /// The line is over. Without an answer the person gave up.
        Over(Option<String>),
    }

    /// The line as typed so far.
    #[derive(Default)]
    pub(super) struct Line {
        typed: Vec<u8>,
        /// In the middle of what a key such as an arrow sends.
        escape: Option<u8>,
    }

    impl Line {
        pub(super) fn press(&mut self, key: u8) -> Pressed {
            let nothing = Pressed::More(Vec::new());
            if let Some(before) = self.escape {
                let more = (before == 0x1b && matches!(key, b'[' | b'O'))
                    || (before != 0x1b && !(0x40..=0x7e).contains(&key));
                self.escape = more.then_some(key);
                return nothing;
            }
            match key {
                b'\r' | b'\n' => {
                    Pressed::Over(Some(String::from_utf8_lossy(&self.typed).into_owned()))
                }
                // Control-C, and Control-D on an empty line.
                0x03 => Pressed::Over(None),
                0x04 if self.typed.is_empty() => Pressed::Over(None),
                0x7f | 0x08 => self.erase(1),
                // Control-U
                0x15 => self.erase(usize::MAX),
                0x1b => {
                    self.escape = Some(key);
                    nothing
                }
                0..0x20 => nothing,
                _ => {
                    self.typed.push(key);
                    Pressed::More(vec![key])
                }
            }
        }

        /// Takes back as many characters, or as many as there are.
        fn erase(&mut self, characters: usize) -> Pressed {
            let mut shown = Vec::new();
            for _ in 0..characters {
                let Some(start) = self.typed.iter().rposition(|byte| byte & 0xc0 != 0x80) else {
                    break;
                };
                self.typed.truncate(start);
                shown.extend(b"\x08 \x08");
            }
            Pressed::More(shown)
        }
    }
}

/// Reads whole lines. Reading one cannot be stopped, so a line that came too
/// late for its question answers the next.
#[cfg(not(unix))]
mod lines {
    use std::sync::LazyLock;

    use tokio::sync::Mutex;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    pub(super) static LINES: LazyLock<Mutex<Lines>> = LazyLock::new(|| {
        let (read, ready) = unbounded_channel();
        Mutex::new(Lines {
            reading: false,
            read,
            ready,
        })
    });

    /// Each program has settings of its own for a console, so there is nothing
    /// to put back.
    pub(super) enum Keys {}

    impl Drop for Keys {
        fn drop(&mut self) {}
    }

    pub(super) struct Lines {
        reading: bool,
        read: UnboundedSender<Option<String>>,
        ready: UnboundedReceiver<Option<String>>,
    }

    impl Lines {
        #[expect(clippy::unused_self, reason = "as where keys are read")]
        pub(super) fn ready(&mut self) -> Option<()> {
            Some(())
        }

        /// A question nobody answered is still being read. Only a line ends that.
        pub(super) async fn hand_over(&mut self) -> Option<Keys> {
            if self.reading {
                super::show(b"[auth] Press Enter to go on: ");
                self.next(&()).await;
            }
            None
        }

        pub(super) async fn next(&mut self, (): &()) -> Option<String> {
            if !self.reading {
                self.reading = true;
                let read = self.read.clone();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let length = std::io::stdin().read_line(&mut line).unwrap_or(0);
                    let _gone = read.send((length > 0).then_some(line));
                });
            }
            let line = self.ready.recv().await.flatten();
            self.reading = false;
            line
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::lines::{Line, Pressed};

    /// What is shown as `keys` are pressed, and the answer.
    fn typed(keys: &[u8]) -> (String, Option<String>) {
        let mut line = Line::default();
        let mut shown = Vec::new();
        for &key in keys {
            match line.press(key) {
                Pressed::More(more) => shown.extend(more),
                Pressed::Over(answer) => {
                    return (String::from_utf8_lossy(&shown).into_owned(), answer);
                }
            }
        }
        panic!("the line is not over");
    }

    #[test]
    fn a_line_can_be_typed_and_mended() {
        let back = "\x08 \x08";
        for (keys, shown, answer) in [
            ("ab\r", "ab".to_owned(), "ab"),
            ("\n", String::new(), ""),
            (
                "aé\x7fb\x08\x08\x08c\n",
                format!("aé{back}b{back}{back}c"),
                "c",
            ),
            ("ab\x15c\n", format!("ab{back}{back}c"), "c"),
            // Arrows and other keys that have no letter.
            ("a\x1b[D\x1bOA\x1b[1;5C\x1bxb\t\x04\n", "ab".into(), "ab"),
        ] {
            assert_eq!(
                typed(keys.as_bytes()),
                (shown, Some(answer.into())),
                "{keys:?}"
            );
        }
        assert_eq!(typed(b"ab\x03"), ("ab".into(), None));
        assert_eq!(typed(b"\x04"), (String::new(), None));
        let long = "x".repeat(9000);
        assert_eq!(typed(format!("{long}\n").as_bytes()).1, Some(long));
    }
}
