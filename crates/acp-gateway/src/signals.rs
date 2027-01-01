//! The signals that tell the gateway to end.

use std::process::ExitCode;

/// How the gateway exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// With this code.
    Code(u8),
    /// By the signal of this name. A shell script goes on after a command that
    /// only exits with a code of its own.
    Signal(&'static str),
}

impl Exit {
    /// Exits, or returns the code to exit with.
    pub fn now(self) -> ExitCode {
        let signal: u8 = match self {
            Self::Code(code) => return code.into(),
            Self::Signal("SIGHUP") => 1,
            Self::Signal("SIGINT") => 2,
            Self::Signal(_) => 15,
        };
        #[cfg(unix)]
        let _never = signal_hook::low_level::emulate_default_handler(signal.into());
        (128 + signal).into()
    }
}

#[cfg(unix)]
pub(crate) struct Signals(Vec<(&'static str, tokio::signal::unix::Signal)>);

#[cfg(unix)]
impl Signals {
    pub(crate) fn new() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        let kinds = [
            ("SIGINT", SignalKind::interrupt()),
            ("SIGTERM", SignalKind::terminate()),
            ("SIGHUP", SignalKind::hangup()),
        ];
        // One that cannot be listened to ends the gateway the usual way.
        let listen = |(name, kind)| Some((name, signal(kind).ok()?));
        Self(kinds.into_iter().filter_map(listen).collect())
    }

    pub(crate) async fn next(&mut self) -> &'static str {
        std::future::poll_fn(|context| {
            for (name, signal) in &mut self.0 {
                if let std::task::Poll::Ready(Some(())) = signal.poll_recv(context) {
                    return std::task::Poll::Ready(*name);
                }
            }
            std::task::Poll::Pending
        })
        .await
    }
}

#[cfg(windows)]
pub(crate) struct Signals {
    interrupt: Option<tokio::signal::windows::CtrlC>,
    close: Option<tokio::signal::windows::CtrlClose>,
}

#[cfg(windows)]
impl Signals {
    pub(crate) fn new() -> Self {
        Self {
            interrupt: tokio::signal::windows::ctrl_c().ok(),
            close: tokio::signal::windows::ctrl_close().ok(),
        }
    }

    /// By the names Node gives them.
    pub(crate) async fn next(&mut self) -> &'static str {
        std::future::poll_fn(|context| {
            use std::task::Poll;
            if let Some(signal) = &mut self.interrupt
                && let Poll::Ready(Some(())) = signal.poll_recv(context)
            {
                return Poll::Ready("SIGINT");
            }
            if let Some(signal) = &mut self.close
                && let Poll::Ready(Some(())) = signal.poll_recv(context)
            {
                return Poll::Ready("SIGHUP");
            }
            Poll::Pending
        })
        .await
    }
}
