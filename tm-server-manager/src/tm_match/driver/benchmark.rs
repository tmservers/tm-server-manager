use super::*;
use crate::{
    raw_server::occupation::TabRawServerOccupationWrite,
    tm_match::{MatchStatus, MatchV1, tab_match},
};
use tm_server_types::{
    config::BuiltInMode,
    event::{
        DriverRecordCheckpoint, DriverRecordLapEnd, DriverRecordPlayer, DriverRecordStart, Event,
        StartRound,
    },
};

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

#[reducer]
fn bench_driver_start(ctx: &ReducerContext) -> Result<(), String> {
    crate::raw_server::bench_server(ctx);
    ctx.db.tab_match().insert(MatchV1 {
        id: 1,
        name: "bench".into(),
        parent_id: 1,
        pre_config: 0,
        config: 0,
        status: MatchStatus::Live,
        auto_provision_server: false,
        open: true,
        template: false,
    });
    ctx.raw_server_occupation_add(NodeHandle::MatchV1(1), 1)?;
    ctx.match_driver_prepare(1, DriverMode::BuiltIn(BuiltInMode::EnduranceV1), "{}");
    match_driver_record(
        ctx,
        1,
        1,
        DriverRecord::Player(DriverRecordPlayer {
            player: 0,
            account_id: Uuid::from_u128(100000).to_string(),
        }),
    )?;
    match_driver_record(
        ctx,
        1,
        2,
        DriverRecord::Event(Event::StartRoundStart(StartRound { count: 1, time: 0 })),
    )?;
    match_driver_record(
        ctx,
        1,
        3,
        DriverRecord::Start(DriverRecordStart { player: 0, time: 0 }),
    )
}

#[reducer]
fn bench_driver_pass(ctx: &ReducerContext, index: u16) -> Result<(), String> {
    let race_time = (u32::from(index) + 1) * 1000;
    let record = if index % 10 == 9 {
        DriverRecord::LapEnd(DriverRecordLapEnd {
            player: 0,
            index,
            race_time,
            lap_length: 10,
        })
    } else {
        DriverRecord::Checkpoint(DriverRecordCheckpoint {
            player: 0,
            index,
            race_time,
        })
    };
    match_driver_record(ctx, 1, 4 + u32::from(index), record)
}

#[reducer]
fn bench_driver_verify(ctx: &ReducerContext, passes: u32) {
    let driver = ctx.match_driver(1).unwrap();
    assert_eq!(driver.state, MatchDriverState::Running);
    assert_eq!(driver.last_seq, 3 + passes);
    assert_eq!(
        ctx.db.tab_match_race_lap().count(),
        u64::from(passes.div_ceil(10))
    );
}

#[reducer]
fn bench_driver_prepare_replay(ctx: &ReducerContext) -> Result<(), String> {
    for index in 20..1000 {
        bench_driver_pass(ctx, index)?;
    }
    bench_driver_verify(ctx, 1000);
    EMULATIONS.with(|cache| cache.borrow_mut().clear());
    Ok(())
}
