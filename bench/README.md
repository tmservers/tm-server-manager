# Monitoring scheduler benchmark

From the workspace root, build the benchmark module and run it with SpacetimeDB
standalone 2.13. Pass the server executable as the first argument or omit it
if `spacetimedb-standalone` is on PATH.

```powershell
cargo build --locked -p tm-server-manager --profile bench-wasm --target wasm32-unknown-unknown --features benchmark
cargo run --locked -p tm-server-manager-bench -- "$HOME/AppData/Local/SpacetimeDB/bin/2.13.0/spacetimedb-standalone.exe"
```

Rebuild the WASM after changing the module. The `bench-wasm` profile uses
release optimizations in a separate directory. Never deploy this fixture build.
The `production` feature excludes the benchmark reducers.

The runner starts an in-memory server on loopback with temporary keys. It uses
one WebSocket, one database and no automatic timer. Each row averages 20 calls
after seeding and one warm-up call. The runner waits for committed transactions
and page counts to appear in the metrics and checks fuel against reducer replies.

The first four samples grow a set of pages scheduled an hour ahead. The last
three keep those 10,000 pages and add overdue pages for a running monitor with
no Nadeo account. This exercises the search for an eligible account without
claiming work or making external requests. The page count includes due pages.

The benchmark reducer calls the scheduler's `map_scan_claim` directly because
the host exposes fuel for reducers but drops procedure execution statistics.
Measurements include the reducer wrapper. They exclude HTTP, completion polling
and the rest of `map_scan_exec`. Rows, index seeks and bytes are database-wide
Reducer counter deltas. Fuel is Wasmtime fuel, and time is host-reported
microseconds. Compare timing only with the same server build and machine.
