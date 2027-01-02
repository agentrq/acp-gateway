//! The few messages the bridge and AgentRQ exchange about the connection
//! itself, between the ACP messages that only pass through.

use serde_json::{Map, Value, json};

use crate::json;

/// The newest first: a server picks the first one offered that it knows. The
/// two carry the same frames; a server of the first can take a running turn
/// over from another connection.
pub const SUBPROTOCOLS: [&str; 2] = [TAKEOVER_SUBPROTOCOL, "agentrq.bridge.1"];
/// Spoken by a server that can take a running turn over.
pub const TAKEOVER_SUBPROTOCOL: &str = "agentrq.bridge.2";

const PREFIX: &str = r#"{"agentrqBridge":"#;
const KIND: &str = "agentrqBridge";

/// What an `exit` report carries of the agent's stderr: its last lines, within a size.
const STDERR_TAIL_LINES: usize = 40;
const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Whether a frame is the bridge's own, by its first bytes alone.
pub fn is_control(frame: &str) -> bool {
    frame.starts_with(PREFIX)
}

/// Writes a control frame: its kind first, then the members of `rest`.
pub fn encode(kind: &str, rest: Value) -> String {
    let mut frame = Map::from_iter([(KIND.to_owned(), json!(kind))]);
    if let Value::Object(rest) = rest {
        frame.extend(rest);
    }
    Value::Object(frame).to_string()
}

/// A control frame from AgentRQ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    /// What it is about: `welcome`, `ack`, `turn`, `restart` or `error`.
    pub kind: String,
    members: Map<String, Value>,
}

impl Control {
    /// Reads a control frame, or nothing when it is broken.
    pub fn read(frame: &str) -> Option<Self> {
        let members: Map<String, Value> = json::read(frame)?;
        let kind = members.get(KIND)?.as_str()?.to_owned();
        Some(Self { kind, members })
    }

    /// A member that is a string.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.members.get(name)?.as_str()
    }

    /// A member that is a count.
    pub fn count(&self, name: &str) -> Option<u64> {
        self.members.get(name)?.as_u64()
    }

    /// Whether a member is `true`.
    pub fn is(&self, name: &str) -> bool {
        self.members.get(name) == Some(&Value::Bool(true))
    }
}

/// The last of the agent's stderr, as far as an `exit` report takes it.
pub fn stderr_tail<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut bytes = 0;
    let fits = |line: &&str| {
        bytes += line.len();
        bytes <= STDERR_TAIL_BYTES
    };
    let mut kept: Vec<_> = lines
        .rev()
        .take(STDERR_TAIL_LINES)
        .take_while(fits)
        .collect();
    kept.reverse();
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_frame_is_known_by_its_start() {
        assert!(is_control(&encode("ack", json!({ "received": 1 }))));
        assert!(!is_control(
            r#"{"jsonrpc":"2.0","params":{"agentrqBridge":1}}"#
        ));
    }

    #[test]
    fn the_kind_is_written_first() {
        assert_eq!(
            encode("ack", json!({ "received": 3 })),
            r#"{"agentrqBridge":"ack","received":3}"#
        );
        assert_eq!(encode("bye", Value::Null), r#"{"agentrqBridge":"bye"}"#);
    }

    #[test]
    fn what_agentrq_says_is_read_leniently() {
        let welcome = Control::read(r#"{"agentrqBridge":"welcome","connectionId":"c","resumed":true,"received":2,"new":{}}"#).unwrap();
        assert_eq!(
            (
                &*welcome.kind,
                welcome.text("connectionId"),
                welcome.count("received")
            ),
            ("welcome", Some("c"), Some(2))
        );
        assert!(welcome.is("resumed") && !welcome.is("accepted") && !welcome.is("new"));
        assert_eq!(
            (
                welcome.text("received"),
                welcome.count("connectionId"),
                welcome.text("gone")
            ),
            (None, None, None)
        );
        for broken in [r#"{"agentrqBridge":1}"#, "{}", "null", "{not json"] {
            assert_eq!(Control::read(broken), None);
        }
    }

    #[test]
    fn the_end_of_stderr_is_what_counts() {
        let tail = |lines: &[String]| stderr_tail(lines.iter().map(String::as_str)).join(",");
        let many: Vec<_> = (0..50).map(|n| n.to_string()).collect();
        assert_eq!(tail(&many), many[10..].join(","));
        let long = ["a".repeat(5000), "b".repeat(5000), "c".into()];
        assert_eq!(tail(&long), format!("{},c", long[1]));
        assert_eq!(tail(&["x".repeat(9000)]), "");
        assert_eq!(tail(&["x".repeat(8192), String::new()]).len(), 8193);
        assert_eq!(tail(&[]), "");
    }
}
