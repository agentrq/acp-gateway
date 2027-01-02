//! A running turn handed from one AgentRQ connection to the next.

use super::*;

fn caught_up() -> Value {
    json!({ "jsonrpc": "2.0", "method": "agentrq/caughtUp" })
}

fn ends(id: impl Into<Value>, reason: &str) -> Value {
    answer(id, json!({ "stopReason": reason }))
}

fn cancel(session: &str) -> Value {
    notification("session/cancel", json!({ "sessionId": session }))
}

/// What closes the turn: its open request, and the turn itself.
fn closed() -> [Value; 2] {
    [
        answer(7, json!({ "outcome": { "outcome": "cancelled" } })),
        cancel("S1"),
    ]
}

fn no_turn(connection: &str) -> [Value; 1] {
    [json!({ "agentrqBridge": "turn", "connectionId": connection })]
}

fn long() -> Value {
    text(&"x".repeat(9 * 1024 * 1024))
}

impl Bench {
    /// Connected, with S1 open, which has a mode and an option.
    fn started(protocol: &str, info: &Value) -> Self {
        let mut bench = Self::new();
        bench.welcomes_with("A", protocol, json!({}));
        bench.says(&request(1, "initialize", json!({})));
        bench.says(&request(2, "session/new", json!({ "mcpServers": [] })));
        let modes = json!({ "currentModeId": "ask", "availableModes": [] });
        bench.agent([
            answer(1, json!({ "protocolVersion": 1, "agentInfo": info })),
            answer(
                2,
                json!({ "sessionId": "S1", "modes": modes, "configOptions": ["o1"] }),
            ),
            update(
                "S1",
                "available_commands_update",
                json!({ "availableCommands": ["old"] }),
            ),
            update(
                "S1",
                "available_commands_update",
                json!({ "availableCommands": ["compact"] }),
            ),
        ]);
        bench
    }

    /// Started, and prompted with a turn AgentRQ named.
    fn prompted_by(protocol: &str) -> Self {
        let mut bench = Self::started(protocol, &json!(null));
        bench.says(&prompt(3, "100.0"));
        bench.told.clear();
        bench
    }

    pub(super) fn prompted() -> Self {
        Self::prompted_by(NEW)
    }

    /// The connection is lost, and the next one is not the same.
    fn moves(&mut self, id: &str) {
        self.moves_to(id, NEW);
    }

    fn moves_to(&mut self, id: &str, protocol: &str) {
        self.closes(1012, "");
        self.wait(1.0);
        self.welcomes_with(id, protocol, json!({}));
    }

    /// AgentRQ takes what it is offered, or does not.
    fn answers(&mut self, accepted: bool) {
        self.says(&json!({ "agentrqBridge": "turn", "accepted": accepted }));
    }

    fn acknowledges(&mut self, received: usize) {
        self.says(&json!({ "agentrqBridge": "ack", "received": received }));
    }

    fn offer(&self) -> Value {
        let offers = self.controls("turn");
        assert_eq!(offers.len(), 1, "{offers:?}");
        offers[0].clone()
    }

    /// The ACP messages after the first, which says what commands there are.
    fn replayed(&self) -> Vec<Value> {
        self.acp().split_off(1)
    }
}

#[test]
fn there_is_none_on_the_first_connection() {
    let bench = Bench::started(NEW, &json!(null));
    assert_eq!(bench.sent[0], json!({ "agentrqBridge": "turn" }));
    let bench = Bench::started(OLD, &json!(null));
    assert!(
        bench.controls("turn").is_empty(),
        "an older server does not ask"
    );
}

#[test]
fn the_agent_never_sees_its_name() {
    let mut bench = Bench::started(NEW, &json!(null));
    let mut traced = prompt(3, "100.0");
    traced["params"]["_meta"]["trace"] = json!("x");
    bench.says(&traced);
    bench.says(&prompt(4, "101.0"));
    let [.., first, second] = &bench.told[..] else {
        panic!("{:?}", bench.told)
    };
    assert_eq!(first["params"]["_meta"], json!({ "trace": "x" }));
    assert_eq!(second["params"].get("_meta"), None);
}

