use super::*;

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
