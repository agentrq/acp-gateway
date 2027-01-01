//! Measures a built gateway against the fake AgentRQ and the fake agent.
//!
//! `GATEWAY_UNDER_TEST` names the gateway, as in the tests. What to do is one of:
//! `start ROUNDS`, `memory`, `speed`, `both`, `slow`, `freeze SECONDS`,
//! `soak SECONDS SEED`. It ends with an error when a message is lost, comes
//! twice or comes out of order.
//!
//! Needs `ps` and `kill`, so Linux or macOS.
#![allow(clippy::cast_precision_loss, clippy::unwrap_used)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{open_session, ready, turn};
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

/// Cuts the connection at random, and checks that each message arrives once and in order.
async fn soak(seconds: u64, seed: u64) {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    let mut random = Random(seed * 7919 + 1);
    let end = Instant::now() + Duration::from_secs(seconds);
    let (mut id, mut ids) = ("c1".to_owned(), 1);
    // What the gateway sent on this connection, and what was sent to it.
    let (mut got, mut out) = (2_u64, vec![String::new(); 2]);
    let (mut lines, mut cuts, mut resumed, mut taken, mut ticks, mut turns) =
        (0, 0, 0, 0, 0_u64, 0);
    let (mut last_tick, mut gap) = (0_u64, false);
    while Instant::now() < end {
        turns += 1;
        let prompt = json!({ "jsonrpc": "2.0", "id": 100 + turns, "method": "session/prompt", "params": turn("t1", &format!("turn{turns}"), "s1") }).to_string();
        connection.send(&prompt).await;
        out.push(prompt);
        let request = loop {
            let message = agent.message().await;
            if message["method"] == "session/prompt" {
                break message;
            }
            assert!(message["method"] == "test/tick", "{message}");
        };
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
                let tick =
                    json!({ "jsonrpc": "2.0", "method": "test/tick", "params": { "n": ticks } })
                        .to_string();
                connection.send(&tick).await;
                out.push(tick);
            }
            let mut read = random.below(said_in_turn - want + 1);
            while read > 0 {
                let message = connection.message().await;
                got += 1;
                if got % 100 == 0 {
                    connection
                        .control(json!({ "agentrqBridge": "ack", "received": got }))
                        .await;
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
                connection
                    .control(json!({ "agentrqBridge": "ack", "received": got }))
                    .await;
                continue;
            }
            cuts += 1;
            if random.below(3) == 0 {
                connection.close(1012, "restarting").await;
            } else {
                connection.cut();
            }
            connection = server.connection().await;
            let asked = connection.header("x-agentrq-resume").map(str::to_owned);
            match asked {
                Some(asked) if random.below(4) > 0 => {
                    resumed += 1;
                    let (of, received) = asked.rsplit_once(':').unwrap();
                    assert_eq!(of, id);
                    connection.control(json!({ "agentrqBridge": "welcome", "connectionId": id, "resumed": true, "received": got })).await;
                    for missed in &out[received.parse::<usize>().unwrap()..] {
                        connection.send(missed).await;
                    }
                }
                _ => {
                    taken += 1;
                    ids += 1;
                    gap = true;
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
                    (got, want, offered) = (0, 0, true);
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
                connection
                    .control(json!({ "agentrqBridge": "ack", "received": got }))
                    .await;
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
        connection
            .control(json!({ "agentrqBridge": "ack", "received": got }))
            .await;
        ticks += 1;
        let tick = json!({ "jsonrpc": "2.0", "method": "test/tick", "params": { "n": ticks } })
            .to_string();
        connection.send(&tick).await;
        out.push(tick);
        while last_tick < ticks {
            let message = agent.message().await;
            assert_eq!(message["method"], "test/tick", "{message}");
            let n = message["params"]["n"].as_u64().unwrap();
            assert!(
                n == last_tick + 1 || (gap && n > last_tick),
                "{n} after {last_tick}"
            );
            last_tick = n;
        }
        gap = false;
    }
    println!(
        "soak: seed {seed}: {turns} turns, {lines} messages, {cuts} cuts ({resumed} resumed, {taken} taken over), nothing lost"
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
        Some("soak") => soak(number(1, 60), number(2, 1)).await,
        _ => {
            eprintln!(
                "start ROUNDS | memory | speed | both | slow | freeze SECONDS | soak SECONDS SEED"
            );
            std::process::exit(2);
        }
    }
}