#[test]
fn it_is_told_from_its_start_and_goes_on() {
    let mut bench = Bench::prompted();
    let used = update("S1", "usage_update", json!({ "used": 5 }));
    bench.agent([text("one "), asks(7), used.clone(), text("two "), asks(8)]);
    let verdict = |id: u32| {
        answer(
            id,
            json!({ "outcome": { "outcome": "selected", "optionId": "ok" } }),
        )
    };
    bench.says(&verdict(7));
    bench.moves("B");
    let session = json!({ "modes": { "currentModeId": "ask", "availableModes": [] }, "configOptions": ["o1"] });
    let offer = json!({ "agentrqBridge": "turn", "connectionId": "A", "taskId": "T1", "sessionId": "S1", "turn": "100.0", "session": session });
    assert_eq!(bench.sent, [offer]);
    bench.agent([text("three ")]);
    assert!(
        bench.acp().is_empty(),
        "not a word until AgentRQ has answered"
    );
    bench.answers(true);
    bench.agent([text("four ")]);
    let commands = update(
        "S1",
        "available_commands_update",
        json!({ "availableCommands": ["compact"] }),
    );
    let told = [
        commands,
        used,
        text("one "),
        text("two "),
        asks(8),
        text("three "),
        caught_up(),
        text("four "),
    ];
    assert_eq!(bench.acp(), told);

    bench.says(&verdict(8));
    bench.agent([ends(3, "end_turn")]);
    assert_eq!(bench.acp().last().unwrap(), &ends(0, "end_turn"));
    assert_eq!(
        bench.told,
        [verdict(7), verdict(8)],
        "the agent notices nothing"
    );
    assert!(!bench.did.contains(&"kill".to_owned()));
}

#[test]
fn it_survives_moves_within_seconds() {
    let mut bench = Bench::prompted();
    bench.agent([text("one ")]);
    bench.moves("B");
    bench.agent([text("two ")]);
    bench.moves("C");
    assert_eq!(bench.offer()["connectionId"], "B");
    bench.answers(true);
    bench.agent([text("three ")]);
    bench.moves("D");
    assert_eq!(bench.offer()["connectionId"], "C");
    bench.answers(true);
    bench.agent([ends(3, "end_turn")]);
    let told = [
        text("one "),
        text("two "),
        text("three "),
        caught_up(),
        ends(0, "end_turn"),
    ];
    assert_eq!(bench.replayed(), told);
    assert_eq!(bench.told, [] as [serde_json::Value; 0]);
}

#[test]
fn it_is_offered_again_to_a_connection_that_may_not_have_heard() {
    let mut bench = Bench::prompted();
    bench.agent([text("one ")]);
    bench.moves("B");
    bench.resumes("B", 0);
    assert_eq!(bench.offer()["connectionId"], "A");
    bench.answers(true);
    let told = bench.sent.len();
    bench.answers(true);
    bench.answers(false);
    assert_eq!(bench.sent.len(), told, "one answer counts");
    bench.resumes("B", 0);
    assert_eq!(bench.controls("turn"), [] as [serde_json::Value; 0]);
}

#[test]
fn an_answer_that_came_meanwhile_follows_the_turn() {
    let mut bench = Bench::prompted();
    bench.agent([text("one ")]);
    bench.moves("B");
    bench.agent([text("two "), ends(3, "end_turn")]);
    bench.answers(true);
    let told = [text("one "), text("two "), caught_up(), ends(0, "end_turn")];
    assert_eq!(bench.replayed(), told);
    // AgentRQ may lose that too, and is offered the finished turn again.
    bench.agent([text("afterwards")]);
    bench.moves("C");
    bench.answers(true);
    assert_eq!(bench.replayed(), told);
}

