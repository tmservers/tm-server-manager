mod metrics;
use anyhow::{Context, Result, bail, ensure};
use metrics::Metrics;
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fs,
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::Duration,
};
use tungstenite::{Message, WebSocket, client::IntoClientRequest};

const TICKS: u64 = 20;
const CLAIM: &str = "bench_scan_claim";

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn receive(ws: &mut WebSocket<TcpStream>) -> Result<(Value, usize)> {
    loop {
        match ws.read()? {
            Message::Text(body) => return Ok((serde_json::from_str(&body)?, body.len())),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => bail!("Unexpected WebSocket message: {other:?}"),
        }
    }
}

fn main() -> Result<()> {
    run(env::args_os()
        .nth(1)
        .or_else(|| env::var_os("SPACETIMEDB_STANDALONE")))?;
    Ok(())
}

#[test]
#[ignore = "requires benchmark WASM and SpacetimeDB standalone"]
fn resource_costs() -> Result<()> {
    let report = run(env::var_os("SPACETIMEDB_STANDALONE"))?;
    insta::assert_snapshot!("resource_costs", report);
    Ok(())
}

fn run(binary: Option<OsString>) -> Result<String> {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target");
    let status = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "-p",
            "tm-server-manager",
            "--profile",
            "bench-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--features",
            "benchmark",
            "--target-dir",
        ])
        .arg(&target)
        .status()?;
    ensure!(status.success(), "Benchmark WASM build failed");
    let wasm = fs::read(target.join("wasm32-unknown-unknown/bench-wasm/tm_server_manager.wasm"))?;
    let binary = binary.unwrap_or_else(|| "spacetimedb-standalone".into());
    let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let dir = tempfile::tempdir()?;
    let mut server = Server(
        Command::new(binary)
            .args([
                "start",
                "--non-interactive",
                "--in-memory",
                "--listen-addr",
                &addr.to_string(),
            ])
            .arg("--data-dir")
            .arg(dir.path().join("data"))
            .arg("--jwt-pub-key-path")
            .arg(dir.path().join("pub"))
            .arg("--jwt-priv-key-path")
            .arg(dir.path().join("priv"))
            .stdout(Stdio::null())
            .spawn()
            .context("Starting SpacetimeDB standalone")?,
    );
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(120))
        .build()?;
    let base = format!("http://{addr}/v1");
    for attempt in 0..100 {
        ensure!(
            server.0.try_wait()?.is_none(),
            "Standalone exited during startup"
        );
        if http
            .get(format!("{base}/ping"))
            .timeout(Duration::from_millis(250))
            .send()
            .is_ok()
        {
            break;
        }
        ensure!(attempt < 99, "Standalone startup timed out");
        sleep(Duration::from_millis(100));
    }
    let auth: Value = serde_json::from_str(
        &http
            .post(format!("{base}/identity"))
            .send()?
            .error_for_status()?
            .text()?,
    )?;
    let published = http
        .put(format!("{base}/database/bench"))
        .bearer_auth(auth["token"].as_str().context("Missing owner token")?)
        .header("Content-Type", "application/wasm")
        .body(wasm)
        .send()?;
    ensure!(
        published.status().is_success(),
        "Publish failed: {}",
        published.text()?
    );

    // Keep connection lifecycle reducers outside all samples.
    let mut request = format!("ws://{addr}/v1/database/bench/subscribe").into_client_request()?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", "v1.json.spacetimedb".parse()?);
    let stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_nodelay(true)?;
    let (mut ws, _) = tungstenite::client(request, stream)?;
    ensure!(
        receive(&mut ws)?.0["IdentityToken"].is_object(),
        "Expected identity"
    );
    let mut bench = Bench {
        ws,
        http,
        url: format!("{base}/metrics"),
        calls: 0,
        sent: 0,
        received: 0,
        initial: 0,
        tables: "scenario,table,rows,allocated_B,allocated_B_per_row,delta_rows,delta_B\n".into(),
        report: String::from(
            "scenario,calls,rows,seeks,read_B,write_B,update_read_B,update_sent_B,net_rows\n",
        ),
        csv: String::new(),
    };
    bench.csv = format!(
        "{},net_table_B,fuel,us,request_B,response_B,initial_B\n",
        bench.report.trim_end()
    );
    scenarios(&mut bench)?;
    fs::write(target.join("bench.csv"), &bench.csv)?;
    fs::write(target.join("bench-tables.csv"), &bench.tables)?;
    print!("{}", bench.csv);
    Ok(bench.report)
}

