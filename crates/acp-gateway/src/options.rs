//! The gateway's command line: everything before the `--` that introduces the
//! agent's command.

/// Minutes a tool call waits for someone to approve it, unless told otherwise.
const PERMISSION_TIMEOUT_MINUTES: u64 = 30;

/// What the gateway is asked to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Command {
    /// Bridge the agent to AgentRQ.
    #[default]
    Run,
    /// `--login`
    Login,
    /// `--logout`
    Logout,
    /// `--list-auth-methods`
    ListAuthMethods,
    /// `--list-agents`
    ListAgents,
    /// `--list-models`
    ListModels,
    /// `--agent-info`
    AgentInfo,
    /// `--mcp-login`
    McpLogin,
    /// `--mcp-logout`
    McpLogout,
    /// `--help`
    Help,
}

impl Command {
    /// Whether the command only deals with the agent itself: a `.mcp.json` that
    /// is missing or broken has nothing to do with which models it offers.
    pub fn needs_no_workspace(self) -> bool {
        matches!(
            self,
            Self::ListModels | Self::AgentInfo | Self::ListAuthMethods | Self::Login | Self::Logout
        )
    }
}

/// The command line, read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// What to do.
    pub command: Command,
    /// Minutes a tool call waits for a human. 0 waits for ever.
    pub permission_timeout_minutes: u64,
    /// The sign-in method, from `--auth-method` or `--login <id>`.
    pub auth_method: Option<String>,
    /// `--model`
    pub model: Option<String>,
    /// `--effort`
    pub effort: Option<String>,
    /// The mode each new session starts in, from `--mode`.
    pub mode: Option<String>,
    /// The registry's id of the agent, instead of a command after `--`.
    pub agent: Option<String>,
    /// Install a registry binary that has no checksum.
    pub allow_unverified_agent: bool,
    /// Print JSON, whose shape holds across releases, instead of a table.
    pub json: bool,
    /// Say everything.
    pub verbose: bool,
    /// A registry other than the published one.
    pub registry_url: Option<String>,
    /// An MCP config to read besides the one found near the working directory.
    pub mcp_json: Option<String>,
    /// The ACP endpoint, when `.mcp.json` does not say where it is.
    pub acp_url: Option<String>,
    /// The server `--mcp-login` or `--mcp-logout` is about.
    pub mcp_server: Option<String>,
    /// The agent's command and its arguments.
    pub agent_command: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            command: Command::Run,
            permission_timeout_minutes: PERMISSION_TIMEOUT_MINUTES,
            auth_method: None,
            model: None,
            effort: None,
            mode: None,
            agent: None,
            allow_unverified_agent: false,
            json: false,
            verbose: false,
            registry_url: None,
            mcp_json: None,
            acp_url: None,
            mcp_server: None,
            agent_command: Vec::new(),
        }
    }
}

