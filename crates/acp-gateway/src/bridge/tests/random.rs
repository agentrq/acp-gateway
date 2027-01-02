//! Events in any order: an AgentRQ and an agent that do whatever they may do,
//! over connections that break at any moment. Whatever happens, nothing is
//! lost, nothing comes twice, and no turn is given up that AgentRQ still wants.

use std::collections::{HashMap, HashSet, VecDeque};

use super::*;

/// Numbers that are the same each time for the same seed, so that a failure
/// can be seen again.
struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 20) % sides as u64).unwrap()
    }

    fn one_in(&mut self, sides: usize) -> bool {
        self.roll(sides) == 0
    }
}

/// A turn, as the agent runs it.
struct Running {
    turn: usize,
    id: Value,
    session: String,
    /// The questions it waits for.
    asks: Vec<u64>,
    cancelled: bool,
}

/// What AgentRQ knows of a connection that can be resumed.
#[derive(Default)]
struct Connection {
    name: String,
    /// The ACP messages it sent, and how many it got.
    sent: Vec<Value>,
    received: usize,
    /// It knows whether there is a turn to take over.
    settled: bool,
    last_id: u64,
    opening: Option<Value>,
    session: Option<String>,
    /// The turn it has running, and by which id.
    prompt: Option<(Value, usize)>,
    /// How much it heard of that turn, and the questions it has to answer.
    heard: usize,
    asks: Vec<u64>,
}

