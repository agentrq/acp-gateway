//! The commands of a turn that the agent has not said are over, to name when
//! the turn is stopped and one may still be running.

use crate::json::Object;
use crate::log::shorten;

/// How many are named, and how much of each is shown.
const MAX_TOLD: usize = 5;
const MAX_SHOWN: usize = 300;

/// The commands that started and have not ended, oldest first.
#[derive(Debug, Default)]
pub struct Commands(Vec<(String, String)>);

impl Commands {
    /// Notes what a session update tells of a command's start or end.
    pub fn note(&mut self, update: &Object<'_>) {
        if !matches!(
            update.text("sessionUpdate").as_deref(),
            Some("tool_call" | "tool_call_update")
        ) {
            return;
        }
        let Some(call) = update.text("toolCallId") else {
            return;
        };
        match update.text("status").as_deref() {
            Some("completed" | "failed") => self.0.retain(|(id, _)| *id != call),
            Some("in_progress") => {
                let is_command = update.text("kind").as_deref() == Some("execute");
                let ran = update
                    .object("rawInput")
                    .and_then(|input| input.text("command"))
                    .filter(|_| is_command);
                let ran = ran.unwrap_or_default();
                // A command that reads or searches is shown as that, without the command itself.
                if ran.is_empty() && update.text("name").as_deref() != Some("exec_command") {
                    return;
                }
                let shown = update
                    .text("title")
                    .filter(|title| !title.is_empty())
                    .unwrap_or(ran);
                match self.0.iter_mut().find(|(id, _)| *id == call) {
                    _ if shown.is_empty() => {}
                    Some((_, old)) => *old = shown,
                    None => self.0.push((call, shown)),
                }
            }
            _ => {}
        }
    }

    /// What the person is told of the commands a turn with this `result` left
    /// running; nothing when it was not stopped or left none.
    pub fn left_note(&self, result: Option<&str>) -> Option<String> {
        let stop_reason = result.and_then(Object::parse)?.text("stopReason")?;
        if stop_reason != "cancelled" || self.0.is_empty() {
            return None;
        }
        // Only that no end was reported is known: one that ended just as the
        // turn did may be told of too.
        let what = if self.0.len() == 1 {
            "this command ended. It"
        } else {
            "these commands ended. They"
        };
        let shown: Vec<_> = self
            .0
            .iter()
            .take(MAX_TOLD)
            .map(|(_, command)| fenced(&shorten(command, MAX_SHOWN)))
            .collect();
        let more = match self.0.len() - shown.len() {
            0 => String::new(),
            more => format!("\n\nand {more} more"),
        };
        Some(format!(
            "\n\n⚠️ The turn was stopped, but the agent did not say that {what} may still be running on the machine:\n\n{}{more}",
            shown.join("\n\n")
        ))
    }
}

/// `text` as a block of code that nothing in it can end.
fn fenced(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    format!("{fence}\n{text}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const CANCELLED: Option<&str> = Some(r#"{"stopReason":"cancelled"}"#);

    /// Notes `base` with `changes` over it.
    fn note(commands: &mut Commands, base: &Value, changes: &Value) {
        let mut update = base.as_object().unwrap().clone();
        update.extend(changes.as_object().unwrap().clone());
        commands.note(&Object::parse(&Value::Object(update).to_string()).unwrap());
    }

    fn kept(commands: &Commands) -> String {
        commands
            .0
            .iter()
            .map(|(id, shown)| format!("{id}={shown}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn a_command_is_kept_from_its_start_to_its_end() {
        let mut commands = Commands::default();
        let start = json!({ "sessionUpdate": "tool_call", "kind": "execute", "status": "in_progress", "rawInput": { "command": "ls" } });
        for changes in [
            json!({ "toolCallId": "a", "title": "list" }),
            json!({ "toolCallId": "b" }),
            json!({ "toolCallId": 5 }),
            json!({ "toolCallId": "c", "rawInput": null }),
            json!({ "toolCallId": "d", "status": "pending" }),
            json!({ "toolCallId": "e", "sessionUpdate": "plan" }),
            json!({ "toolCallId": "b", "title": "again" }),
        ] {
            note(&mut commands, &start, &changes);
        }
        assert_eq!(kept(&commands), "a=list,b=again");
        note(
            &mut commands,
            &start,
            &json!({ "sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed" }),
        );
        assert_eq!(kept(&commands), "b=again");
        note(
            &mut commands,
            &start,
            &json!({ "toolCallId": "b", "status": "failed" }),
        );
        assert_eq!(kept(&commands), "");
    }

    #[test]
    fn a_command_shown_as_a_search_is_kept_and_a_real_search_is_not() {
        let mut commands = Commands::default();
        let search = json!({ "sessionUpdate": "tool_call", "kind": "search", "status": "in_progress", "title": "Search", "rawInput": { "command": "rg" } });
        note(
            &mut commands,
            &search,
            &json!({ "toolCallId": "a", "name": "exec_command" }),
        );
        note(&mut commands, &search, &json!({ "toolCallId": "b" }));
        note(
            &mut commands,
            &search,
            &json!({ "toolCallId": "c", "name": "exec_command", "title": null }),
        );
        assert_eq!(kept(&commands), "a=Search");
    }

    #[test]
    fn only_a_stopped_turn_with_a_command_is_told_of() {
        let one = Commands(vec![("a".into(), "ls".into())]);
        assert_eq!(Commands::default().left_note(CANCELLED), None);
        for result in [
            None,
            Some(r#"{"stopReason":"end_turn"}"#),
            Some("{}"),
            Some("1"),
        ] {
            assert_eq!(one.left_note(result), None);
        }
        assert!(one.left_note(CANCELLED).unwrap().ends_with(
            "that this command ended. It may still be running on the machine:\n\n```\nls\n```"
        ));
    }

    #[test]
    fn a_few_are_shown_shortened_in_blocks_they_cannot_end() {
        let long = "y".repeat(400);
        let all = ["echo ```x```", &long, "3", "4", "5", "6", "7"];
        let commands = Commands(
            all.iter()
                .map(|c| ((*c).to_owned(), (*c).to_owned()))
                .collect(),
        );
        let note = commands.left_note(CANCELLED).unwrap();
        assert!(note.contains("these commands ended. They may still be running"));
        assert!(note.contains("````\necho ```x```\n````"));
        assert!(note.contains(&format!("{}…\n", "y".repeat(300))));
        assert!(note.ends_with("```\n5\n```\n\nand 2 more"));
    }
}