impl Options {
    /// Reads the command line. `warn` is told of an option that lacks its
    /// value and is ignored; an error is one the gateway cannot run with.
    ///
    /// Without a `--` the gateway's own options are still recognised, and what
    /// is left over is the agent's command.
    pub fn parse(mut args: Vec<String>, mut warn: impl FnMut(&str)) -> Result<Self, String> {
        let command = args.iter().position(|arg| arg == "--").map(|at| {
            let command = args.split_off(at + 1);
            args.pop();
            command
        });
        let mut options = Self::default();
        let mut rest = Vec::new();
        let mut args = args.into_iter().peekable();
        while let Some(arg) = args.next() {
            // What follows is this option's value only when it is not an option itself.
            let mut value = || args.next_if(|next| !next.is_empty() && !next.starts_with('-'));
            let mut or_warn = |value: Option<String>, warning: &str| {
                if value.is_none() {
                    warn(warning);
                }
                value
            };
            match arg.as_str() {
                "--permission-timeout" => {
                    if let Some(minutes) = args.peek().and_then(|next| leading_number(next)) {
                        options.permission_timeout_minutes = minutes;
                        args.next();
                    }
                }
                "--auth-method" => options.auth_method = value().or(options.auth_method),
                "--model" => {
                    let warning = "[acp] Warning: --model provided without a valid model identifier; ignoring.";
                    options.model = or_warn(value(), warning).or(options.model);
                }
                "--effort" => {
                    let warning = "[acp] Warning: --effort provided without a level; ignoring.";
                    options.effort = or_warn(value(), warning).or(options.effort);
                }
                "--mode" => {
                    let warning = "[acp] Warning: --mode provided without a mode id; ignoring.";
                    options.mode = or_warn(value(), warning).or(options.mode);
                }
                "--login" => {
                    options.command = Command::Login;
                    options.auth_method = value().or(options.auth_method);
                }
                "--logout" => options.command = Command::Logout,
                "--mcp-login" | "--mcp-logout" => {
                    options.command = if arg == "--mcp-login" {
                        Command::McpLogin
                    } else {
                        Command::McpLogout
                    };
                    options.mcp_server = value().or(options.mcp_server);
                }
                "--list-auth-methods" => options.command = Command::ListAuthMethods,
                "--agent" => options.agent = value().or(options.agent),
                "--list-agents" => options.command = Command::ListAgents,
                "--list-models" => options.command = Command::ListModels,
                "--agent-info" => options.command = Command::AgentInfo,
                "--allow-unverified-agent" => options.allow_unverified_agent = true,
                "--json" => options.json = true,
                "--verbose" => options.verbose = true,
                "--registry-url" => options.registry_url = value().or(options.registry_url),
                "--mcp-json" => {
                    // Said out loud: the gateway would otherwise start with
                    // whatever config is near, which the option is there to avoid.
                    let warning =
                        "[acp-gateway] Warning: --mcp-json provided without a path; ignoring.";
                    options.mcp_json = or_warn(value(), warning).or(options.mcp_json);
                }
                // Version 1 is the only one there is. Scripts from when there
                // was a choice still name it.
                "--acp-version" if value().as_deref() == Some("1") => {}
                "--acp-version" => {
                    return Err(
                        "[acp-gateway] --acp-version must be 1, the only version supported".into(),
                    );
                }
                "--acp-url" => {
                    let warning =
                        "[acp-gateway] Warning: --acp-url provided without a URL; ignoring.";
                    options.acp_url = or_warn(value(), warning).or(options.acp_url);
                }
                "--help" | "-h" => options.command = Command::Help,
                _ => rest.push(arg),
            }
        }
        options.agent_command = command.unwrap_or(rest);
        Ok(options)
    }
}