#[test]
fn what_follows_the_answer_waits_as_well() {
    let mut bench = Bench::prompted();
    bench.moves("B");
    let taken_back = notification("$/cancel_request", json!({ "requestId": 8 }));
    bench.agent([
        text("one "),
        ends(3, "end_turn"),
        text("late"),
        asks(7),
        asks(8),
        taken_back,
    ]);
    assert_eq!(bench.acp(), [] as [serde_json::Value; 0]);
    bench.moves("C");
    assert_eq!(bench.told, [] as [serde_json::Value; 0]);
    bench.answers(true);
    let told = [
        text("one "),
        caught_up(),
        ends(0, "end_turn"),
        text("late"),
        asks(7),
    ];
    assert_eq!(bench.replayed(), told);
}

#[test]
fn a_long_one_is_told_no_faster_than_agentrq_takes_it() {
    let mut bench = Bench::prompted();
    let lines: Vec<_> = (0..3000).map(|n| text(&n.to_string())).collect();
    bench.agent(lines.clone());
    bench.moves("B");
    bench.answers(true);
    bench.agent([text("live")]);
    assert_eq!(bench.acp().len(), 512);
    bench.acknowledges(300);
    let mut got = bench.acp();
    assert_eq!(got.len(), 812);
    got.truncate(700);
    bench.resumes("B", 700);
    got.extend(bench.acp());
    while got.len() < 3003 {
        let before = bench.acp().len();
        bench.acknowledges(got.len());
        let more = bench.acp().split_off(before);
        assert_ne!(more, [] as [serde_json::Value; 0]);
        got.extend(more);
    }
    let all: Vec<_> = lines
        .into_iter()
        .chain([caught_up(), text("live")])
        .collect();
    assert_eq!(got[1..], all);
}

#[test]
fn the_rest_of_a_replay_goes_with_its_connection() {
    let mut bench = Bench::prompted();
    let lines: Vec<_> = (0..600).map(|n| text(&n.to_string())).collect();
    bench.agent(lines.clone());
    bench.moves("B");
    bench.answers(true);
    bench.moves("C");
    bench.acknowledges(0);
    assert_eq!(bench.acp(), [] as [serde_json::Value; 0]);
    bench.answers(true);
    bench.acknowledges(512);
    let all: Vec<_> = lines.into_iter().chain([caught_up()]).collect();
    assert_eq!(bench.replayed(), all);
}

#[test]
fn a_question_about_the_prompt_is_part_of_it() {
    let mut bench = Bench::prompted();
    let about = |id: u32, params| request(id, "elicitation/create", params);
    bench.agent([about(7, json!({ "requestId": 3 })), about(8, json!({}))]);
    bench.moves("B");
    assert_eq!(bench.told, [answer(8, json!({ "action": "cancel" }))]);
    bench.answers(true);
    assert_eq!(
        bench.replayed(),
        [about(7, json!({ "requestId": 0 })), caught_up()]
    );
}

#[test]
fn a_request_the_agent_took_back_is_left_out() {
    let mut bench = Bench::prompted();
    bench.agent([asks(7)]);
    bench.moves("B");
    let takes_back = |id: u32| notification("$/cancel_request", json!({ "requestId": id }));
    bench.agent([takes_back(7)]);
    bench.answers(true);
    assert_eq!(bench.replayed(), [caught_up()]);
    // One with the prompt's own number is still the agent's.
    bench.agent([asks(3), takes_back(3)]);
    assert_eq!(bench.acp().last().unwrap(), &takes_back(3));
}

#[test]
fn a_stop_reaches_the_agent() {
    let mut bench = Bench::prompted();
    bench.moves("B");
    bench.says(&cancel("S1"));
    assert_eq!(bench.told, [cancel("S1")]);
    bench.answers(true);
    bench.says(&notification("$/cancel_request", json!({ "requestId": 0 })));
    assert_eq!(bench.told[1]["params"], json!({ "requestId": 3 }));
}

