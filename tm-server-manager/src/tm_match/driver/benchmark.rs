use super::*;
use crate::{
    raw_server::occupation::TabRawServerOccupationWrite,
    tm_match::{MatchStatus, MatchV1, tab_match},
};
use tm_mode_driver::{DriverLimits, RecordingDriver};
use tm_mode_driver_sim::events::{InputLog, Race};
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
    bench_driver_forget(ctx);
    Ok(())
}

/// Like a restart of the module, the next record replays the match from its log.
#[reducer]
fn bench_driver_forget(_ctx: &ReducerContext) {
    EMULATIONS.with(|cache| cache.borrow_mut().clear());
}

thread_local! {
    /// The records of the match `bench_driver_load` wrote.
    static RECORDS: RefCell<Vec<DriverRecord>> = RefCell::default();
}

/// Records a map of `players` with `races` each like its bridge does. The runner streams
/// the records one by one, from the first of a race on.
#[reducer]
fn bench_driver_load(
    ctx: &ReducerContext,
    mode: BuiltInMode,
    settings: String,
    players: u32,
    races: u32,
) -> Result<(), String> {
    let accounts: Vec<String> = (1..=players)
        .map(|i| Uuid::from_u128(u128::from(100_000 + i)).to_string())
        .collect();
    let accounts: Vec<&str> = accounts.iter().map(String::as_str).collect();
    // Only the last race of a player reaches the finish.
    let driven: Vec<(&str, Race)> = (1..=races)
        .flat_map(|race| accounts.iter().zip(0..).map(move |(a, i)| (*a, race, i)))
        .map(|(account, race, i)| {
            let times = [10_000 + i, 20_000 + i, 30_000 + i];
            if race == races {
                (account, Race::finish(&times))
            } else {
                (account, Race::dnf(&times[..1]))
            }
        })
        .collect();
    let mut log = InputLog::new(&settings);
    log.players(&accounts).match_start().map_start("bench");
    log.round(&driven).delivered().delivered();

    let source = tm_mode_driver_builtin::builtin(mode);
    let mut bridge = RecordingDriver::start(source.as_ref(), &settings, DriverLimits::default())
        .map_err(|e| e.to_string())?;
    let mut records = Vec::new();
    for input in &log.inputs {
        records.extend(bridge.apply(input).map_err(|e| e.to_string())?.0);
    }
    ctx.match_driver_prepare(1, DriverMode::BuiltIn(mode), &settings);
    let setup = records
        .iter()
        .position(|r| matches!(r, DriverRecord::Player(_)))
        .ok_or("Nobody races")?;
    RECORDS.with(|all| all.replace(records));
    (1..=setup as u32).try_for_each(|seq| bench_driver_stream(ctx, seq))
}

#[reducer]
fn bench_driver_stream(ctx: &ReducerContext, seq: u32) -> Result<(), String> {
    let record = RECORDS.with(|all| all.borrow().get(seq as usize - 1).cloned());
    match_driver_record(ctx, 1, seq, record.ok_or("The match has no more records")?)
}

/// The whole match was streamed and the manager agrees with the digest of its bridge.
#[reducer]
fn bench_driver_verify_match(ctx: &ReducerContext, players: u32, races: u32) {
    let driver = ctx.match_driver(1).unwrap();
    assert_eq!(driver.state, MatchDriverState::Running);
    assert_eq!(
        driver.last_seq as usize,
        RECORDS.with(|all| all.borrow().len())
    );
    assert_eq!(ctx.match_driver_standings(1).len(), players as usize);
    assert_eq!(
        ctx.db.tab_match_race_lap().count(),
        u64::from(players * races)
    );
}
