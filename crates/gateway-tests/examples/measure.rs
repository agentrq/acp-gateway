//! Measures a built gateway against the fake AgentRQ and the fake agent.
//!
//! `GATEWAY_UNDER_TEST` names the gateway, as in the tests. What to do is one of:
//! `start ROUNDS`, `memory`, `speed`, `both`, `slow`, `freeze SECONDS`,
//! `many TASKS`, `storm CUTS`, `crash`, `soak SECONDS SEED`. It ends with an error when a message is lost, comes
//! twice or comes out of order.
//!
//! Build it together with the fake agent, which cargo does not do by itself:
//! `cargo build --release -p gateway-tests --bins --examples`, and then run
//! `target/release/examples/measure`. Needs `ps` and `kill`, so Linux or macOS.
#![allow(
    clippy::cast_precision_loss,
    clippy::unwrap_used,
    reason = "it is a tool for tests, and shows rounded numbers"
)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::collections::HashSet;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{bridged, open_session, ready, turn};
use gateway_tests::{Agent, Connection, Gateway, Server, Workspace};
use serde_json::{Value, json};

/// A running gateway, as the system sees it.
struct Seen {
    pid: u32,
    megabytes: f64,
    /// Seconds of processor time.
    worked: f64,
}

/// The gateways this process has started.
fn gateways() -> Vec<Seen> {
    let fields = ["-A", "-o", "pid=,ppid=,rss=,time=,comm="];
    let all = Command::new("ps").args(fields).output().unwrap().stdout;
    let all = String::from_utf8_lossy(&all).into_owned();
    let me = std::process::id().to_string();
    let seen = all.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [pid, parent, kilobytes, time, name, ..] = fields[..] else {
            return None;
        };
        if parent != me || name.ends_with("ps") {
            return None;
        }
        let parts = time
            .split([':', '-'])
            .map(|part| part.parse().unwrap_or(0.0));
        Some(Seen {
            pid: pid.parse().ok()?,
            megabytes: kilobytes.parse::<f64>().ok()? / 1024.0,
            worked: ticks(pid).unwrap_or_else(|| parts.fold(0.0, |sum, part| sum * 60.0 + part)),
        })
    });
    seen.collect()
}

/// Processor time as Linux tells it, where `ps` only knows whole seconds.
fn ticks(pid: &str) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit(')').next()?.split_whitespace().collect();
    let [user, system] = [11, 12].map(|at| fields.get(at)?.parse::<f64>().ok());
    Some((user? + system?) / 100.0)
}

fn signal(pid: u32, name: &str) {
    let sent = Command::new("kill").args([name, &pid.to_string()]).status();
    assert!(sent.unwrap().success());
}

fn pause(seconds: u64) -> tokio::time::Sleep {
    tokio::time::sleep(Duration::from_secs(seconds))
}

/// The `n`th thing the agent says, this long.
fn said(n: u64, size: usize) -> Value {
    let text = json!({ "type": "text", "text": "x".repeat(size) });
    let update = json!({ "sessionUpdate": "agent_message_chunk", "content": text });
    json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1", "n": n, "update": update } })
}

/// The `n`th thing AgentRQ says.
fn tick(n: u64) -> String {
    json!({ "jsonrpc": "2.0", "method": "test/tick", "params": { "n": n } }).to_string()
}

fn ack(received: u64) -> Value {
    json!({ "agentrqBridge": "ack", "received": received })
}

/// How long until the gateway asks AgentRQ, and until it is connected.
async fn start(rounds: u64) {
    let mut times = [Vec::new(), Vec::new()];
    for _ in 0..rounds {
        let mut server = Server::start().await;
        let workspace = Workspace::of(&server);
        let begin = Instant::now();
        let _gateway = Gateway::bridge(&workspace, &[]).await;
        server.preflight().await;
        times[0].push(begin.elapsed());
        let _connection = server.welcome("c").await;
        times[1].push(begin.elapsed());
    }
    for (name, mut times) in ["first request", "connected"].into_iter().zip(times) {
        times.sort();
        let [median, worst] = [times.len() / 2, times.len() - 1].map(|at| times[at].as_millis());
        println!("start: {name}: median {median} ms, worst {worst} ms");
    }
}