#[test]
fn it_is_kept_apart_from_the_new_connections_requests() {
    let mut bench = Bench::prompted();
    bench.moves("B");
    bench.says(&request(1, "initialize", json!({})));
    assert_eq!(bench.acp()[0]["id"], 1);
    bench.answers(true);
    bench.says(&request(
        3,
        "session/set_mode",
        json!({ "sessionId": "S1", "modeId": "code" }),
    ));
    assert_eq!(bench.told.last().unwrap()["id"], "1:3");
    bench.agent([answer("1:3", json!({}))]);
    assert_eq!(bench.acp().last().unwrap(), &answer(3, json!({})));
    for (id, about, known) in [(9, 3, 0), (10, 99, 99)] {
        bench.agent([request(
            id,
            "elicitation/create",
            json!({ "requestId": about }),
        )]);
        assert_eq!(bench.acp().last().unwrap()["params"]["requestId"], known);
    }
    bench.moves("C");
    assert_eq!(bench.offer()["session"]["modes"]["currentModeId"], "code");
    bench.answers(true);
    let [.., last, _] = &bench.acp()[..] else {
        panic!("{:?}", bench.acp())
    };
    assert_eq!(
        (&last["id"], &last["params"]["requestId"]),
        (&json!(9), &json!(0))
    );
}

#[test]
fn the_session_is_described_as_it_was_last_changed() {
    let mut bench = Bench::prompted();
    let option = |id: u32| {
        request(
            id,
            "session/set_config_option",
            json!({ "sessionId": "S1", "configId": "m" }),
        )
    };
    bench.says(&option(4));
    bench.says(&request(
        5,
        "session/set_mode",
        json!({ "sessionId": "S1", "modeId": "no" }),
    ));
    bench.agent([
        answer(4, json!({ "configOptions": ["o2"] })),
        failure(5, json!({ "code": 1, "message": "no" })),
        update("S1", "session_info_update", json!({})),
        update(
            "S1",
            "current_mode_update",
            json!({ "currentModeId": "plan" }),
        ),
    ]);
    bench.moves("B");
    let session = json!({ "modes": { "currentModeId": "plan", "availableModes": [] }, "configOptions": ["o2"] });
    assert_eq!(bench.offer()["session"], session);
    bench.says(&option(6));
    bench.agent([answer("1:6", json!(null))]);
    // Changed since the offer: AgentRQ is told with the turn.
    let change = update(
        "S1",
        "config_option_update",
        json!({ "configOptions": ["o3"] }),
    );
    bench.agent([change.clone()]);
    bench.answers(true);
    assert!(bench.acp().contains(&change));
    assert_eq!(bench.acp().last().unwrap(), &caught_up());
    bench.moves("C");
    assert_eq!(bench.offer()["session"]["configOptions"], json!(["o3"]));
}

#[test]
fn a_session_without_modes_gets_one() {
    let mut bench = Bench::started(NEW, &json!(null));
    bench.says(&request(3, "session/load", json!({ "sessionId": "S2" })));
    bench.agent([answer(3, json!({}))]);
    bench.says(&prompt_in("S2", 4, Some("1.0")));
    bench.agent([update(
        "S2",
        "current_mode_update",
        json!({ "currentModeId": "x" }),
    )]);
    bench.moves("B");
    assert_eq!(
        bench.offer()["session"],
        json!({ "modes": { "currentModeId": "x" } })
    );
}

#[test]
fn the_session_goes_by_the_name_agentrq_last_gave_it() {
    let mut bench = Bench::prompted();
    bench.agent([ends(3, "end_turn")]);
    bench.moves_to("B", OLD);
    bench.says(&prompt_in("S2", 9, Some("200.0")));
    bench.agent([text("one ")]);
    bench.moves("C");
    let offer = bench.offer();
    assert_eq!(
        (&offer["sessionId"], &offer["turn"]),
        (&json!("S2"), &json!("200.0"))
    );
    bench.answers(true);
    assert_eq!(bench.replayed(), [text_in("S2", "one "), caught_up()]);
    bench.says(&cancel("S2"));
    assert_eq!(bench.told.last().unwrap(), &cancel("S1"));
}

