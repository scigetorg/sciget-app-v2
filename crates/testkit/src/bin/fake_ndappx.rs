use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

use sciget_testkit::{FakeNdappxServer, FakeScenario};

fn main() {
    let scenario_name = std::env::var("FAKE_NDAPPX_SCENARIO").unwrap_or_else(|_| "ok".into());
    if scenario_name == "exit_early" {
        eprintln!("fake-ndappx: simulated early startup failure");
        std::process::exit(2);
    }
    if scenario_name == "stall_ready" {
        eprintln!("fake-ndappx: simulating stalled startup before readiness line");
        let mut sink = Vec::new();
        let _ = io::stdin().read_to_end(&mut sink);
        std::process::exit(3);
    }

    let scenario = FakeScenario::from_name(&scenario_name);
    let mut server = FakeNdappxServer::start(scenario);
    let conn = &server.connection;

    eprintln!("ndappx session log: /tmp/ndappx-fake.log");
    let ready = format!(
        r#"{{"event":"ready","protocol":"ndappx","api_version":1,"base_url":"{}","token":"{}","pid":{}}}"#,
        conn.base_url,
        conn.token.expose(),
        std::process::id()
    );
    // Write in fragmented chunks to exercise the readiness parser's split-read handling.
    let mut out = io::stdout().lock();
    for chunk in ready.as_bytes().chunks(11) {
        let _ = out.write_all(chunk);
        let _ = out.flush();
    }
    let _ = out.write_all(b"\n");
    let _ = out.flush();

    if scenario == FakeScenario::CrashWhileRunning {
        // Poll until VM start succeeds, then exit abruptly to test runtime crash detection.
        for _ in 0..200 {
            if server.vm_started() {
                thread::sleep(Duration::from_millis(30));
                eprintln!("fake-ndappx: simulated crash while VM running");
                std::process::exit(9);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Block until stdin closes (EOF cleanup) or shutdown stops the server.
    let mut sink = Vec::new();
    let _ = io::stdin().read_to_end(&mut sink);
    thread::sleep(Duration::from_millis(5));
    server.stop();
}