/// The agent says `count` things, which AgentRQ takes as they come.
async fn stream(connection: &mut Connection, agent: &mut Agent, count: u64, size: usize) {
    let write = async {
        for n in 0..count {
            agent.say(said(n, size)).await;
        }
    };
    let read = async {
        for n in 0..count {
            assert_eq!(connection.message().await["params"]["n"], n);
            if n % 100 == 99 {
                // `initialize` and `session/new` were answered before.
                connection.control(ack(n + 3)).await;
            }
        }
    };
    tokio::join!(write, read);
}

/// What five gateways take, and take after work.
async fn memory() {
    let mut all = Vec::new();
    for _ in 0..5 {
        all.push(ready().await);
    }
    let show = |when: &str| {
        let seen = gateways();
        let each = seen.iter().map(|seen| seen.megabytes).sum::<f64>() / seen.len() as f64;
        println!("memory: {when}: {} gateways, {each:.1} MB each", seen.len());
    };
    pause(3).await;
    show("idle");
    for (_, connection, _, agent) in &mut all {
        open_session(connection, agent, "s1").await;
        stream(connection, agent, 5000, 4000).await;
    }
    pause(3).await;
    show("after 20 MB of messages");
}

/// How fast messages pass, one way.
async fn speed() {
    const COUNT: u64 = 50_000;
    let (_server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let (before, begin) = (gateways()[0].worked, Instant::now());
    stream(&mut connection, &mut agent, COUNT, 300).await;
    let (took, worked) = (begin.elapsed().as_secs_f64(), gateways()[0].worked - before);
    println!("speed: {COUNT} messages in {took:.1} s, {worked:.2} s of processor time");
}

/// Messages both ways at once.
async fn both() {
    const COUNT: u64 = 100_000;
    let (_server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let begin = Instant::now();
    let agents = async {
        for n in 0..COUNT {
            agent.say(said(n, 20)).await;
            if n % 100 == 99 {
                for n in n - 99..=n {
                    assert_eq!(agent.message().await["params"]["n"], n);
                }
            }
        }
    };
    let agentrqs = async {
        for n in 0..COUNT {
            connection.send(&tick(n)).await;
            if n % 100 == 99 {
                for n in n - 99..=n {
                    assert_eq!(connection.message().await["params"]["n"], n);
                }
                connection.control(ack(n + 3)).await;
            }
        }
    };
    tokio::join!(agents, agentrqs);
    let took = begin.elapsed().as_secs_f64();
    println!("both: {COUNT} messages each way in {took:.1} s, nothing lost");
}

/// AgentRQ reads nothing while the agent says 100 MB.
async fn slow() {
    const COUNT: u64 = 1000;
    let (_server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let write = async {
        for n in 0..COUNT {
            agent.say(said(n, 100_000)).await;
        }
    };
    let read = async {
        pause(15).await;
        let taken = gateways()[0].megabytes;
        for n in 0..COUNT {
            assert_eq!(connection.message().await["params"]["n"], n);
            if n % 50 == 49 {
                connection.control(ack(n + 3)).await;
            }
        }
        taken
    };
    let ((), taken) = tokio::join!(write, read);
    println!("slow: {taken:.1} MB while nothing was read, then all arrived, nothing lost");
}

/// The gateway is stopped for a while, and AgentRQ gives up on a silent one as
/// the real one does, after 75 seconds.
async fn freeze(seconds: u64) {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let pid = gateways()[0].pid;
    stream(&mut connection, &mut agent, 200, 200).await;
    signal(pid, "-STOP");
    for n in 200..600 {
        agent.say(said(n, 200)).await;
    }
    let lost = seconds > 75;
    if lost {
        pause(75).await;
        connection.cut();
        pause(seconds - 75).await;
        signal(pid, "-CONT");
    } else {
        pause(seconds).await;
        signal(pid, "-CONT");
        // Where it was, it goes on.
        for n in 200..600 {
            assert_eq!(connection.message().await["params"]["n"], n);
        }
        println!("freeze: {seconds} s, the connection was kept, nothing lost");
        return;
    }
    let begin = Instant::now();
    let mut connection = server.connection().await;
    let asked = connection.header("x-agentrq-resume").map(str::to_owned);
    assert_eq!(asked.as_deref(), Some("c1:2"), "it resumes");
    let welcome = json!({ "agentrqBridge": "welcome", "connectionId": "c1", "resumed": true, "received": 202 });
    connection.control(welcome).await;
    for n in 200..600 {
        assert_eq!(connection.message().await["params"]["n"], n);
    }
    let took = begin.elapsed().as_secs_f64();
    println!("freeze: {seconds} s, all there {took:.1} s after it went on, nothing lost");
}

/// What the agent says in one of several sessions.
fn said_in(session: u64, n: u64) -> Value {
    let mut said = said(n, 500);
    said["params"]["sessionId"] = json!(format!("s{session}"));
    said
}

/// This many tasks work at once on one connection, which is lost halfway.
async fn many(sessions: u64) {
    const EACH: u64 = 200;
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    for session in 0..sessions {
        open_session(&mut connection, &mut agent, &format!("s{session}")).await;
    }
    let mut requests = Vec::new();
    for session in 0..sessions {
        let name = format!("s{session}");
        let params = turn(&format!("t{session}"), &format!("turn{session}"), &name);
        connection
            .request(json!(100 + session), "session/prompt", params)
            .await;
        requests.push(agent.expect("session/prompt").await);
    }
    let begin = Instant::now();
    // `initialize` and each `session/new` were answered before.
    let mut got = sessions + 1;
    for n in 0..EACH {
        for session in 0..sessions {
            agent.say(said_in(session, n)).await;
        }
        for session in 0..sessions {
            let message = connection.message().await;
            assert_eq!(message["params"], said_in(session, n)["params"]);
            got += 1;
        }
        connection.control(ack(got)).await;
        if n == EACH / 2 {
            connection.cut();
            connection = server.connection().await;
            let welcome = json!({ "agentrqBridge": "welcome", "connectionId": "c1", "resumed": true, "received": got });
            connection.control(welcome).await;
        }
    }
    for request in &requests {
        agent
            .answer(request, json!({ "stopReason": "end_turn" }))
            .await;
    }
    for session in 0..sessions {
        let answer = connection.message().await;
        assert_eq!(
            (&answer["id"], &answer["result"]["stopReason"]),
            (&json!(100 + session), &json!("end_turn"))
        );
    }
    let took = begin.elapsed().as_secs_f64();
    println!(
        "many: {sessions} tasks at once, {} messages in {took:.1} s with a lost connection, nothing lost",
        EACH * sessions
    );
}

/// The connection is lost this many times in a row, each time as soon as it is
/// there, while the agent goes on.
async fn storm(cuts: u64) {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let begin = Instant::now();
    let before = gateways()[0].megabytes;
    for n in 0..cuts {
        connection.cut();
        agent.say(said(n, 2000)).await;
        connection = server.connection().await;
        let resume = connection.header("x-agentrq-resume").map(str::to_owned);
        assert_eq!(resume.as_deref(), Some("c1:2"), "after {n} cuts");
        let welcome = json!({ "agentrqBridge": "welcome", "connectionId": "c1", "resumed": true, "received": n + 2 });
        connection.control(welcome).await;
        assert_eq!(connection.message().await["params"]["n"], n);
    }
    let (took, after) = (begin.elapsed().as_secs_f64(), gateways()[0].megabytes);
    println!(
        "storm: {cuts} connections lost in a row in {took:.0} s, nothing lost; {before:.1} MB before, {after:.1} MB after"
    );
}

/// The agent ends again and again, as soon as it is there.
async fn crash() {
    let (mut server, mut connection, mut gateway, mut agent) = bridged().await;
    let begin = Instant::now();
    for n in 1_u64.. {
        agent.complain(&format!("crash {n}")).await;
        agent.exit(3).await;
        connection.told("exit").await;
        println!("crash: {n} after {:.1} s", begin.elapsed().as_secs_f64());
        if n == 5 {
            break;
        }
        // It is started later each time.
        pause((1 << n) - 1).await;
        agent = gateway.agent().await;
        connection = server.connection().await;
        let welcome = json!({ "agentrqBridge": "welcome", "connectionId": format!("c{n}"), "resumed": false, "received": 0 });
        connection.control(welcome).await;
    }
    let ended = gateway.finish().await;
    println!(
        "crash: the gateway ended with {:?}: {}",
        ended.code,
        ended.stderr.lines().last().unwrap_or_default()
    );
}

/// Numbers that are the same for the same seed.
struct Random(u64);
impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// How many unacknowledged frames the gateway keeps, to resume with.
const KEPT: u64 = 1024;

/// Cuts the connection at random, and checks that each message arrives once and in order.
async fn soak(seconds: u64, seed: u64) {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let mut random = Random(seed * 7919 + 1);
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut id, mut ids) = ("c1".to_owned(), 1);
    // How much the gateway sent on this connection, how much of that it knows
    // to have arrived, and what was sent to it: a tick's number, or nothing.
    let (mut got, mut acked, mut out) = (2_u64, 0_u64, vec![None; 2]);
    let (mut lines, mut cuts, mut resumed, mut taken, mut ticks, mut turns) =
        (0, 0, 0, 0, 0_u64, 0);
    // Ticks that went down with a connection that was not resumed, and those
    // that may have, as the gateway no longer said how much had arrived.
    let (mut sunk, mut doubtful) = (HashSet::new(), HashSet::new());
    let (mut last_tick, mut forgotten, mut given_up) = (0_u64, 0, 0);
    while Instant::now() < end {
        turns += 1;
        let prompt = json!({ "jsonrpc": "2.0", "id": 100 + turns, "method": "session/prompt", "params": turn("t1", &format!("turn{turns}"), "s1") }).to_string();
        connection.send(&prompt).await;
        out.push(None);
        // Everything before was heard, so nothing else can come first.
        let request = agent.expect("session/prompt").await;
        let (mut said_in_turn, mut want) = (0_u64, 0_u64);
        let mut offered = false;
        for _ in 0..12 {
            for _ in 0..=random.below(150) {
                agent.say(said(said_in_turn, 200)).await;
                said_in_turn += 1;
                lines += 1;
            }
            for _ in 0..random.below(20) {
                ticks += 1;
                connection.send(&tick(ticks)).await;
                out.push(Some(ticks));
            }
            let mut read = random.below(said_in_turn - want + 1);
            while read > 0 {
                let message = connection.message().await;
                got += 1;
                if got % 100 == 0 {
                    connection.control(ack(got)).await;
                    acked = got;
                }
                if message["method"] == "agentrq/caughtUp" {
                    assert!(offered);
                    offered = false;
                    continue;
                }
                assert_eq!(
                    message["params"]["n"], want,
                    "lost, repeated or out of order: {message}"
                );
                want += 1;
                read -= 1;
            }
            if random.below(4) == 0 {
                connection.control(ack(got)).await;
                acked = got;
                continue;
            }
            cuts += 1;
            if random.below(3) == 0 {
                connection.close(1012, "restarting").await;
            } else {
                // Some of these are still unread when the connection goes.
                for _ in 0..random.below(2) * 500 {
                    ticks += 1;
                    connection.send(&tick(ticks)).await;
                    out.push(Some(ticks));
                }
                connection.cut();
            }
            connection = server.connection().await;
            let resume = connection.header("x-agentrq-resume").map(str::to_owned);
            let received = resume.map(|resume| {
                let (of, received) = resume.rsplit_once(':').unwrap();
                assert_eq!(of, id);
                received.parse::<usize>().unwrap()
            });
            if received.is_none() {
                forgotten += 1;
                let sent = got + said_in_turn - want + u64::from(offered);
                assert!(
                    sent - acked > KEPT,
                    "it forgot a connection it could resume"
                );
            }
            // The prompt was heard, so only ticks can be under way.
            let under_way = out[received.unwrap_or(0)..].iter().flatten().copied();
            match received {
                Some(_) if random.below(4) > 0 => {
                    resumed += 1;
                    connection.control(json!({ "agentrqBridge": "welcome", "connectionId": id, "resumed": true, "received": got })).await;
                    for missed in under_way {
                        connection.send(&tick(missed)).await;
                    }
                }
                _ => {
                    taken += 1;
                    ids += 1;
                    match received {
                        Some(_) => sunk.extend(under_way),
                        None => doubtful.extend(under_way),
                    }
                    let from = std::mem::replace(&mut id, format!("c{ids}"));
                    connection.control(json!({ "agentrqBridge": "welcome", "connectionId": id, "resumed": false, "received": 0 })).await;
                    let offer = connection.told("turn").await;
                    assert_eq!(
                        (&offer["turn"], &offer["connectionId"]),
                        (&json!(format!("turn{turns}")), &json!(from)),
                        "{offer}"
                    );
                    connection
                        .control(json!({ "agentrqBridge": "turn", "accepted": true }))
                        .await;
                    (got, acked, want, offered) = (0, 0, 0, true);
                    out.clear();
                }
            }
        }
        // The turn ends, and nothing may be missing on either side.
        agent
            .answer(&request, json!({ "stopReason": "end_turn" }))
            .await;
        loop {
            let message = connection.message().await;
            got += 1;
            if got % 100 == 0 {
                connection.control(ack(got)).await;
            }
            if message["method"] == "agentrq/caughtUp" {
                assert!(offered);
                offered = false;
                continue;
            }
            if message.get("method").is_none() {
                assert_eq!(message["result"]["stopReason"], "end_turn");
                break;
            }
            assert_eq!(
                message["params"]["n"], want,
                "lost, repeated or out of order: {message}"
            );
            want += 1;
        }
        assert_eq!((want, offered), (said_in_turn, false));
        connection.control(ack(got)).await;
        acked = got;
        ticks += 1;
        connection.send(&tick(ticks)).await;
        out.push(Some(ticks));
        while last_tick < ticks {
            let message = agent.message().await;
            assert_eq!(message["method"], "test/tick", "{message}");
            let n = message["params"]["n"].as_u64().unwrap();
            let excused = |n: u64| sunk.contains(&n) || doubtful.contains(&n);
            let lost = (last_tick + 1..n).find(|n| !excused(*n));
            assert_eq!(lost, None, "a tick the gateway had is lost");
            assert!(n > last_tick && !sunk.contains(&n), "{n} after {last_tick}");
            last_tick = n;
        }
        given_up += sunk.len() + doubtful.len();
        sunk.clear();
        doubtful.clear();
    }
    println!(
        "soak: seed {seed}: {turns} turns, {lines} messages, {cuts} cuts ({resumed} resumed, {taken} taken over, {forgotten} of them as too much waited), {ticks} ticks ({given_up} went down with their connection), nothing lost"
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |at: usize, usual: u64| {
        let given = args.get(at).map(|given| given.parse().unwrap());
        given.unwrap_or(usual)
    };
    match args.first().map(String::as_str) {
        Some("start") => start(number(1, 20)).await,
        Some("memory") => memory().await,
        Some("speed") => speed().await,
        Some("both") => both().await,
        Some("slow") => slow().await,
        Some("freeze") => freeze(number(1, 30)).await,
        Some("many") => many(number(1, 50)).await,
        Some("storm") => storm(number(1, 100)).await,
        Some("crash") => crash().await,
        Some("soak") => soak(number(1, 60), number(2, 1)).await,
        _ => {
            eprintln!(
                "start ROUNDS | memory | speed | both | slow | freeze SECONDS | many TASKS | storm CUTS | crash | soak SECONDS SEED"
            );
            std::process::exit(2);
        }
    }
}
