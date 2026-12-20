//! An absent completion row preserves automatic graph resolution for existing leaderboards.
//! Only a manual finish stores output. This also freezes non-historical inputs and scripts.
use super::*;
use crate::monitoring::{self, scan};
use spacetimedb::Timestamp;

#[derive(Clone, SpacetimeType, PartialEq, Eq, PartialOrd, Ord)]
struct RequiredScan {
    map_id: u32,
    limit: u32,
}

#[derive(Clone)]
#[table(accessor=tab_completion,vis_private)]
pub(crate) struct Completion {
    #[primary_key]
    id: u32,
    #[index(hash)]
    competition_id: u32,
    cutoff: Option<Timestamp>,
    requested: Option<Timestamp>,
    finalized_at: Option<Timestamp>,
    required: Vec<RequiredScan>,
    error: Option<String>,
}
#[table(accessor=tab_final_result,vis_private)]
struct FinalResult {
    #[primary_key]
    id: u32,
    entries: Vec<LbEntry>,
}

#[view(accessor=competition_leaderboard_completions,public)]
fn competition_leaderboard_completions(
    ctx: &AnonymousViewContext,
    competition_id: u32,
) -> Vec<Completion> {
    ctx.db
        .tab_completion()
        .competition_id()
        .filter(competition_id)
        .collect()
}

pub(crate) fn result(ctx: &impl CtxDbRead, id: u32) -> Option<Vec<LbEntry>> {
    ctx.db_read_only()
        .tab_final_result()
        .id()
        .find(id)
        .map(|row| row.entries)
}
pub(crate) fn finished(ctx: &impl CtxDbRead, id: u32) -> Option<bool> {
    ctx.db_read_only()
        .tab_completion()
        .id()
        .find(id)
        .map(|r| r.finalized_at.is_some())
}
pub(crate) fn ensure_editable(ctx: &impl CtxDbRead, node: NodeHandle) -> Result<(), String> {
    if let NodeHandle::LeaderboardV1(id) = node
        && ctx
            .db_read_only()
            .tab_completion()
            .id()
            .find(id)
            .is_some_and(|r| r.cutoff.is_some())
    {
        return Err("Leaderboard finalization has started".into());
    }
    Ok(())
}
pub(crate) fn manual(ctx: &impl spacetimedb::CtxDbWrite, id: u32, competition_id: u32) {
    if finished(ctx, id).is_none() {
        ctx.db().tab_completion().insert(Completion {
            id,
            competition_id,
            cutoff: None,
            requested: None,
            finalized_at: None,
            required: vec![],
            error: None,
        });
    }
}
fn authorize(ctx: &ReducerContext, id: u32) -> Result<LeaderboardV3, String> {
    let lb = ctx.leaderboard_find(id)?;
    ctx.auth_builder(lb.parent_id)
        .permission(CompetitionPermissionsV1::LEADERBOARD_FINISH)
        .authorize()?;
    Ok(lb)
}
#[reducer]
pub(crate) fn leaderboard_manual_completion(
    ctx: &ReducerContext,
    id: u32,
    enabled: bool,
) -> Result<(), String> {
    let lb = authorize(ctx, id)?;
    if lb.is_configured() {
        return Err("Set the completion mode before configuring the leaderboard".into());
    }
    if !enabled {
        use crate::competition::connection::ConnectionRead;
        if ctx
            .connection_origins_of(NodeHandle::LeaderboardV1(id))
            .any(|c| c.is_action())
        {
            return Err("Remove the finish action first".into());
        }
    }
    if enabled {
        manual(ctx, id, lb.parent_id)
    } else {
        ctx.db.tab_completion().id().delete(id);
    }
    Ok(())
}

#[reducer]
pub(crate) fn leaderboard_finish(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    authorize(ctx, id)?;
    begin(ctx, id, ctx.timestamp)
}

/// Trace the real data resolution path, including nested competitions and scripts.
fn evaluate(
    ctx: &ReducerContext,
    id: u32,
    cutoff: Timestamp,
) -> Result<(Vec<LbEntry>, Vec<RequiredScan>), String> {
    let mut cx = LbContext::new(ctx, NodeHandle::LeaderboardV1(id));
    cx.cutoff = Some(cutoff);
    let entries = leaderboard_evaluate(&cx, id)?;
    let mut scans = Vec::new();
    for &monitor in cx.monitors.borrow().iter() {
        for target in monitoring::targets(ctx, monitor) {
            scans.push(RequiredScan {
                map_id: target.map_id,
                limit: target.limit,
            });
        }
    }
    scans.sort_unstable();
    scans.dedup();
    Ok((entries, scans))
}

pub(crate) fn begin(ctx: &ReducerContext, id: u32, cutoff: Timestamp) -> Result<(), String> {
    let lb = ctx.leaderboard_find(id)?;
    if !lb.is_configured() || lb.template || ctx.competition_find(lb.parent_id)?.is_template() {
        return Err("Configure a live leaderboard first".into());
    }
    let mut row = ctx
        .db
        .tab_completion()
        .id()
        .find(id)
        .ok_or("Enable manual completion first")?;
    if row.finalized_at.is_some() {
        return Err("Already finalized".into());
    }
    let cutoff = *row.cutoff.get_or_insert(cutoff);
    let (_, scans) = evaluate(ctx, id, cutoff)?;
    row.required = scans;
    row.requested = Some(ctx.timestamp);
    row.error = None;
    for s in &row.required {
        scan::request(ctx, s.map_id, s.limit);
    }
    let row = ctx.db.tab_completion().id().update(row);
    if row.required.is_empty() {
        publish(ctx, row)?;
    }
    Ok(())
}