struct World {
    bench: Bench,
    dice: Dice,
    protocol: &'static str,
    /// Whether the gateway waits for its connection to open, or has one.
    dialing: bool,
    up: bool,
    /// How much of `bench.sent` has arrived.
    arrived: usize,
    /// What is on its way to the gateway.
    coming: VecDeque<Value>,
    connections: usize,
    agentrq: Connection,
    /// A turn of the connection before that AgentRQ would like to take over.
    wanted: Option<usize>,
    /// The turns AgentRQ stopped or gave up, which may be cancelled.
    given_up: Vec<usize>,
    /// How often the agent said something in each turn, by the turn's number.
    said: Vec<usize>,
    ended: Vec<usize>,
    running: Vec<Running>,
    sessions: usize,
    /// The ids of the requests the agent got.
    ids: HashSet<String>,
    answers: HashMap<u64, usize>,
    /// How often each thing happened, to see that it does.
    seen: HashMap<&'static str, usize>,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut dice = Dice::new(seed);
        let protocol = if dice.one_in(5) { OLD } else { NEW };
        let mut world = Self {
            bench: Bench::new(),
            dice,
            protocol,
            dialing: false,
            up: false,
            arrived: 0,
            coming: VecDeque::new(),
            connections: 0,
            agentrq: Connection::default(),
            wanted: None,
            given_up: Vec::new(),
            said: Vec::new(),
            ended: Vec::new(),
            running: Vec::new(),
            sessions: 0,
            ids: HashSet::new(),
            answers: HashMap::new(),
            seen: HashMap::new(),
        };
        world.follow();
        world
    }

    fn note(&mut self, what: &'static str) {
        *self.seen.entry(what).or_default() += 1;
    }

    /// Does what the gateway asked for, until it asks for nothing more.
    fn follow(&mut self) {
        loop {
            let (did, told) = (std::mem::take(&mut self.bench.did), self.bench.take_told());
            if did.is_empty() && told.is_empty() {
                return;
            }
            for what in did {
                match &*what {
                    "ask" => self.bench.answers_http(426, ""),
                    "start" => {}
                    "connect" => {
                        self.dialing = true;
                        self.arrived = 0;
                    }
                    "close" => {
                        self.dialing = false;
                        self.hangs_up();
                    }
                    other => panic!("the gateway did this: {other}"),
                }
            }
            for message in told {
                self.agent_gets(&message);
            }
        }
    }

    fn hangs_up(&mut self) {
        self.up = false;
        self.coming.clear();
    }

    // The agent.

    fn agent_gets(&mut self, message: &Value) {
        let (id, params) = (message["id"].clone(), &message["params"]);
        let session = params["sessionId"].as_str().unwrap_or_default();
        if message.get("method").is_some() && !id.is_null() {
            assert!(self.ids.insert(id.to_string()), "{id} is used again");
        }
        match message["method"].as_str() {
            Some("initialize") => {
                self.note("initialized");
                assert_eq!(self.seen["initialized"], 1, "the agent is asked only once");
                self.bench
                    .agent([answer(id, json!({ "protocolVersion": 1 }))]);
            }
            Some("session/new") => {
                self.sessions += 1;
                let session = json!({ "sessionId": format!("S{}", self.sessions) });
                self.bench.agent([answer(id, session)]);
            }
            Some("session/prompt") => {
                assert!(params.get("_meta").is_none());
                let text = params["prompt"][0]["text"].as_str().unwrap();
                let turn: usize = text.rsplit(' ').next().unwrap().parse().unwrap();
                assert_eq!(self.said[turn], 0, "turn {turn} came twice");
                self.running.push(Running {
                    turn,
                    id,
                    session: session.to_owned(),
                    asks: Vec::new(),
                    cancelled: false,
                });
                self.agent_says(self.running.len() - 1, 1);
            }
            Some("session/cancel") => {
                for running in self.running.iter_mut().filter(|one| one.session == session) {
                    let turn = running.turn;
                    let wanted = self.wanted == Some(turn)
                        || matches!(&self.agentrq.prompt, Some((_, one)) if *one == turn);
                    assert!(
                        !wanted || self.given_up.contains(&turn),
                        "turn {turn} was cancelled, which AgentRQ wants"
                    );
                    running.cancelled = true;
                }
            }
            None => {
                let ask = id.as_u64().unwrap();
                *self.answers.entry(ask).or_default() += 1;
                assert_eq!(self.answers[&ask], 1, "question {ask} was answered again");
                for running in &mut self.running {
                    running.asks.retain(|waiting| *waiting != ask);
                }
            }
            Some(other) => panic!("the agent got {other}"),
        }
    }

    fn agent_says(&mut self, at: usize, times: usize) {
        for _ in 0..times {
            let running = &self.running[at];
            let said = &mut self.said[running.turn];
            let line = text_in(&running.session, &format!("{}.{said}", running.turn));
            *said += 1;
            self.bench.agent([line]);
        }
    }

    fn agent_asks(&mut self, at: usize) {
        let ask = 1000 + self.answers.len() as u64;
        self.answers.insert(ask, 0);
        self.running[at].asks.push(ask);
        let line = asks_in(&self.running[at].session, u32::try_from(ask).unwrap());
        self.bench.agent([line]);
    }

    fn agent_ends(&mut self, at: usize) {
        // An agent waits for what it asked.
        if !self.running[at].asks.is_empty() {
            return;
        }
        let running = self.running.remove(at);
        let reason = if running.cancelled {
            "cancelled"
        } else {
            "end_turn"
        };
        self.ended.push(running.turn);
        self.bench
            .agent([answer(running.id, json!({ "stopReason": reason }))]);
    }

    // AgentRQ.

    fn sends(&mut self, message: Value) {
        self.agentrq.sent.push(message.clone());
        self.coming.push_back(message);
    }

    fn asks_for(&mut self, method: &str, params: Value) -> Value {
        self.agentrq.last_id += 1;
        let id = json!(self.agentrq.last_id);
        self.sends(request(id.clone(), method, params));
        id
    }

    /// AgentRQ does what comes next for it.
    fn goes_on(&mut self) {
        if !self.agentrq.settled || self.agentrq.prompt.is_some() || self.agentrq.opening.is_some()
        {
            return;
        }
        let Some(session) = self.agentrq.session.clone() else {
            self.asks_for("initialize", json!({}));
            let opening = self.asks_for("session/new", json!({ "mcpServers": [] }));
            self.agentrq.opening = Some(opening);
            return;
        };
        let turn = self.said.len();
        self.said.push(0);
        let mut params = prompt_in(&session, 0, Some(&format!("{turn}.0")))["params"].take();
        params["prompt"][0]["text"] = json!(format!("[Task T1] turn {turn}"));
        let id = self.asks_for("session/prompt", params);
        self.agentrq.prompt = Some((id, turn));
        self.agentrq.heard = 0;
    }

    fn stops_the_turn(&mut self) {
        if let Some((_, turn)) = self.agentrq.prompt {
            self.given_up.push(turn);
            let session = json!({ "sessionId": self.agentrq.session });
            self.sends(notification("session/cancel", session));
        }
    }

    fn answers_a_question(&mut self) {
        if !self.agentrq.asks.is_empty() {
            let at = self.dice.roll(self.agentrq.asks.len());
            let ask = self.agentrq.asks.remove(at);
            let outcome = json!({ "outcome": { "outcome": "selected", "optionId": "ok" } });
            self.sends(answer(ask, outcome));
        }
    }

    fn acknowledges(&mut self) {
        let ack = json!({ "agentrqBridge": "ack", "received": self.agentrq.received });
        self.coming.push_back(ack);
    }

    /// The next message from the gateway arrives.
    fn arrives(&mut self) -> bool {
        let next = self.bench.sent.get(self.arrived).filter(|_| self.up);
        let Some(message) = next.cloned() else {
            return false;
        };
        self.arrived += 1;
        match message["agentrqBridge"].as_str() {
            Some("ack") => {
                let received = message["received"].as_u64().unwrap();
                assert!(received <= self.agentrq.sent.len() as u64);
            }
            Some("turn") => self.is_offered(&message),
            Some(other) => panic!("AgentRQ got {other}"),
            None => {
                self.agentrq.received += 1;
                self.hears(&message);
            }
        }
        true
    }

    fn is_offered(&mut self, offer: &Value) {
        let Some(turn) = offer["turn"].as_str() else {
            if let Some(turn) = self.wanted.take() {
                assert_eq!(self.said[turn], 0, "turn {turn} is not offered");
            }
            self.agentrq.settled = true;
            return;
        };
        let turn: usize = turn.trim_end_matches(".0").parse().unwrap();
        // It may have answered, and that was lost.
        let taken = (json!(0), turn);
        let accepted = self.agentrq.prompt.as_ref() == Some(&taken)
            || (!self.agentrq.settled && self.wanted == Some(turn) && !self.dice.one_in(5));
        if !accepted {
            self.note("refused");
            self.given_up.push(turn);
        } else if !self.agentrq.settled {
            self.note("taken over");
            self.agentrq.prompt = Some(taken);
            let session = offer["sessionId"].as_str().unwrap();
            self.agentrq.session = Some(session.to_owned());
        }
        if !self.agentrq.settled {
            self.wanted = None;
            self.agentrq.settled = true;
        }
        self.coming
            .push_back(json!({ "agentrqBridge": "turn", "accepted": accepted }));
    }

    /// An offer may be lost with its connection: AgentRQ waits only so long.
    fn stops_waiting(&mut self) {
        if !self.agentrq.settled {
            self.note("not waited for");
            self.agentrq.settled = true;
            self.given_up.extend(self.wanted.take());
        }
    }

    fn hears(&mut self, message: &Value) {
        let agentrq = &mut self.agentrq;
        let id = &message["id"];
        match message["method"].as_str() {
            Some("session/update") => {
                let text = message["params"]["update"]["content"]["text"].as_str();
                let (turn, number) = text.unwrap().split_once('.').unwrap();
                let turn: usize = turn.parse().unwrap();
                match &agentrq.prompt {
                    Some((_, running)) if *running == turn => {
                        let number: usize = number.parse().unwrap();
                        assert_eq!(number, agentrq.heard, "a gap in turn {turn}");
                        agentrq.heard += 1;
                    }
                    // One that was given up may still have something to say.
                    _ => assert!(self.given_up.contains(&turn), "{message}"),
                }
            }
            Some("session/request_permission") => {
                let ask = id.as_u64().unwrap();
                assert!(!agentrq.asks.contains(&ask), "asked {ask} twice");
                agentrq.asks.push(ask);
            }
            Some("agentrq/caughtUp") => {}
            None if agentrq.opening.as_ref() == Some(id) => {
                agentrq.opening = None;
                let session = message["result"]["sessionId"].as_str().unwrap();
                agentrq.session = Some(session.to_owned());
            }
            None if matches!(&agentrq.prompt, Some((prompt, _)) if prompt == id) => {
                let (_, turn) = agentrq.prompt.take().unwrap();
                assert_eq!(agentrq.heard, self.said[turn], "not all of turn {turn}");
                assert!(self.ended.contains(&turn), "turn {turn} did not end");
                self.note("ended");
            }
            None => {
                let asked = agentrq
                    .sent
                    .iter()
                    .any(|one| one["id"] == *id && one["method"].as_str() == Some("initialize"));
                assert!(asked, "nobody asked for {message}");
            }
            Some(other) => panic!("AgentRQ got {other}"),
        }
    }

    // What is between them.

    /// The connection breaks: what was on its way is gone.
    fn breaks(&mut self) {
        if self.up {
            self.note("lost");
            self.hangs_up();
            let code = [1006, 1006, 1012, 4001][self.dice.roll(4)];
            self.bench.closes(code, "");
        }
    }

    /// The gateway gets a connection, unless it breaks again at once.
    fn connects(&mut self, lucky: bool) {
        if !self.dialing {
            return;
        }
        if !lucky && self.dice.one_in(4) {
            return self.bench.closes(1006, "");
        }
        let resume = self.bench.headers.get("X-AgentRQ-Resume").cloned();
        self.dialing = false;
        if !lucky && self.dice.one_in(6) {
            self.bench.on(Event::Open(self.protocol.into()));
            return self.bench.closes(1006, "");
        }
        self.up = true;
        let protocol = self.protocol;
        if let Some(resume) = resume.filter(|_| lucky || !self.dice.one_in(3)) {
            self.note("resumed");
            let (name, received) = resume.split_once(':').unwrap();
            assert_eq!(name, self.agentrq.name);
            let received = received.parse().unwrap();
            self.coming = self.agentrq.sent[received..].iter().cloned().collect();
            let more = json!({ "resumed": true, "received": self.agentrq.received });
            return self.bench.welcomes_with(name, protocol, more);
        }
        self.connections += 1;
        self.note("new");
        self.coming.clear();
        let before = std::mem::take(&mut self.agentrq);
        // Without an answer to the last offer, the one before is still wanted.
        let turn = before.prompt.map(|(_, turn)| turn).or(self.wanted);
        if protocol == NEW {
            self.wanted = turn;
        } else {
            self.given_up.extend(turn);
        }
        self.agentrq.name = format!("C{}", self.connections);
        self.agentrq.settled = protocol == OLD;
        let name = self.agentrq.name.clone();
        self.bench.welcomes_with(&name, protocol, json!({}));
    }

    fn delivers(&mut self) -> bool {
        let next = self.coming.pop_front().filter(|_| self.up);
        next.inspect(|message| self.bench.says(message)).is_some()
    }

    /// Anything that could happen now.
    fn happens(&mut self) {
        let agents = self.running.len();
        match self.dice.roll(100) {
            0..25 => _ = self.arrives(),
            25..45 => _ = self.delivers(),
            45..52 if self.up => self.goes_on(),
            52..56 if self.up => self.answers_a_question(),
            56..58 if self.up => self.acknowledges(),
            58 if self.up && self.dice.one_in(2) => self.stops_the_turn(),
            58 if self.up => self.stops_waiting(),
            59..62 => self.breaks(),
            62..68 => self.connects(false),
            68..74 => {
                let tenths = f64::from(u8::try_from(self.dice.roll(15)).unwrap());
                self.bench.wait(tenths / 10.0);
            }
            74..90 if agents > 0 => {
                let (at, times) = (self.dice.roll(agents), 1 + self.dice.roll(3));
                // More than can be kept for a connection that is away.
                let times = if self.dice.one_in(200) { 1100 } else { times };
                self.agent_says(at, times);
            }
            90..95 if agents > 0 => {
                let at = self.dice.roll(agents);
                self.agent_asks(at);
            }
            95..98 if agents > 0 => {
                let at = self.dice.roll(agents);
                self.agent_ends(at);
            }
            _ => {}
        }
        self.follow();
    }

    /// Nothing breaks any more, and everyone ends what they began.
    fn comes_to_rest(&mut self) {
        for _ in 0..100 {
            self.bench.wait(1.0);
            self.follow();
            self.connects(true);
            self.follow();
            while self.delivers() || self.arrives() {
                self.follow();
            }
            self.stops_waiting();
            self.acknowledges();
            while !self.agentrq.asks.is_empty() {
                self.answers_a_question();
            }
            while self.delivers() || self.arrives() {
                self.follow();
            }
            for at in (0..self.running.len()).rev() {
                self.agent_ends(at);
            }
            self.follow();
            let quiet = self.running.is_empty() && self.agentrq.prompt.is_none();
            if self.up && quiet && self.agentrq.settled && self.coming.is_empty() {
                break;
            }
        }
        let state = (
            self.up,
            self.dialing,
            self.agentrq.settled,
            self.coming.len(),
        );
        assert!(self.up && self.agentrq.settled, "no connection: {state:?}");
        assert!(
            self.running.is_empty(),
            "the agent still waits for something"
        );
        assert_eq!(self.agentrq.prompt, None, "AgentRQ still waits for a turn");
        let open: Vec<_> = self.answers.iter().filter(|(_, n)| **n != 1).collect();
        assert!(open.is_empty(), "questions nobody answered: {open:?}");
    }
}

