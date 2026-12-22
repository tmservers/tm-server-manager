use super::*;
use tm_server_types::event::DriverRecordCheckpoint;

#[reducer]
fn bench_driver_log(ctx: &ReducerContext, count: u32) {
    for seq in 1..=count {
        ctx.db.tab_match_driver_record().insert(MatchDriverRecord {
            id: 0,
            match_id: 1,
            seq,
            record: DriverRecord::Checkpoint(DriverRecordCheckpoint {
                player: 1,
                race_time: seq * 1000,
                index: (seq - 1) as u16,
            }),
        });
    }
}

#[reducer]
fn bench_driver_clear(ctx: &ReducerContext) {
    ctx.match_driver_clear(1);
}