fn scenarios(b: &mut Bench) -> Result<()> {
    let mut pages = 0;
    for (total, due) in [
        (10, 0),
        (100, 0),
        (1000, 0),
        (10000, 0),
        (10001, 1),
        (10010, 10),
        (10100, 100),
    ] {
        b.call("bench_seed_pages", json!([total - pages, due > 0]))?;
        pages = total;
        b.check_rows("tab_scan_page", pages)?;
        b.call(CLAIM, json!([]))?;
        b.sample(&format!("claim/{pages}/{due}"), TICKS, CLAIM, |_| json!([]))?;
    }
    b.sample("pending/empty", TICKS, "bench_pending_ids", |_| json!([0]))?;
    b.call("bench_seed_completions", json!([]))?;
    b.sample(
        "pending/1000-finished/2-waiting",
        TICKS,
        "bench_pending_ids",
        |_| json!([2]),
    )?;

    for size in [100, 10000] {
        b.sample(&format!("driver/log/{size}"), 1, "bench_driver_log", |_| {
            json!([size])
        })?;
        b.check_rows("tab_match_driver_record", size)?;
        b.sample(
            &format!("driver/clear/{size}"),
            1,
            "bench_driver_clear",
            |_| json!([]),
        )?;
        b.check_rows("tab_match_driver_record", 0)?;
    }

    b.call("bench_seed_pipeline", json!([]))?;
    for (name, id, rows, first_score) in [
        ("sort", 2001, 1000, 1000),
        ("merge", 2002, 1000, 2000),
        ("merge-teams", 2003, 100, 5500),
        ("script", 2004, 500, 500),
        ("nested", 2005, 1000, 2000),
        ("shared-upstream", 2006, 1000, 4000),
    ] {
        b.sample(&format!("pipeline/{name}"), 3, "bench_pipeline", |_| {
            json!([id, rows, first_score])
        })?;
    }

    b.call("bench_driver_start", json!([]))?;
    b.sample("driver/checkpoint", 9, "bench_driver_pass", |i| json!([i]))?;
    b.sample("driver/lap-end", 1, "bench_driver_pass", |_| json!([9]))?;
    b.sample("driver/next-lap", 10, "bench_driver_pass", |i| {
        json!([10 + i])
    })?;
    b.call("bench_driver_verify", json!([20]))?;
    b.call("bench_driver_prepare_replay", json!([]))?;
    b.sample("driver/recover/100-laps", 1, "bench_driver_pass", |_| {
        json!([1000])
    })?;
    b.sample("driver/warm/100-laps", 1, "bench_driver_pass", |_| {
        json!([1001])
    })?;
    b.call("bench_driver_verify", json!([1002]))?;

    b.call("bench_driver_load", json!([{"RoundsV1": []}, 64, 1]))?;
    // Every player is named, starts and passes two checkpoints and the finish.
    b.stream("driver/round/64-players/races", 64 * 5)?;
    b.stream("driver/round/64-players/end", 2)?;
    b.stream("driver/round/64-players/warm", 1)?;
    b.call("bench_driver_forget", json!([]))?;
    b.stream("driver/round/64-players/recover", 1)?;
    b.call("bench_driver_verify_match", json!([64, 1]))?;

    b.call("bench_driver_load", json!([{"TimeAttackV1": []}, 1, 100]))?;
    // The player is named, then every restart is a start and a checkpoint.
    b.stream("driver/restarts/1-10", 1 + 10 * 2)?;
    b.stream("driver/restarts/11-90", 80 * 2)?;
    b.stream("driver/restarts/91-99", 9 * 2)?;
    b.stream("driver/restarts/finish-and-end", 4 + 2)?;
    b.stream("driver/restarts/warm", 1)?;
    b.call("bench_driver_forget", json!([]))?;
    b.stream("driver/restarts/recover", 1)?;
    b.call("bench_driver_verify_match", json!([1, 100]))?;

    b.call("bench_ingest", json!([0, 0]))?;
    b.sample("records/unchanged", TICKS, "bench_ingest", |_| {
        json!([0, 0])
    })?;
    b.sample("records/improved", TICKS, "bench_ingest", |i| {
        json!([0, i + 1])
    })?;
    b.check_rows("tab_map_record", 100 * (TICKS + 1))?;
    b.check_rows("tab_current_map_record", 100)?;
    b.sample("standings/current", TICKS, "bench_standings", |_| {
        json!([false])
    })?;
    b.sample("standings/cutoff", TICKS, "bench_standings", |_| {
        json!([true])
    })?;

    b.sample("records/new", TICKS, "bench_ingest", |i| json!([i + 1, 0]))?;
    b.ws.send(Message::text(
        json!({"Subscribe": {
            "query_strings": ["SELECT * FROM users"], "request_id": 1
        }})
        .to_string(),
    ))?;
    let (reply, bytes) = receive(&mut b.ws)?;
    b.initial = bytes;
    ensure!(
        reply["InitialSubscription"]["request_id"] == 1,
        "Subscription failed: {reply}"
    );
    // Acknowledge one unchanged page after the subscription. Waiting for its
    // counters also drains the initial 2,100 view rows before the next baseline.
    b.call("bench_ingest", json!([1, 0]))?;
    b.sample("records/new-with-users", TICKS, "bench_ingest", |i| {
        json!([i + 1 + TICKS, 0])
    })?;
    Ok(())
}

