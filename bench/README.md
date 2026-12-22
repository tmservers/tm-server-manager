# Module benchmarks

Run from the workspace root with SpacetimeDB standalone 2.13.0. The runner rebuilds
the benchmark WASM automatically. The `bench-wasm` profile uses release
optimizations in a separate directory. Never deploy this fixture build.
The `production` feature excludes the benchmark reducers.

```powershell
$env:SPACETIMEDB_STANDALONE = "$HOME/AppData/Local/SpacetimeDB/bin/2.13.0/spacetimedb-standalone.exe"
cargo test --locked -p tm-server-manager-bench -- --ignored --nocapture
```

The test is opt-in because it requires the server executable. Pass its path
with the environment variable above or place `spacetimedb-standalone` on PATH.
To measure without comparing snapshots, run
`cargo run --locked -p tm-server-manager-bench -- "$env:SPACETIMEDB_STANDALONE"`.

## Reading results

Each CSV row reports totals. Divide by `calls` to compare individual operations.
The runner waits for committed reducer and update counters before sampling.
It checks that Wasmtime fuel matches the sum of the transaction replies.

| Columns | Meaning |
| --- | --- |
| rows, seeks, read_B, write_B | Rows scanned, index seeks and bytes scanned and written by the Reducer workload |
| update_read_B, update_sent_B | Incremental subscription bytes scanned and sent, excluding initial sync, transport overhead and other message classes |
| net_rows | Change in non-system row counts, including materialized views |
| net_table_B | Change in reported non-system table size at page granularity. Deleting rows can leave allocated pages in place. |
| request_B, response_B | WebSocket JSON bytes for measured calls and replies, excluding framing, control traffic and compression |
| initial_B | Initial subscription reply bytes of the subscribers added before the sample |
| fuel, us | WASM fuel and host-reported microseconds for benchmark reducers |
| est_TeV_per_M_calls | Estimated Maincloud energy for a million calls, see below |

See `target/bench-tables.csv` for row and allocation changes per table and
sample. Allocated bytes per row includes empty page space. Initial setup is
excluded. These gauges do not break out index keys or blob storage.

Git tracks the stable columns through the [insta snapshot](src/snapshots/tm_server_manager_bench__resource_costs.snap).
Review changes with `cargo insta review` after a local test. Commit intended
cost changes alongside the code. The test checks improvements as well as regressions.
Use `git log -p -- bench/src/snapshots` to see the history.

The [CI workflow](../.github/workflows/benchmarks.yml) runs on pull requests,
main pushes and manual dispatch. It never accepts changes. Each completed
measurement writes `target/bench.csv` before the snapshot assertion. CI uploads
this file as a per-commit artifact, subject to repository retention. It includes
fuel, elapsed time and allocated bytes, which can vary with compiler output,
hashing, machine load and page reuse.

## Energy estimate

`est_TeV_per_M_calls` is an estimate, not a bill. It multiplies the measured
counters with rates derived from the
[SpacetimeDB pricing page](https://spacetimedb.com/pricing) (read on 2026-12-22),
which lists what the 100,000 TeV of the Pro plan are worth:

| Resource | Worth 100,000 TeV | Rate | Counter |
| --- | ---: | ---: | --- |
| Bytes scanned | 5 TB | 20 TeV/GB | read_B + update_read_B |
| Bytes written | 1 TB | 100 TeV/GB | write_B |
| Index seeks | 250 billion | 0.4 TeV/million | seeks |
| CPU instructions | 200 trillion | 0.5 TeV/billion | fuel |
| Egress | 500 GB | 200 TeV/GB | update_sent_B |

Usage beyond the plan costs $1 per 2,592 TeV. Wasmtime fuel only approximates
CPU instructions. Replies to the caller, initial subscriptions, transport
overhead and table storage (about 2,592 TeV per GB and month) are not included.
Update the rates in `Metrics::energy_since` when the page changes.

## Scenarios

All samples share an isolated in-memory server, one calling WebSocket and no external
API calls. Setup and the initial subscription are outside the measured intervals.

- `claim/total/due` calls the real page selector. Due pages share a monitor
  without an account, so each call examines the same backlog. The host drops
  procedure execution statistics, so this measures a reducer wrapper around
  `map_scan_claim`, excluding HTTP and completion checks.
- `pending` collects waiting leaderboard IDs before and after seeding 1,000
  completed boards and two waiting boards. Publication runs separately in production.
- `driver/log` and `driver/clear` isolate bulk log insertion and deletion.
  The other driver samples run the live endurance record handler with one
  player and ten passes per lap. After 100 laps the fixture clears the replay
  cache and compares the first pass with the following warm pass.
- `driver/round` and `driver/restarts` stream a match written with the inputs of
  `tm-mode-driver/sim`, one record per call: a round of 64 players, and a time
  attack map one player restarts 99 times. Both compare a record with a warm
  replay to the same record after the cache is gone. The digest of the simulated
  bridge has to match the standings of the manager.
- `pipeline` evaluates leaderboards over two finalized boards of the same 1,000
  players: sorting, merging, team totals, a Rhai loop, a board on top of a merged
  one, and a board whose two inputs share that merged one.
- `records` ingests 100 players per call. It repeats identical records, improves
  every time, then adds fresh players while 0, 1, 10 and 100 clients subscribe to
  `users`. The clients use BSATN like the SDKs. In JSON the size of a row depends on
  the digits of its ids, which vary between runs.
- `standings` reads the same 100 players after 21 observations each, using
  the current standings and a historical cutoff.
