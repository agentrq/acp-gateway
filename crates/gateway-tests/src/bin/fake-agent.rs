//! An agent with no mind of its own: the test that started the gateway tells
//! it what to write, over a socket, and hears everything it is sent.
//!
//! It ends with its test, so a failed test leaves no process behind.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::exit;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Map, Value, json};

fn main() {
    let addr = std::env::var("FAKE_AGENT_ADDR").expect("FAKE_AGENT_ADDR names the test");
    let socket = TcpStream::connect(addr).expect("the test is listening");
    let _ = socket.set_nodelay(true);
    let orders = BufReader::new(socket.try_clone().expect("a second handle"));
    let report = Arc::new(Mutex::new(socket));

    let env: Map<String, Value> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), json!(v.to_string_lossy())))
        .collect();
    tell(
        &report,
        &json!({ "hello": {
            "args": std::env::args().skip(1).collect::<Vec<_>>(),
            "cwd": std::env::current_dir().expect("a directory").to_string_lossy(),
            "env": env,
        }}),
    );

    let hears = Arc::clone(&report);
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            tell(&hears, &json!({ "stdin": line }));
        }
        tell(&hears, &json!({ "stdinClosed": true }));
    });

    // Taken at once, even while nobody reads what it writes: orders left in a
    // full socket may come many seconds late once there is room again.
    let (taken, orders_taken) = channel();
    thread::spawn(move || {
        for order in orders.lines() {
            let Ok(order) = order else { break };
            if taken.send(order).is_err() {
                break;
            }
        }
    });
    for order in orders_taken {
        let order: Value = serde_json::from_str(&order).expect("an order is JSON");
        if let Some(text) = order["stdout"].as_str() {
            let mut out = std::io::stdout().lock();
            out.write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .ok();
        } else if let Some(text) = order["stderr"].as_str() {
            let mut err = std::io::stderr().lock();
            err.write_all(text.as_bytes())
                .and_then(|()| err.flush())
                .ok();
        } else if let Some(code) = order["exit"].as_i64() {
            exit(i32::try_from(code).expect("an exit code"));
        }
    }
}

/// One line to the test. A test that is gone is not an error.
fn tell(report: &Mutex<TcpStream>, what: &Value) {
    // In one piece, or each bit of the JSON becomes a packet of its own.
    let line = format!("{what}\n");
    let mut socket = report.lock().expect("no writer panicked");
    socket.write_all(line.as_bytes()).ok();
}