/// The whole number `text` starts with, whatever follows it: `30`, `30m`.
fn leading_number(text: &str) -> Option<u64> {
    let text = text.trim_start();
    let text = text.strip_prefix('+').unwrap_or(text);
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .map_or(text, |end| &text[..end]);
    // Only digits are left, so a number that does not parse is one too large.
    (!digits.is_empty()).then(|| digits.parse().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &[&str]) -> (Options, Vec<String>) {
        let mut warnings = Vec::new();
        let args = line.iter().map(|arg| (*arg).to_owned()).collect();
        let options = Options::parse(args, |warning| warnings.push(warning.to_owned())).unwrap();
        (options, warnings)
    }

    #[expect(clippy::unnecessary_wraps, reason = "every option is one")]
    fn some(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[test]
    fn every_option_is_read() {
        let (options, warnings) = read(&[
            "--permission-timeout",
            "5",
            "--auth-method",
            "key",
            "--model",
            "m",
            "--effort",
            "high",
            "--mode",
            "plan",
            "--agent",
            "a",
            "--allow-unverified-agent",
            "--json",
            "--verbose",
            "--registry-url",
            "r",
            "--mcp-json",
            "f",
            "--acp-version",
            "1",
            "--acp-url",
            "u",
        ]);
        let expected = Options {
            permission_timeout_minutes: 5,
            auth_method: some("key"),
            model: some("m"),
            effort: some("high"),
            mode: some("plan"),
            agent: some("a"),
            allow_unverified_agent: true,
            json: true,
            verbose: true,
            registry_url: some("r"),
            mcp_json: some("f"),
            acp_url: some("u"),
            ..Options::default()
        };
        assert_eq!((options, warnings), (expected, vec![]));
    }

    #[test]
    fn every_command_is_read_and_the_last_one_counts() {
        for (flag, command, needs_no_workspace) in [
            ("--login", Command::Login, true),
            ("--logout", Command::Logout, true),
            ("--list-auth-methods", Command::ListAuthMethods, true),
            ("--list-models", Command::ListModels, true),
            ("--agent-info", Command::AgentInfo, true),
            ("--list-agents", Command::ListAgents, false),
            ("--mcp-login", Command::McpLogin, false),
            ("--mcp-logout", Command::McpLogout, false),
            ("-h", Command::Help, false),
            ("--help", Command::Help, false),
        ] {
            let read = read(&["--list-agents", flag]).0.command;
            assert_eq!(
                (read, read.needs_no_workspace()),
                (command, needs_no_workspace),
                "{flag}"
            );
        }
        assert!(!Command::Run.needs_no_workspace());
        assert_eq!(read(&["--login", "browser"]).0.auth_method, some("browser"));
        assert_eq!(
            read(&["--mcp-login", "linear"]).0.mcp_server,
            some("linear")
        );
        assert_eq!(
            read(&["--mcp-logout", "linear"]).0.mcp_server,
            some("linear")
        );
    }

    #[test]
    fn an_option_is_never_another_ones_value() {
        let (options, warnings) = read(&[
            "--model",
            "--effort",
            "--mode",
            "",
            "--mcp-json",
            "--acp-url",
            "--agent",
            "--login",
            "--json",
        ]);
        let expected = Options {
            command: Command::Login,
            json: true,
            agent_command: vec![String::new()],
            ..Options::default()
        };
        assert_eq!((options, warnings.len()), (expected, 5));
    }

    #[test]
    fn the_permission_timeout_is_a_number_of_minutes() {
        for (text, minutes) in [
            ("0", 0),
            ("45m", 45),
            (" +7", 7),
            ("99999999999999999999", u64::MAX),
        ] {
            assert_eq!(
                read(&["--permission-timeout", text])
                    .0
                    .permission_timeout_minutes,
                minutes,
                "{text}"
            );
        }
        for text in ["soon", "-5", ""] {
            let (options, _) = read(&["--permission-timeout", text]);
            assert_eq!(
                (options.permission_timeout_minutes, options.agent_command),
                (30, vec![text.to_owned()])
            );
        }
        assert_eq!(read(&["--permission-timeout"]).0, Options::default());
    }

    #[test]
    fn the_agent_command_comes_after_the_separator_or_is_what_is_left() {
        let (options, _) = read(&[
            "--verbose",
            "stray",
            "--",
            "gemini",
            "--acp",
            "--json",
            "--",
        ]);
        assert_eq!(options.agent_command, ["gemini", "--acp", "--json", "--"]);
        assert!(!options.json);
        assert_eq!(
            read(&["gemini", "--json", "--acp"]).0.agent_command,
            ["gemini", "--acp"]
        );
        assert_eq!(read(&["stray", "--"]).0.agent_command, [""; 0]);
    }

    #[test]
    fn another_protocol_version_is_refused() {
        for line in [
            &["--acp-version"][..],
            &["--acp-version", "2"],
            &["--acp-version", "--json"],
        ] {
            let args = line.iter().map(|arg| (*arg).to_owned()).collect();
            assert!(
                Options::parse(args, |_| {})
                    .unwrap_err()
                    .contains("must be 1")
            );
        }
    }
}
