use anyhow::{Context, Result, bail, ensure};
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

fn receive(ws: &mut WebSocket<TcpStream>) -> Result<Value> {
    loop {
        match ws.read()? {
            Message::Text(body) => return Ok(serde_json::from_str(&body)?),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => bail!("Unexpected WebSocket message: {other:?}"),
        }
    }
}

fn main() -> Result<()> {
    run(env::args_os().nth(1))?;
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
    let wasm = fs::read(target.join("wasm32-unknown-unknown/bench-wasm/tm_server_manager.wasm"))
        .context("Build the benchmark WASM first (see bench/README.md)")?;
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
        receive(&mut ws)?["IdentityToken"].is_object(),
        "Expected identity"
    );
    let mut bench = Bench {
        ws,
        http,
        url: format!("{base}/metrics"),
        calls: 0,
        report: String::from(
            "scenario,calls,rows,seeks,read_B,write_B,update_read_B,update_sent_B,net_rows\n",
        ),
        csv: String::new(),
    };
    bench.csv = format!("{},net_table_B,fuel,us\n", bench.report.trim_end());
    scenarios(&mut bench)?;
    fs::write(target.join("bench.csv"), &bench.csv)?;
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
        b.sample(
            &format!("driver/clear/{size}"),
            1,
            "bench_driver_clear",
            |_| json!([]),
        )?;
    }

    b.call("bench_ingest", json!([0, 0]))?;
    b.sample("records/unchanged", TICKS, "bench_ingest", |_| {
        json!([0, 0])
    })?;
    b.sample("records/improved", TICKS, "bench_ingest", |i| {
        json!([0, i + 1])
    })?;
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
    let reply = receive(&mut b.ws)?;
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
    report: String,
    csv: String,
}

impl Bench {
    fn call(&mut self, reducer: &str, args: Value) -> Result<u64> {
        self.calls += 1;
        self.ws.send(Message::text(
            json!({"CallReducer": {
                "reducer": reducer, "args": args.to_string(), "request_id": self.calls, "flags": 0
            }})
            .to_string(),
        ))?;
        let reply = receive(&mut self.ws)?;
        let tx = &reply["TransactionUpdate"];
        ensure!(
            tx["reducer_call"]["request_id"] == self.calls && tx["status"]["Committed"].is_object(),
            "{reducer} failed: {reply}"
        );
        tx["energy_quanta_used"]["quanta"]
            .as_u64()
            .context("Missing fuel")
    }

    fn sample(
        &mut self,
        name: &str,
        count: u64,
        reducer: &str,
        args: impl Fn(u64) -> Value,
    ) -> Result<()> {
        let before = self.metrics()?;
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
            "{line},{},{fuel},{}\n",
            after.storage - before.storage,
            after.micros - before.micros
        ));
        Ok(())
    }

    fn metrics(&self) -> Result<Metrics> {
        // The last transaction can still be queued for reporting after its reply.
        for _ in 0..100 {
            let text = self
                .http
                .get(&self.url)
                .send()?
                .error_for_status()?
                .text()?;
            let metrics = Metrics::parse(&text)?;
            if metrics.commits == self.calls && metrics.updates == self.calls {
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

#[derive(Default)]
struct Metrics {
    commits: u64,
    updates: u64,
    fuel: u64,
    micros: u64,
    rows: u64,
    seeks: u64,
    read: u64,
    written: u64,
    update_read: u64,
    sent: u64,
    stored_rows: i64,
    storage: i64,
}

impl Metrics {
    // One isolated database. Only bench_* reducers execute inside measured intervals.
    fn parse(text: &str) -> Result<Self> {
        let mut m = Self::default();
        for line in text.lines() {
            let Some((name, rest)) = line.split_once('{') else {
                continue;
            };
            let Some((labels, value)) = rest.split_once("} ") else {
                continue;
            };
            let bench = labels.contains("reducer=\"bench_");
            let reducer = labels.contains("txn_type=\"Reducer\"");
            let update = labels.contains("txn_type=\"Update\"");
            let table = labels.contains("table_name=\"") && !labels.contains("table_name=\"st_");
            match name {
                "spacetime_num_txns_total" if bench && labels.contains("committed=\"true\"") => {
                    if reducer {
                        m.commits += value.parse::<u64>()?;
                    }
                    if update {
                        m.updates += value.parse::<u64>()?;
                    }
                }
                "reducer_wasmtime_fuel_used" if bench => m.fuel += value.parse::<u64>()?,
                "reducer_wasm_time_usec" if bench => m.micros += value.parse::<u64>()?,
                "spacetime_num_rows_scanned_total" if reducer => m.rows = value.parse()?,
                "spacetime_num_index_seeks_total" if reducer => m.seeks = value.parse()?,
                "spacetime_num_bytes_scanned_total" if reducer => m.read = value.parse()?,
                "spacetime_num_bytes_written_total" if reducer => m.written = value.parse()?,
                "spacetime_num_bytes_scanned_total" if update => m.update_read = value.parse()?,
                "spacetime_num_bytes_sent_to_clients_total" if update => m.sent = value.parse()?,
                "spacetime_num_table_rows" if table => m.stored_rows += value.parse::<i64>()?,
                "spacetime_table_size_bytes" if table => m.storage += value.parse::<i64>()?,
                _ => {}
            }
        }
        Ok(m)
    }
}