#[test]
fn other_sessions_are_left_out_and_closed() {
    let mut bench = Bench::prompted();
    bench.says(&cancel("S9"));
    bench.agent([asks_in("S9", 7), text_in("S9", "aside")]);
    bench.take_told();
    bench.moves("B");
    assert_eq!(bench.told, [closed()[0].clone(), cancel("S9")]);
    bench.answers(true);
    assert_eq!(bench.replayed(), [caught_up()]);
}

#[test]
fn a_session_that_was_not_seen_opening_is_not_described() {
    let mut bench = Bench::started(NEW, &json!(null));
    bench.says(&prompt_in("S7", 3, Some("100.0")));
    bench.agent([asks_in("S7", 7)]);
    bench.says(&request(
        4,
        "session/set_mode",
        json!({ "sessionId": "S7", "modeId": "x" }),
    ));
    bench.agent([answer(4, json!({}))]);
    bench.moves("B");
    assert_eq!(bench.offer().get("session"), None);
    bench.answers(true);
    assert_eq!(bench.acp(), [asks_in("S7", 7), caught_up()]);
}

#[test]
fn a_refused_one_is_cancelled() {
    let mut bench = Bench::prompted();
    bench.agent([asks(7)]);
    bench.moves("B");
    assert_eq!(bench.told, [] as [serde_json::Value; 0]);
    bench.answers(false);
    bench.agent([ends(3, "cancelled")]);
    assert_eq!(bench.told, closed());
    assert_eq!(bench.acp(), [] as [serde_json::Value; 0]);
    assert!(bench.said.contains("did not take the running turn over"));
    bench.moves("C");
    assert_eq!(bench.controls("turn"), no_turn("B"));
}

#[test]
fn a_refused_one_is_cancelled_by_the_agents_name_for_it() {
    let mut bench = Bench::prompted();
    bench.agent([ends(3, "end_turn")]);
    bench.moves_to("B", OLD);
    bench.says(&prompt_in("S2", 9, Some("200.0")));
    bench.moves("C");
    bench.answers(false);
    assert_eq!(bench.told.last().unwrap(), &cancel("S1"));
    bench.agent([text("late")]);
    assert_eq!(bench.acp(), [text("late")]);
}

#[test]
fn a_name_goes_with_the_connection_that_gave_it() {
    let mut bench = Bench::prompted_by(OLD);
    bench.agent([ends(3, "end_turn")]);
    bench.moves_to("B", OLD);
    bench.says(&prompt_in("S2", 9, None));
    bench.agent([text("on B")]);
    assert_eq!(bench.acp(), [text_in("S2", "on B")]);
    bench.moves_to("C", OLD);
    bench.agent([text("on C")]);
    assert_eq!(bench.acp(), [text("on C")]);
}

#[test]
fn one_that_cannot_be_taken_over_is_cancelled_at_once() {
    let mut bench = Bench::prompted();
    bench.agent([asks(7)]);
    bench.moves_to("B", OLD);
    assert_eq!(bench.told, closed());
    assert_eq!(bench.controls("turn"), [] as [serde_json::Value; 0]);

    let mut bench = Bench::started(OLD, &json!(null));
    bench.says(&prompt_in("S1", 3, None));
    bench.agent([asks(7)]);
    bench.take_told();
    bench.moves("B");
    assert_eq!(bench.told, closed(), "an older server gave it no name");
    assert_eq!(bench.controls("turn"), no_turn("A"));

    let mut bench = Bench::prompted();
    bench.agent([long(), long(), text("more")]);
    bench.moves("B");
    assert_eq!(bench.told, [cancel("S1")], "it said more than is kept");
    assert_eq!(bench.controls("turn"), no_turn("A"));
}

#[test]
fn one_that_outgrows_what_is_kept_on_offer_starts_again() {
    let mut bench = Bench::prompted();
    bench.agent([long()]);
    bench.moves("B");
    bench.agent([asks(7), long()]);
    bench.answers(true);
    assert!(bench.sent.is_empty(), "a connection of its own");
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    bench.welcomes("C");
    assert_eq!(bench.told, closed());
    assert_eq!(bench.sent, no_turn("B"));
    assert!(bench.said.contains("said more than is kept to hand over"));
}

