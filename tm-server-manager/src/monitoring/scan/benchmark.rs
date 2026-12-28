//! Local fixtures only. No timer is installed, so the runner controls every tick.
use super::*;

#[reducer]
fn bench_seed_pages(ctx: &ReducerContext, count: u32, due: bool) {
    let pages = ctx.db.tab_scan_page();
    let start = pages.count() as u32;
    if start == 0 {
        ctx.db.tab_monitoring().insert(MonitoringV1 {
            id: 1,
            parent_id: 1,
            name: "Bench".into(),
            is_template: false,
            status: Running,
            revision: 0,
        });
        ctx.db.tab_monitoring_target().insert(MonitoringTargetV1 {
            id: 1,
            monitoring_id: 1,
            map_id: 1,
            limit: 0,
            interval_seconds: 3600,
            position: 1,
        });
    }
    let next = if due {
        Timestamp::UNIX_EPOCH
    } else {
        ctx.timestamp + Duration::from_secs(3600)
    };
    for i in start..start + count {
        pages.insert(MapScanPageV1 {
            id: 0,
            map_id: 1,
            offset: i * 100,
            interval_seconds: 3600,
            last_success: None,
            last_start: None,
            claimed: Timestamp::UNIX_EPOCH,
            count: 0,
            next,
            failures: 0,
            error: None,
            revision: 0,
            leased_until: Timestamp::UNIX_EPOCH,
        });
    }
}

#[reducer]
fn bench_scan_claim(ctx: &ReducerContext) {
    // Missing account keeps due pages eligible for the next measurement.
    assert!(ctx.map_scan_claim().is_none());
}

#[reducer]
fn bench_ingest(ctx: &ReducerContext, page: u32, revision: u32) -> Result<(), String> {
    let entries: Vec<_> = (0..100)
        .map(|i| Entry {
            player: Uuid::from_u128((page * 100 + i + 1).into()),
            time: 60000 + i - revision,
            timestamp: Timestamp::from_micros_since_unix_epoch(revision.into()),
        })
        .collect();
    ctx.map_scan_ingest(1, &entries)
}

#[reducer]
fn bench_standings(ctx: &ReducerContext, historical: bool) {
    let cutoff = historical.then(|| Timestamp::from_micros_since_unix_epoch(10));
    assert_eq!(ctx.map_standings(1, cutoff).len(), 100);
}