struct Bench {
    ws: WebSocket<TcpStream>,
    http: Client,
    url: String,
    calls: u64,
    sent: usize,
    received: usize,
    initial: usize,
    tables: String,
    report: String,
    csv: String,
}

impl Bench {
    fn call(&mut self, reducer: &str, args: Value) -> Result<u64> {
        self.calls += 1;
        let request = Message::text(
            json!({"CallReducer": {
                "reducer": reducer, "args": args.to_string(), "request_id": self.calls, "flags": 0
            }})
            .to_string(),
        );
        self.sent += request.len();
        self.ws.send(request)?;
        let (reply, bytes) = receive(&mut self.ws)?;
        self.received += bytes;
        let tx = &reply["TransactionUpdate"];
        ensure!(
            tx["reducer_call"]["request_id"] == self.calls && tx["status"]["Committed"].is_object(),
            "{reducer} failed: {reply}"
        );
        tx["energy_quanta_used"]["quanta"]
            .as_u64()
            .context("Missing fuel")
    }

    /// Streams the next records of the match the fixture loaded.
    fn stream(&mut self, name: &str, count: u64) -> Result<()> {
        let next = self.metrics()?.rows_of("tab_match_driver_record")? + 1;
        self.sample(name, count, "bench_driver_stream", |i| json!([next + i]))
    }

    fn sample(
        &mut self,
        name: &str,
        count: u64,
        reducer: &str,
        args: impl Fn(u64) -> Value,
    ) -> Result<()> {
        let before = self.metrics()?;
        let (sent, received) = (self.sent, self.received);
        let mut fuel = 0;
        for i in 0..count {
            fuel += self.call(reducer, args(i))?;
        }
        let after = self.metrics()?;
        ensure!(
            after.fuel - before.fuel == fuel,
            "{name}: fuel and transaction replies disagree"
        );
        let line = format!(
            "{name},{count},{},{},{},{},{},{},{}",
            after.rows - before.rows,
            after.seeks - before.seeks,
            after.read - before.read,
            after.written - before.written,
            after.update_read - before.update_read,
            after.sent - before.sent,
            after.stored_rows - before.stored_rows
        );
        self.report.push_str(&format!("{line}\n"));
        self.csv.push_str(&format!(
            "{line},{},{fuel},{},{},{},{}\n",
            after.storage - before.storage,
            after.micros - before.micros,
            self.sent - sent,
            self.received - received,
            std::mem::take(&mut self.initial)
        ));
        self.tables.push_str(&after.table_report(name, &before));
        Ok(())
    }

    fn check_rows(&self, table: &str, expected: u64) -> Result<()> {
        let actual = self.metrics()?.rows_of(table)?;
        ensure!(
            actual == expected,
            "{table}: expected {expected} rows, got {actual}"
        );
        Ok(())
    }

    fn metrics(&self) -> Result<Metrics> {
        // The last transaction can still be queued for reporting after its reply.
        let mut caught_up = false;
        for _ in 0..100 {
            let text = self
                .http
                .get(&self.url)
                .send()?
                .error_for_status()?
                .text()?;
            let metrics = Metrics::parse(&text)?;
            if metrics.commits == self.calls && metrics.updates == self.calls {
                // A scrape may collect table gauges before the last commit counter.
                // Discard the first matching scrape, then read the settled gauges.
                if !caught_up {
                    caught_up = true;
                    continue;
                }
                ensure!(
                    metrics.storage > 0 && metrics.fuel > 0,
                    "Missing storage or fuel metrics"
                );
                return Ok(metrics);
            }
            sleep(Duration::from_millis(20));
        }
        bail!("Metrics did not reach {} benchmark calls", self.calls)
    }
}
