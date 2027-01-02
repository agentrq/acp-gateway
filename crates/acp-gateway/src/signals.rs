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

/// The npm package's script, if it started this and runs beside it. An agent may
/// start another gateway, which finds the same variable but has another parent.
#[cfg(unix)]
static SCRIPT: std::sync::LazyLock<Option<rustix::process::Pid>> = std::sync::LazyLock::new(|| {
    let script = std::env::var("ACP_GATEWAY_SCRIPT").ok()?;
    rustix::process::getppid().filter(|parent| script == parent.as_raw_nonzero().to_string())
});

/// Has to be called first of all: the script may be gone when the signals are
/// listened to.
pub(crate) fn know_the_script() {
    #[cfg(unix)]
    let _known = *SCRIPT;
}

#[cfg(unix)]
pub(crate) struct Signals {
    signals: Vec<(&'static str, tokio::signal::unix::Signal)>,
    /// The npm package's script, if it runs beside the gateway.
    script: Option<rustix::process::Pid>,
}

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
        Self {
            signals: kinds.into_iter().filter_map(listen).collect(),
            script: *SCRIPT,
        }
    }

    /// Waits until the script is gone, which was ended without a chance to say so.
    async fn script_is_gone(script: Option<rustix::process::Pid>) {
        if script.is_none() {
            std::future::pending::<()>().await;
        }
        while rustix::process::getppid() == script {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    pub(crate) async fn next(&mut self) -> &'static str {
        let script = self.script;
        let signal = std::future::poll_fn(|context| {
            for (name, signal) in &mut self.signals {
                if let std::task::Poll::Ready(Some(())) = signal.poll_recv(context) {
                    return std::task::Poll::Ready(*name);
                }
            }
            std::task::Poll::Pending
        });
        tokio::select! {
            name = signal => name,
            () = Self::script_is_gone(script) => "SIGTERM",
        }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_gateway_ends_with_the_script_that_started_it() {
        let mut signals = Signals::new();
        // Whoever started the tests is no such script.
        assert_eq!(signals.script, None);
        signals.script = Some(rustix::process::getpid());
        assert_eq!(signals.next().await, "SIGTERM");
        signals.script = rustix::process::getppid();
        let soon = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(soon, signals.next()).await.is_err());
    }
}
