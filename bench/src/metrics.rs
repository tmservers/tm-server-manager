use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Table {
    pub rows: u64,
    pub bytes: u64,
}

#[derive(Default)]
pub struct Metrics {
    pub commits: u64,
    pub updates: u64,
    pub fuel: u64,
    pub micros: u64,
    pub rows: u64,
    pub seeks: u64,
    pub read: u64,
    pub written: u64,
    pub update_read: u64,
    pub sent: u64,
    pub stored_rows: i64,
    pub storage: i64,
    pub tables: BTreeMap<String, Table>,
}

impl Metrics {
    pub fn rows_of(&self, table: &str) -> Result<u64> {
        let table = self
            .tables
            .get(table)
            .with_context(|| format!("Missing table {table}"))?;
        Ok(table.rows)
    }

    /// Estimated Maincloud energy in electronvolts, without table storage. The rates divide
    /// the credit of a plan by its equivalents on https://spacetimedb.com/pricing (2026-12-22).
    pub fn energy_since(&self, before: &Self) -> f64 {
        let used = |counter: fn(&Self) -> u64| (counter(self) - counter(before)) as f64;
        used(|m| m.read + m.update_read) * 20_000.0
            + used(|m| m.written) * 100_000.0
            + used(|m| m.seeks) * 400_000.0
            // Wasmtime fuel stands in for CPU instructions.
            + used(|m| m.fuel) * 500.0
            + used(|m| m.sent) * 200_000.0
    }

    pub fn table_report(&self, scenario: &str, before: &Self) -> String {
        let mut csv = String::new();
        for (name, t) in &self.tables {
            let old = before.tables.get(name);
            let rows = t.rows as i64 - old.map_or(0, |v| v.rows as i64);
            let bytes = t.bytes as i64 - old.map_or(0, |v| v.bytes as i64);
            if rows != 0 || bytes != 0 {
                let average = t
                    .bytes
                    .checked_div(t.rows)
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                csv.push_str(&format!(
                    "{scenario},{name},{},{},{average},{rows},{bytes}\n",
                    t.rows, t.bytes
                ));
            }
        }
        csv
    }

    // One isolated database. Only bench_* reducers execute inside measured intervals.
    pub fn parse(text: &str) -> Result<Self> {
        let mut m = Self::default();
        let mut required = BTreeMap::new();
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
            let n = || {
                value
                    .parse::<u64>()
                    .with_context(|| format!("Invalid {name}"))
            };
            let key = match name {
                "spacetime_num_txns_total" if bench && labels.contains("committed=\"true\"") => {
                    if reducer {
                        m.commits += n()?;
                    }
                    if update {
                        m.updates += n()?;
                    }
                    continue;
                }
                "reducer_wasmtime_fuel_used" if bench => "fuel",
                "reducer_wasm_time_usec" if bench => "micros",
                "spacetime_num_rows_scanned_total" if reducer => "rows",
                "spacetime_num_index_seeks_total" if reducer => "seeks",
                "spacetime_num_bytes_scanned_total" if reducer => "read",
                "spacetime_num_bytes_written_total" if reducer => "written",
                "spacetime_num_bytes_scanned_total" if update => "update_read",
                "spacetime_num_bytes_sent_to_clients_total" if update => "sent",
                "spacetime_num_table_rows" | "spacetime_table_size_bytes" => {
                    let table = labels
                        .split_once("table_name=\"")
                        .and_then(|(_, s)| s.split_once('"'))
                        .context("Missing table name")?
                        .0;
                    if table.starts_with("st_") {
                        continue;
                    }
                    let t = m.tables.entry(table.to_owned()).or_default();
                    if name == "spacetime_num_table_rows" {
                        t.rows = n()?;
                    } else {
                        t.bytes = n()?;
                    }
                    continue;
                }
                _ => continue,
            };
            ensure!(
                bench || !required.contains_key(key),
                "Duplicate {key} counter"
            );
            *required.entry(key).or_insert(0u64) += n()?;
        }
        let get = |key| {
            required
                .get(key)
                .copied()
                .with_context(|| format!("Missing {key} counter"))
        };
        m.rows = get("rows")?;
        m.seeks = get("seeks")?;
        m.read = get("read")?;
        m.written = get("written")?;
        m.sent = get("sent")?;
        m.update_read = get("update_read")?;
        m.fuel = get("fuel")?;
        m.micros = get("micros")?;
        m.storage = m.tables.values().map(|t| t.bytes as i64).sum();
        m.stored_rows = m.tables.values().map(|t| t.rows as i64).sum();
        Ok(m)
    }
}

