use super::*;
use crate::{
    competition::connection::{
        ConnectionKind, ConnectionWrite, TabConnection,
        data::{ConnectionDataV2, ConnectionDataWrite},
    },
    leaderboard::{LeaderboardStatus, LeaderboardV3, leaderboard_evaluate, tab_leaderboard_v3},
    pipeline::{LbEntryKind, bench_steps, context::LbContext},
};

#[reducer]
fn bench_seed_completions(ctx: &ReducerContext) {
    for id in 1..=1002 {
        ctx.leaderboard_set_manual(id, 1);
        let mut row = ctx.db.tab_completion().id().find(id).unwrap();
        row.requested = Some(ctx.timestamp);
        row.cutoff = Some(ctx.timestamp);
        row.finalized_at = (id <= 1000).then_some(ctx.timestamp);
        row.save(ctx);
    }
}

#[reducer]
fn bench_pending_ids(ctx: &ReducerContext, expected: u32) {
    assert_eq!(pending_ids(ctx).len(), expected as usize);
}

/// Two finalized boards of the same 1000 players in different orders, none by score,
/// and the boards on top of them.
#[reducer]
fn bench_seed_pipeline(ctx: &ReducerContext) -> Result<(), String> {
    use NodeHandle::LeaderboardV1 as board;
    for (id, step) in [(1, 7), (2, 3)] {
        let entries = (0..1000u16)
            .map(|index| {
                let user = (index * step + 500) % 1000 + 1;
                let mut entry =
                    LbEntry::new(user.into(), LbEntryKind::Standing, index + 1, board(id))
                        .set_score(1001 - i32::from(user));
                entry.team_id = u32::from(user - 1) % 100 + 1;
                entry
            })
            .collect();
        ctx.db
            .tab_final_result()
            .insert(LeaderboardFinalResultV1 { id, entries });
    }
    let [sort, merge, teams, script] = bench_steps();
    for (id, step, sources) in [
        (2001, sort.clone(), &[1][..]),
        (2002, merge.clone(), &[1, 2]),
        (2003, teams, &[1]),
        (2004, script, &[1]),
        (2005, sort, &[2002]),
        // Both inputs need board 2002.
        (2006, merge, &[2002, 2005]),
    ] {
        ctx.db.tab_leaderboard_v3().insert(LeaderboardV3 {
            id,
            name: "bench".into(),
            settings: vec![step],
            parent_id: 1,
            template: false,
            status: LeaderboardStatus::Configured,
        });
        for &source in sources {
            let link = ctx.connection_insert(TabConnection::for_test(
                board(source),
                board(id),
                ConnectionKind::Data,
            ))?;
            ctx.connection_data_insert(ConnectionDataV2::new(link.id, 1))?;
        }
    }
    Ok(())
}

#[reducer]
fn bench_pipeline(ctx: &ReducerContext, id: u32, rows: u32, first_score: i32) {
    let cx = LbContext::new(ctx, NodeHandle::LeaderboardV1(id));
    let entries = leaderboard_evaluate(&cx, id).unwrap();
    assert_eq!(entries.len(), rows as usize);
    assert_eq!(entries[0].score, first_score);
}
