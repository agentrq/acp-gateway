//! A running agent process, as the events it causes.

use std::collections::VecDeque;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use crate::bridge::Event;
use crate::launch::{Launch, Owned};
use crate::lines::{Line, LineSplitter, MAX_LINE_BYTES};

/// How long what an agent said last may take to arrive once it is gone. A
/// process it started may hold its streams open for ever.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// How long an agent may take to go once it was asked to.
pub(crate) const PARTING: Duration = Duration::from_secs(2);
const READ_AT_ONCE: usize = 64 * 1024;

/// An agent process and its streams.
pub(crate) struct Process {
    child: Owned,
    stdin: UnboundedSender<Utf8Bytes>,
    stdout: Reader<ChildStdout>,
    stderr: Reader<ChildStderr>,
    lines: LineSplitter,
    ready: VecDeque<Event>,
    /// How it ended, and until when its last words are waited for.
    ended: Option<(ExitStatus, Instant)>,
}

/// A stream that is read until it ends.
struct Reader<S> {
    stream: Option<S>,
    buffer: Vec<u8>,
}

impl<S: AsyncRead + Unpin> Reader<S> {
    fn new(stream: Option<S>) -> Self {
        Self {
            stream,
            buffer: vec![0; READ_AT_ONCE],
        }
    }

    /// What comes next; waits for ever once the stream has ended.
    async fn read(&mut self) -> &[u8] {
        let Some(stream) = &mut self.stream else {
            return std::future::pending().await;
        };
        let length = stream.read(&mut self.buffer).await.unwrap_or(0);
        if length == 0 {
            self.stream = None;
        }
        &self.buffer[..length]
    }

    /// Reads to the end, for nobody.
    async fn ignore(&mut self) {
        while self.stream.is_some() {
            self.read().await;
        }
    }
}

/// Waits for a program to exit, and returns what it said on `stream` until then.
pub(crate) async fn hear(
    stream: Option<impl AsyncRead + Unpin>,
    exit: impl Future<Output = std::io::Result<ExitStatus>>,
) -> (std::io::Result<ExitStatus>, Vec<u8>) {
    let mut said = Vec::new();
    let status = {
        let listen = async {
            if let Some(mut stream) = stream {
                let _length = stream.read_to_end(&mut said).await;
            }
        };
        tokio::pin!(listen, exit);
        tokio::select! {
            () = &mut listen => exit.await,
            status = &mut exit => {
                let _over = tokio::time::timeout(LAST_WORDS, listen).await;
                status
            }
        }
    };
    (status, said)
}

impl Process {
    pub(crate) fn start(launch: &Launch) -> std::io::Result<Self> {
        let mut child = launch.start()?;
        let (stdin, mut lines) = unbounded_channel::<Utf8Bytes>();
        if let Some(mut pipe) = child.stdin.take() {
            tokio::spawn(async move {
                while let Some(line) = lines.recv().await {
                    let written = match pipe.write_all(line.as_bytes()).await {
                        Ok(()) => pipe.write_all(b"\n").await,
                        failed => failed,
                    };
                    // The agent is dying: its exit is what matters.
                    if written.is_err() {
                        break;
                    }
                }
            });
        }
        Ok(Self {
            stdin,
            stdout: Reader::new(child.stdout.take()),
            stderr: Reader::new(child.stderr.take()),
            child: Owned::new(child),
            lines: LineSplitter::new(MAX_LINE_BYTES),
            ready: VecDeque::new(),
            ended: None,
        })
    }

    pub(crate) fn tell(&self, line: Utf8Bytes) {
        // Without a reader the agent is gone, which its exit will tell.
        let _gone = self.stdin.send(line);
    }

    /// Asks it to end. What it still says is read and dropped: writing to
    /// nobody could end it before it has tidied up. Done once it is gone.
    pub(crate) fn end(mut self) -> JoinHandle<()> {
        self.child.end();
        drop(self.stdin);
        tokio::spawn(async move {
            let unheard = async {
                tokio::join!(self.stdout.ignore(), self.stderr.ignore());
                std::future::pending::<()>().await;
            };
            tokio::select! {
                _gone = self.child.wait() => {}
                () = unheard => {}
            }
        })
    }

    /// What happens next. Its messages are left unread while `held`.
    /// Nothing is lost when this is dropped before it is done.
    pub(crate) async fn next(&mut self, held: bool) -> Event {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return event;
            }
            let over = self.stdout.stream.is_none() && self.stderr.stream.is_none();
            let (reads, until) = match self.ended {
                Some((status, _)) if over => return exited(status),
                Some((_, until)) => (true, until),
                None => (!held, Instant::now()),
            };
            tokio::select! {
                // The end comes first: a process the agent left behind may
                // never stop writing.
                biased;
                () = tokio::time::sleep_until(until), if self.ended.is_some() => {
                    self.stdout.stream = None;
                    self.stderr.stream = None;
                }
                status = self.child.wait(), if self.ended.is_none() => match status {
                    Ok(status) => self.ended = Some((status, Instant::now() + LAST_WORDS)),
                    Err(error) => return Event::NotStarted(error.to_string()),
                },
                bytes = self.stderr.read() => {
                    if !bytes.is_empty() {
                        return Event::Stderr(bytes.to_vec());
                    }
                }
                bytes = self.stdout.read(), if reads => {
                    let events = &mut self.ready;
                    self.lines.push(bytes, |line| events.push_back(match line {
                        Line::Text(text) => Event::Line(text),
                        Line::Oversize => Event::Oversize,
                    }));
                    if self.stdout.stream.is_none() {
                        events.push_back(Event::Silent);
                    }
                }
            }
        }
    }
}

fn exited(status: ExitStatus) -> Event {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal().map(signal_name)
    };
    #[cfg(not(unix))]
    let signal = None;
    Event::Exited(status.code(), signal)
}

/// A signal as Node names it, which is how AgentRQ knows them.
#[cfg(unix)]
pub(crate) fn signal_name(signal: i32) -> String {
    use rustix::process::Signal;
    let names = [
        (Signal::HUP, "SIGHUP"),
        (Signal::INT, "SIGINT"),
        (Signal::QUIT, "SIGQUIT"),
        (Signal::ILL, "SIGILL"),
        (Signal::TRAP, "SIGTRAP"),
        (Signal::ABORT, "SIGABRT"),
        (Signal::BUS, "SIGBUS"),
        (Signal::FPE, "SIGFPE"),
        (Signal::KILL, "SIGKILL"),
        (Signal::SEGV, "SIGSEGV"),
        (Signal::PIPE, "SIGPIPE"),
        (Signal::ALARM, "SIGALRM"),
        (Signal::TERM, "SIGTERM"),
    ];
    let known = names.iter().find(|(known, _)| known.as_raw() == signal);
    known.map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).into())
}