fn run(seed: u64, steps: usize) -> HashMap<&'static str, usize> {
    let mut world = World::new(seed);
    for _ in 0..steps {
        world.happens();
    }
    world.comes_to_rest();
    // And it still works.
    let before = world.seen.get("ended").copied().unwrap_or_default();
    while world.seen.get("ended").copied().unwrap_or_default() == before {
        world.goes_on();
        world.comes_to_rest();
    }
    world.seen
}

fn number(name: &str, usual: u64) -> u64 {
    let given = std::env::var(name).ok();
    given.map_or(usual, |given| given.parse().unwrap())
}

/// Runs this with many seeds, and says which one failed.
fn each_seed<T>(usual: u64, run: impl Fn(u64) -> T + std::panic::RefUnwindSafe) -> Vec<T> {
    // For a longer search, or to see one failure again.
    let (first, runs) = (number("RANDOM_SEED", 1), number("RANDOM_RUNS", usual));
    let seeds = first..first + runs;
    let ran = seeds.map(|seed| {
        std::panic::catch_unwind(|| run(seed))
            .unwrap_or_else(|_| panic!("see it again with RANDOM_SEED={seed} RANDOM_RUNS=1"))
    });
    ran.collect()
}

#[test]
fn whatever_the_order_nothing_is_lost_or_comes_twice() {
    let ran = each_seed(300, |seed| run(seed, 400));
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (what, times) in ran.iter().flatten() {
        *seen.entry(what).or_default() += times;
    }
    for what in ["ended", "lost", "new", "refused", "resumed", "taken over"] {
        assert!(
            ran.len() < 100 || seen[what] > ran.len() / 20,
            "{what}: {seen:?}"
        );
    }
}

