//! End-to-end tests against the actual stdio server.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct Client {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}
impl Client {
    fn new() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fastshot-ai"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut c = Self {
            child,
            input,
            output,
            id: 0,
        };
        let response=c.request("initialize",json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fastshot-test","version":"1"}}));
        assert!(response.get("result").is_some(), "{response}");
        c.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        c
    }
    fn send(&mut self, v: Value) {
        writeln!(self.input, "{v}").unwrap();
        self.input.flush().unwrap();
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "server exited"
            );
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == self.id {
                return response;
            }
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[test]
fn lists_tools_over_stdio() {
    let mut c = Client::new();
    let response = c.request("tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    for name in [
        "list_monitors",
        "list_windows",
        "screenshot",
        "watch_start",
        "watch_frames",
        "watch_stop",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name), "missing {name}");
    }
}
// Requires an unlocked interactive desktop and shows a live capture indicator.
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn real_capture() {
    let mut c = Client::new();
    let call = |c: &mut Client, name: &str, args: Value| {
        c.request("tools/call", json!({"name":name,"arguments":args}))
    };
    let shot = call(&mut c, "screenshot", json!({}));
    assert_ne!(shot["result"]["isError"], true, "{shot}");
    assert!(shot["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["type"] == "image"));
    let start = call(&mut c, "watch_start", json!({}));
    assert_ne!(start["result"]["isError"], true, "{start}");
    let session_id = start["result"]["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value["session_id"].as_str().map(str::to_owned))
        .expect("watch_start should return a session_id");
    let latest = call(&mut c, "watch_frames", json!({"session_id":session_id}));
    assert_ne!(latest["result"]["isError"], true, "{latest}");
    let stop = call(&mut c, "watch_stop", json!({"session_id":session_id}));
    assert_ne!(stop["result"]["isError"], true, "{stop}");
}

// Runs against the real desktop. Set FASTSHOT_LIVE_SECONDS to 1800 for the
// extended memory observation. The default exercises a ten-minute live session.
#[test]
#[ignore = "requires an interactive Windows desktop and runs for at least ten minutes by default"]
fn real_capture_stress() {
    use std::os::windows::io::AsRawHandle;
    use std::time::{Duration, Instant};
    use windows::Win32::{
        Foundation::{FILETIME, HANDLE},
        System::{
            ProcessStatus::{
                GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
            },
            Threading::GetProcessTimes,
        },
    };

    fn sample(c: &Client, seconds: u64) {
        let handle = HANDLE(c.child.as_raw_handle());
        let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
        memory.cb = std::mem::size_of_val(&memory) as u32;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe {
            GetProcessMemoryInfo(
                handle,
                (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                memory.cb,
            )
            .unwrap();
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).unwrap();
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        eprintln!(
            "live {seconds}s: working_set={} MiB private={} MiB cpu={} ms",
            memory.WorkingSetSize / (1024 * 1024),
            memory.PrivateUsage / (1024 * 1024),
            (ticks(kernel) + ticks(user)) / 10_000
        );
    }

    fn successful(response: &Value) {
        assert!(response.get("result").is_some(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
    }
    fn geometry(response: &Value) -> Value {
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str::<Value>(text).unwrap()["geometry"].clone()
    }
    fn call(c: &mut Client, name: &str, args: Value) -> Value {
        let response = c.request("tools/call", json!({"name":name,"arguments":args}));
        successful(&response);
        response
    }

    let mut c = Client::new();
    let mut g = Value::Null;
    let mut fresh_times = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        let response = call(
            &mut c,
            "take_screenshot",
            json!({"max_long_edge":64,"format":"jpeg"}),
        );
        fresh_times.push(start.elapsed().as_nanos());
        g = geometry(&response);
    }
    fresh_times.sort_unstable();
    eprintln!(
        "100 stdio screenshots p50/p95/p99 ms: {:.3}/{:.3}/{:.3}",
        fresh_times[49] as f64 / 1e6,
        fresh_times[94] as f64 / 1e6,
        fresh_times[98] as f64 / 1e6
    );
    call(&mut c, "start_live_capture", json!({}));
    let region = json!({"x":g["origin_x"],"y":g["origin_y"],"width":1,"height":1});
    let mut id = g["frame_id"].clone();
    let mut latest_times = Vec::new();
    for _ in 0..1000 {
        let start = Instant::now();
        let response = call(
            &mut c,
            "get_latest_frame",
            json!({"region":region,"since_frame_id":id}),
        );
        latest_times.push(start.elapsed().as_nanos());
        if response["result"]["content"][0]["text"] != "unchanged" {
            id = geometry(&response)["frame_id"].clone();
        }
    }
    latest_times.sort_unstable();
    eprintln!(
        "1000 stdio latest requests p50/p95/p99 ms: {:.3}/{:.3}/{:.3}",
        latest_times[499] as f64 / 1e6,
        latest_times[949] as f64 / 1e6,
        latest_times[989] as f64 / 1e6
    );

    // Keep multiple requests outstanding on the same connection.
    let mut pending = std::collections::HashSet::new();
    for _ in 0..16 {
        c.id += 1;
        pending.insert(c.id);
        c.send(
            json!({"jsonrpc":"2.0","id":c.id,"method":"tools/call","params":{
            "name":"get_latest_frame","arguments":{"region":region,"since_frame_id":id}}}),
        );
    }
    while !pending.is_empty() {
        let mut line = String::new();
        assert!(c.output.read_line(&mut line).unwrap() > 0, "server exited");
        let response: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = response["id"].as_u64() {
            if pending.remove(&id) {
                successful(&response);
            }
        }
    }
    let seconds = std::env::var("FASTSHOT_LIVE_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600);
    let start = Instant::now();
    let mut next_sample = 0;
    while start.elapsed() < Duration::from_secs(seconds) {
        let elapsed = start.elapsed().as_secs();
        if elapsed >= next_sample {
            sample(&c, elapsed);
            next_sample = elapsed + 60;
        }
        std::thread::sleep(Duration::from_secs(1));
        call(
            &mut c,
            "get_latest_frame",
            json!({"region":region,"since_frame_id":id}),
        );
    }
    sample(&c, start.elapsed().as_secs());
    call(&mut c, "stop_live_capture", json!({}));
}
