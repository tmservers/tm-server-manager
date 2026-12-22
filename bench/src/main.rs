use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    env, fs,
    net::{TcpListener, TcpStream},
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
    let wasm = fs::read("target/wasm32-unknown-unknown/bench-wasm/tm_server_manager.wasm")
        .context("Build the benchmark WASM first (see bench/README.md)")?;
    let binary = env::args_os()
        .nth(1)
        .unwrap_or_else(|| "spacetimedb-standalone".into());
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
    monitoring(&http, &base, ws)
}

fn monitoring(http: &Client, base: &str, mut ws: WebSocket<TcpStream>) -> Result<()> {
    let mut seq = 0;
    let mut call = |reducer: &str, args: Value| -> Result<u64> {
        seq += 1;
        ws.send(Message::text(
            json!({"CallReducer": {
                "reducer": reducer, "args": args.to_string(), "request_id": seq, "flags": 0
            }})
            .to_string(),
        ))?;
        let reply = receive(&mut ws)?;
        let tx = &reply["TransactionUpdate"];
        ensure!(
            tx["reducer_call"]["request_id"] == seq && tx["status"]["Committed"].is_object(),
            "{reducer} failed: {reply}"
        );
        tx["energy_quanta_used"]["quanta"]
            .as_u64()
            .context("Missing fuel")
    };

    println!("map_scan_claim, per tick ({TICKS} ticks per sample)");
    println!("  pages   due       fuel     rows    seeks   read B  write B       us");
    let (mut pages, mut claims) = (0, 0);
    for (total, due) in [
        (10, 0),
        (100, 0),
        (1000, 0),
        (10000, 0),
        (10001, 1),
        (10010, 10),
        (10100, 100),
    ] {
        call("bench_seed_pages", json!([total - pages, due > 0]))?;
        pages = total;
        call(CLAIM, json!([]))?;
        claims += 1;
        let before = snapshot(http, base, claims, pages)?;
        let mut fuel = 0;
        for _ in 0..TICKS {
            fuel += call(CLAIM, json!([]))?;
        }
        claims += TICKS;
        let after = snapshot(http, base, claims, pages)?;
        ensure!(
            after[0] - before[0] == fuel,
            "Fuel and transaction replies disagree"
        );
        print!("{pages:7} {due:5}");
        for (end, start) in after.into_iter().zip(before) {
            print!(" {:8.1}", (end - start) as f64 / TICKS as f64);
        }
        println!();
    }
    Ok(())
}

// The standalone host publishes transaction counters asynchronously.
fn snapshot(http: &Client, base: &str, claims: u64, pages: u64) -> Result<[u64; 6]> {
    let reducer = format!("reducer=\"{CLAIM}\"");
    for _ in 0..100 {
        let text = http
            .get(format!("{base}/metrics"))
            .send()?
            .error_for_status()?
            .text()?;
        let metric = |name: &str, labels: &[&str]| {
            text.lines()
                .find(|line| line.starts_with(name) && labels.iter().all(|l| line.contains(l)))
                .and_then(|line| line.split_once(' '))
                .and_then(|(_, n)| n.parse::<u64>().ok())
        };
        let work = "txn_type=\"Reducer\"";
        if metric(
            "spacetime_num_txns_total{",
            &[work, &reducer, "committed=\"true\""],
        ) == Some(claims)
            && metric(
                "spacetime_num_table_rows{",
                &["table_name=\"tab_scan_page\""],
            ) == Some(pages)
        {
            let read = |name: &str, label: &str| {
                metric(name, &[label]).with_context(|| format!("Missing {name} {label}"))
            };
            return Ok([
                read("reducer_wasmtime_fuel_used{", &reducer)?,
                read("spacetime_num_rows_scanned_total{", work)?,
                read("spacetime_num_index_seeks_total{", work)?,
                read("spacetime_num_bytes_scanned_total{", work)?,
                read("spacetime_num_bytes_written_total{", work)?,
                read("reducer_wasm_time_usec{", &reducer)?,
            ]);
        }
        sleep(Duration::from_millis(20));
    }
    bail!("Metrics did not reach {claims} claims and {pages} pages")
}