#[test]
fn missing_is_not_zero() {
    let input = r#"spacetime_num_rows_scanned_total{txn_type="Reducer"} 0
spacetime_num_index_seeks_total{txn_type="Reducer"} 1
spacetime_num_bytes_scanned_total{txn_type="Reducer"} 0
spacetime_num_bytes_written_total{txn_type="Reducer"} 0
spacetime_num_bytes_scanned_total{txn_type="Update"} 2
spacetime_num_bytes_sent_to_clients_total{txn_type="Update"} 0
reducer_wasmtime_fuel_used{reducer="bench_a"} 3
reducer_wasm_time_usec{reducer="bench_a"} 2"#;
    let m = Metrics::parse(input).unwrap();
    assert_eq!((m.rows, m.seeks, m.update_read, m.sent), (0, 1, 2, 0));
    assert!(Metrics::parse(&input.replace("sent_to_clients", "other")).is_err());
    assert!(Metrics::parse(&input.replace(" 1", " NaN")).is_err());
}

#[test]
fn only_committed_benchmark_calls_and_module_tables_count() {
    let input = r#"spacetime_num_rows_scanned_total{txn_type="Reducer"} 0
spacetime_num_index_seeks_total{txn_type="Reducer"} 0
spacetime_num_bytes_scanned_total{txn_type="Reducer"} 0
spacetime_num_bytes_written_total{txn_type="Reducer"} 0
spacetime_num_bytes_scanned_total{txn_type="Update"} 0
spacetime_num_bytes_sent_to_clients_total{txn_type="Update"} 0
reducer_wasmtime_fuel_used{reducer="bench_a"} 3
reducer_wasmtime_fuel_used{reducer="bench_b"} 4
reducer_wasmtime_fuel_used{reducer="client_connected"} 100
reducer_wasm_time_usec{reducer="bench_a"} 2
spacetime_num_txns_total{committed="true",reducer="bench_a",txn_type="Reducer"} 5
spacetime_num_txns_total{committed="false",reducer="bench_a",txn_type="Reducer"} 1
spacetime_num_txns_total{committed="true",reducer="client_connected",txn_type="Reducer"} 1
spacetime_num_txns_total{committed="true",reducer="bench_a",txn_type="Update"} 6
spacetime_num_table_rows{table_name="users"} 2
spacetime_table_size_bytes{table_name="users"} 100
spacetime_num_table_rows{table_name="st_table"} 50"#;
    let m = Metrics::parse(input).unwrap();
    assert_eq!((m.fuel, m.commits, m.updates), (7, 5, 6));
    assert_eq!((m.stored_rows, m.storage), (2, 100));
    assert_eq!(m.rows_of("users").unwrap(), 2);
    assert!(m.rows_of("st_table").is_err());
    assert_eq!(
        m.table_report("a", &Metrics::default()),
        "a,users,2,100,50,2,100\n"
    );
    let doubled = input.to_owned() + "\nspacetime_num_rows_scanned_total{txn_type=\"Reducer\"} 1";
    assert!(Metrics::parse(&doubled).is_err());
}

#[test]
fn energy_matches_the_equivalents_of_the_pro_credit() {
    // 5 TB scanned, 1 TB written, 250 billion seeks, 200 trillion instructions and
    // 500 GB sent are worth 100,000 TeV each.
    let used = Metrics {
        read: 5_000_000_000_000,
        written: 1_000_000_000_000,
        seeks: 250_000_000_000,
        fuel: 200_000_000_000_000,
        sent: 500_000_000_000,
        ..Metrics::default()
    };
    assert_eq!(used.energy_since(&Metrics::default()), 5.0 * 1e5 * 1e12);
}