/// JSON as nobody would write it, but may.
fn anything(dice: &mut Dice, depth: usize) -> String {
    let space = |dice: &mut Dice| [" ", "", "", "\t", "  "][dice.roll(5)];
    match dice.roll(if depth == 0 { 3 } else { 5 }) {
        0 => ["null", "true", "false", "{}", "[]"][dice.roll(5)].to_owned(),
        1 => [
            "0",
            "-0",
            "1.0",
            "1e400",
            "-0.1E-7",
            "12345678901234567890123",
            "9007199254740993",
        ][dice.roll(7)]
        .to_owned(),
        2 => [
            r#""""#,
            r#""\u0000""#,
            r#""\ud83d\ude00""#,
            r#""\ud800""#,
            r#""\/ \" \\""#,
            r#""a\nb\r""#,
            "\"日本 🔑 \u{2028}\"",
            "\"S1\"",
        ][dice.roll(8)]
        .to_owned(),
        3 => {
            let items: Vec<String> = (0..dice.roll(4))
                .map(|_| anything(dice, depth - 1))
                .collect();
            format!("[{}{}]", space(dice), items.join(","))
        }
        _ => {
            let keys = [
                "id",
                "method",
                "params",
                "sessionId",
                "update",
                "sessionUpdate",
                "content",
                "toolCallId",
                "_meta",
                "",
                "\\u0061",
            ];
            // The same key may be there twice.
            let fields: Vec<String> = (0..dice.roll(5))
                .map(|_| {
                    let key = keys[dice.roll(keys.len())];
                    let value = anything(dice, depth - 1);
                    format!("{}\"{key}\"{}:{value}", space(dice), space(dice))
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
    }
}

/// What AgentRQ is sent, and the agent is told, as it is written.
fn passed_on(bench: &mut Bench, event: Event) -> Vec<String> {
    let actions = bench.bridge.on(event, bench.now).into_iter();
    let texts = actions.filter_map(|action| match action {
        Action::Send(text) | Action::Tell(text) => Some(text.to_string()),
        _ => None,
    });
    texts.collect()
}

#[test]
fn whatever_a_message_says_it_is_passed_on_as_it_is() {
    each_seed(300, |seed| {
        let mut dice = Dice::new(seed);
        let mut bench = bound();
        for _ in 0..30 {
            let method = ["session/update", "session/other", "x"][dice.roll(3)];
            let params = anything(&mut dice, 4);
            let line = format!(r#"{{"jsonrpc" : "2.0","method":"{method}", "params":{params}}}"#);
            let sent = passed_on(&mut bench, Event::Line(line.clone()));
            assert_eq!(sent, std::slice::from_ref(&line));
            let told = passed_on(&mut bench, Event::Frame(line.clone().into()));
            assert!(told.contains(&line), "{line} became {told:?}");
        }
    });
}

#[test]
fn nothing_that_is_broken_breaks_the_gateway() {
    each_seed(300, |seed| {
        let mut dice = Dice::new(seed);
        let mut bench = Bench::prompted();
        for _ in 0..40 {
            let (some, more) = (anything(&mut dice, 3), anything(&mut dice, 3));
            let message = match dice.roll(6) {
                0 => request(3, "session/request_permission", json!({})).to_string(),
                1 => format!(r#"{{"jsonrpc":"2.0","id":{some},"result":{more}}}"#),
                2 => format!(r#"{{"id":{some},"method":"session/prompt","params":{more}}}"#),
                3 => format!(r#"{{"agentrqBridge":"turn","accepted":{some},"turn":{more}}}"#),
                4 => format!(r#"{{"agentrqBridge":"ack","received":{some}}}"#),
                _ => format!(r#"{{"id":{some},"method":"session/new","params":{more}}}"#),
            };
            let mut text: Vec<char> = message.chars().collect();
            for _ in 0..dice.roll(4) {
                let at = dice.roll(text.len());
                match dice.roll(3) {
                    0 => text.truncate(at + 1),
                    1 => _ = text.remove(at),
                    _ => text.insert(at, ['"', '{', '}', '\\', '\u{0}', '9', '🔑'][dice.roll(7)]),
                }
                if text.is_empty() {
                    break;
                }
            }
            let text: String = text.into_iter().collect();
            passed_on(&mut bench, Event::Line(text.clone()));
            passed_on(&mut bench, Event::Frame(text.into()));
        }
        let line = text_in("S9", "still here").to_string();
        let sent = passed_on(&mut bench, Event::Line(line.clone()));
        assert_eq!(sent, [line]);
    });
}
