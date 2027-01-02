//! What an agent said of itself when it was greeted, for a person to read. No
//! registry lists any of it.

use serde_json::Value;

use crate::agent::text;
use crate::auth;

/// Whether an agent says it can do something: with `{}` for most things.
pub fn can(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

fn section(title: &str, rows: &[(&str, &Value)]) -> String {
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    rows.iter()
        .fold(title.to_owned(), |section, (label, value)| {
            let answer = if can(value) { "yes" } else { "no" };
            format!("{section}\n  {label:<width$}  {answer}")
        })
}

/// Its name for itself, or `launched` when it has none, with its title and version.
fn heading(info: &Value, launched: &str) -> String {
    let [name, title, version] =
        ["name", "title", "version"].map(|field| text(&info[field]).trim().to_owned());
    if name.is_empty() {
        return launched.to_owned();
    }
    let mut heading = name.clone();
    if !title.is_empty() && title != name {
        heading = format!("{heading} — {title}");
    }
    if !version.is_empty() {
        heading = format!("{heading} {version}");
    }
    heading
}

/// All of it. `launched` is how the agent was started.
pub fn describe(said: &Value, launched: &str) -> String {
    let can = &said["agentCapabilities"];
    let sessions = &can["sessionCapabilities"];
    let prompt = &can["promptCapabilities"];
    let mcp = &can["mcpCapabilities"];
    [
        format!(
            "{}\nACP protocol version {}",
            heading(&said["agentInfo"], launched),
            text(&said["protocolVersion"])
        ),
        section(
            "SESSIONS",
            &[
                ("session/load", &can["loadSession"]),
                ("session/list", &sessions["list"]),
                ("session/resume", &sessions["resume"]),
                ("session/close", &sessions["close"]),
                ("session/delete", &sessions["delete"]),
                ("session/fork", &sessions["fork"]),
            ],
        ),
        section(
            "PROMPT CONTENT",
            &[
                ("image", &prompt["image"]),
                ("audio", &prompt["audio"]),
                ("embedded context", &prompt["embeddedContext"]),
            ],
        ),
        section(
            "MCP TRANSPORTS",
            &[
                ("http", &mcp["http"]),
                ("sse", &mcp["sse"]),
                ("acp", &mcp["acp"]),
            ],
        ),
        section("AUTHENTICATION", &[("logout", &can["auth"]["logout"])]),
        format!("  Login methods:\n{}", auth::describe(&auth::methods(said))),
    ]
    .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_agent_is_called_what_it_calls_itself() {
        for (info, name) in [
            (Value::Null, "./run me"),
            (json!({ "name": " ", "version": "1" }), "./run me"),
            (json!({ "name": " a ", "title": "a" }), "a"),
            (json!({ "name": "a", "version": "1" }), "a 1"),
            (
                json!({ "name": "a", "title": "A", "version": "1" }),
                "a — A 1",
            ),
        ] {
            assert_eq!(heading(&info, "./run me"), name);
        }
    }
}