/// B's answer to the offer is lost with its socket.
fn resumed_without_an_answer(lines: impl IntoIterator<Item = Value>) -> Bench {
    let mut bench = Bench::prompted();
    bench.agent(lines);
    bench.moves("B");
    bench.resumes("B", 0);
    bench.take_told();
    bench
}

#[test]
fn the_next_prompt_ends_an_offer_that_was_not_answered() {
    let mut bench = resumed_without_an_answer([asks(7)]);
    bench.says(&prompt(9, "200.0"));
    bench.answers(true);
    assert_eq!(bench.told[..2], closed());
    assert_eq!(bench.told[2]["id"], "1:9");
    bench.agent([ends(3, "cancelled"), text("new"), ends("1:9", "end_turn")]);
    assert_eq!(bench.acp(), [text("new"), ends(9, "end_turn")]);

    let mut bench = resumed_without_an_answer([ends(3, "end_turn")]);
    bench.says(&prompt_in("S1", 9, None));
    bench.answers(false);
    assert_eq!(bench.told.len(), 1, "one that is over is not cancelled");
}

#[test]
fn a_session_that_opens_ends_it_too() {
    let mut bench = resumed_without_an_answer([]);
    bench.says(&request(9, "session/resume", json!({ "sessionId": "S1" })));
    bench.answers(false);
    let methods: Vec<_> = bench.told.iter().map(|told| &told["method"]).collect();
    assert_eq!(methods, ["session/cancel", "session/resume"]);

    let mut bench = Bench::prompted_by(OLD);
    bench.agent([ends(3, "end_turn")]);
    bench.moves("B");
    bench.says(&prompt_in("S2", 9, Some("200.0")));
    bench.moves("C");
    bench.resumes("C", 0);
    bench.take_told();
    bench.says(&request(9, "session/resume", json!({ "sessionId": "S2" })));
    let sessions: Vec<_> = bench
        .told
        .iter()
        .map(|told| &told["params"]["sessionId"])
        .collect();
    assert_eq!(sessions, ["S1", "S2"], "its name is AgentRQ's own again");
}

#[test]
fn only_its_own_requests_are_closed_with_it() {
    let mut bench = Bench::prompted();
    bench.moves("B");
    bench.agent([asks(7), text(&"x".repeat(17 * 1024 * 1024))]);
    bench.answers(false);
    assert_eq!(bench.told, closed(), "even past what is kept of it");

    let mut bench = Bench::prompted();
    bench.agent([asks(7)]);
    bench.moves("B");
    let login = request(
        8,
        "elicitation/create",
        json!({ "requestId": 99, "mode": "url" }),
    );
    bench.agent([login.clone()]);
    assert_eq!(bench.acp(), [login]);
    bench.answers(false);
    assert_eq!(bench.told, closed());
}

#[test]
fn a_replay_agentrq_does_not_take_is_given_up() {
    let lines = || (0..600).map(|n| text(&n.to_string()));
    let mut bench = Bench::prompted();
    bench.agent(lines());
    bench.moves("B");
    bench.answers(true);
    bench.closes(1006, "");
    bench.agent([long(), long(), long(), long(), text("more")]);
    assert!(bench.said.contains("Too much waits behind the turn"));
    bench.wait(1.0);
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));

    let mut bench = Bench::prompted();
    bench.agent(lines());
    bench.moves("B");
    bench.answers(true);
    bench.agent([long(), long(), long(), long()]);
    assert!(bench.sent.is_empty(), "a new connection was made at once");
    bench.welcomes("C");
    assert_eq!(bench.controls("turn"), no_turn("B"));
}