fn publish(ctx: &ReducerContext, mut row: Completion) -> Result<(), String> {
    let (entries, scans) = evaluate(ctx, row.id, row.cutoff.ok_or("No pending completion")?)?;
    if scans != row.required {
        return Err("Monitoring inputs changed. Retry the final scan before publishing.".into());
    }
    ctx.db.tab_final_result().try_insert(FinalResult {
        id: row.id,
        entries,
    })?;
    row.finalized_at = Some(ctx.timestamp);
    row.error = None;
    let node = NodeHandle::LeaderboardV1(row.id);
    ctx.db.tab_completion().id().update(row);
    internal_graph_resolution_node_finished(ctx, node)
}

/// Explicit override for unavailable accounts, stopped monitoring or failed scans.
#[reducer]
pub(crate) fn leaderboard_accept_available(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    authorize(ctx, id)?;
    let row = ctx
        .db
        .tab_completion()
        .id()
        .find(id)
        .ok_or("No manual completion")?;
    if row.finalized_at.is_some() || row.cutoff.is_none() {
        return Err("No pending completion".into());
    }
    publish(ctx, row)
}

pub(crate) fn poll(ctx: &mut ProcedureContext) {
    let pending = ctx.with_tx(|tx| {
        tx.db
            .tab_completion()
            .iter()
            .filter(|r| r.requested.is_some() && r.finalized_at.is_none() && r.error.is_none())
            .map(|r| r.id)
            .collect::<Vec<_>>()
    });
    for id in pending {
        let outcome = ctx.try_with_tx(|tx| {
            let Some(row) = tx.db.tab_completion().id().find(id) else {
                return Ok(());
            };
            if let Some(since) = row.requested
                && row.finalized_at.is_none()
                && row
                    .required
                    .iter()
                    .all(|s| scan::refreshed(tx, s.map_id, s.limit, since))
            {
                publish(tx, row)?;
            }
            Ok::<_, String>(())
        });
        if let Err(error) = outcome {
            ctx.with_tx(|tx| {
                if let Some(mut row) = tx.db.tab_completion().id().find(id)
                    && row.finalized_at.is_none()
                {
                    row.error = Some(error.clone());
                    tx.db.tab_completion().id().update(row);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        competition::connection::{self, ConnectionKind, ConnectionRead},
        record::{MapRecordV1, tab_map_record},
        schedule::{self, ScheduleRead},
        test_world::{COMPETITION, World},
    };
    fn manual_board(w: &World) -> NodeHandle {
        w.as_owner(|ctx| {
            leaderboard_create(ctx, "Final".into(), COMPETITION, Vec2::ZERO, 0, false)?;
            let id = ctx
                .leaderboards_with_competition(COMPETITION)
                .next()
                .unwrap()
                .id;
            leaderboard_manual_completion(ctx, id, true)?;
            leaderboard_configured(ctx, id)?;
            let node = NodeHandle::LeaderboardV1(id);
            assert!(!ctx.node_is_finished(node));
            Ok(node)
        })
    }

    #[test]
    fn published_cutoff_survives_late_discovery() {
        let w = World::new();
        let monitor = NodeHandle::MonitoringV1(crate::monitoring::tests::setup(&w, 100, 60));
        let board = manual_board(&w);
        w.feed(board, monitor, vec![]);
        w.as_owner(|ctx| {
            let first = ctx.node_resolve_output_data(monitor)?[0];
            let cutoff = first.timestamp.unwrap();
            let add = |time, timestamp| {
                ctx.db.tab_map_record().insert(MapRecordV1 {
                    map_id: first.map_id,
                    user_id: first.user_id,
                    time,
                    timestamp,
                });
            };
            add(51000, cutoff + std::time::Duration::from_secs(1));
            begin(ctx, board.id(), cutoff)?;
            assert!(!ctx.node_is_finished(board));
            leaderboard_accept_available(ctx, board.id())?;
            assert!(ctx.node_is_finished(board));
            add(52000, cutoff - std::time::Duration::from_secs(1));
            assert_eq!(ctx.node_resolve_output_data(board)?[0].time, 53145);
            assert_eq!(ctx.node_resolve_output_data(monitor)?[0].time, 51000);
            Ok(())
        });
    }

    #[test]
    fn schedule_finishes_manual_leaderboard() {
        let w = World::new();
        let board = manual_board(&w);
        let source = w.as_owner(|ctx| {
            schedule::schedule_create(ctx, "Deadline".into(), COMPETITION, Vec2::ZERO, 0, false)?;
            let id = ctx
                .schedules_with_competition(COMPETITION)
                .next()
                .unwrap()
                .id;
            schedule::schedule_configured(ctx, id)?;
            Ok(NodeHandle::ScheduleV1(id))
        });
        let mut procedure = w.test.procedure_context(World::owner_auth());
        connection::connection_create(&mut procedure, source, board, ConnectionKind::Action)
            .unwrap();
        w.as_owner(|ctx| {
            let id = ctx.connection_origins_of(board).next().unwrap().id;
            connection::connection_configured(ctx, id)?;
            schedule::schedule_manual_run(ctx, source.id())?;
            assert!(ctx.node_is_finished(board));
            Ok(())
        });
    }
}