#[test]
fn it_ends_with_its_agent_and_with_its_session() {
    let mut bench = Bench::prompted();
    bench.says(&json!({ "agentrqBridge": "restart" }));
    bench.welcomes("B");
    assert_eq!(bench.controls("turn"), no_turn("A"));

    let mut bench = Bench::prompted();
    bench.agent([ends(3, "end_turn")]);
    bench.says(&request(4, "session/close", json!({ "sessionId": "S1" })));
    bench.agent([answer(4, json!({}))]);
    bench.moves("B");
    bench.answers(false);
    assert_eq!(bench.acp(), [] as [serde_json::Value; 0]);
}

mod commands_left_running {
    use super::*;

    fn codex() -> Value {
        json!({ "name": "@agentclientprotocol/codex-acp" })
    }

    fn prompted(info: &Value) -> Bench {
        let mut bench = Bench::started(NEW, info);
        bench.says(&prompt(3, "100.0"));
        bench.sent.clear();
        bench
    }

    fn runs_in(session: &str, id: &str, title: &str) -> Value {
        let input = json!({ "command": format!("/bin/bash -lc '{title}'") });
        update(
            session,
            "tool_call",
            json!({ "toolCallId": id, "kind": "execute", "title": title, "status": "in_progress", "rawInput": input }),
        )
    }

    fn texts(bench: &Bench) -> Vec<String> {
        let acp = bench.acp();
        let texts = acp
            .iter()
            .filter_map(|line| line.pointer("/params/update/content/text")?.as_str());
        texts.map(str::to_owned).collect()
    }

    #[test]
    fn are_named_before_the_turn_ends() {
        let mut bench = prompted(&codex());
        let over = update(
            "S1",
            "tool_call_update",
            json!({ "toolCallId": "b", "status": "completed" }),
        );
        bench.agent([
            runs_in("S1", "a", "sleep 60"),
            runs_in("S1", "b", "make"),
            over,
            runs_in("S9", "c", "other"),
            ends(3, "cancelled"),
        ]);
        let texts = texts(&bench);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].ends_with("may still be running on the machine:\n\n```\nsleep 60\n```"));
        assert_eq!(bench.acp().last().unwrap(), &ends(3, "cancelled"));
    }

    #[test]
    fn are_known_by_the_permission_they_asked_for() {
        let mut bench = prompted(&codex());
        let search = json!({ "toolCallId": "a", "kind": "search", "title": "Search", "status": "in_progress" });
        let ask = |session: &str, id: u32, call: &str| {
            let call = json!({ "toolCallId": call, "title": format!("Search for {call}"), "rawInput": { "command": "rg" }, "kind": "execute", "status": "pending" });
            request(
                id,
                "session/request_permission",
                json!({ "sessionId": session, "toolCall": call }),
            )
        };
        let nothing = request(
            9,
            "session/request_permission",
            json!({ "sessionId": "S1" }),
        );
        bench.agent([
            update("S1", "tool_call", search),
            ask("S1", 7, "a"),
            ask("S9", 8, "c"),
            nothing,
            ends(3, "cancelled"),
        ]);
        let texts = texts(&bench);
        assert!(
            texts.len() == 1 && texts[0].contains("Search for a") && !texts[0].contains("for c")
        );
    }

    #[test]
    fn are_not_guessed_at() {
        for (info, reason) in [
            (codex(), "end_turn"),
            (json!(null), "cancelled"),
            (json!({ "name": "other" }), "cancelled"),
        ] {
            let mut bench = prompted(&info);
            bench.agent([runs_in("S1", "a", "sleep 60"), ends(3, reason)]);
            assert_eq!(texts(&bench), [] as [std::string::String; 0]);
        }
    }

    #[test]
    fn are_named_once_to_the_connection_that_took_the_turn() {
        let mut bench = prompted(&codex());
        bench.agent([runs_in("S1", "a", "sleep 60")]);
        bench.moves("B");
        bench.agent([ends(3, "cancelled")]);
        assert_eq!(texts(&bench), [] as [std::string::String; 0]);
        bench.answers(true);
        assert_eq!(texts(&bench).len(), 1);
        assert_eq!(bench.acp().last().unwrap(), &ends(0, "cancelled"));
    }
}
