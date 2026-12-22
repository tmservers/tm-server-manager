//! An absent completion row preserves automatic graph resolution for existing leaderboards.
//! Only a manual finish stores output. This also freezes non-historical inputs and scripts.
use super::*;
use crate::monitoring::{
    MonitoringRead,
    scan::{MapScanRead, MapScanUpdate},
};
use spacetimedb::Timestamp;

#[derive(Clone, SpacetimeType, PartialEq, Eq, PartialOrd, Ord)]
struct LeaderboardScanRequirementV1 {
    monitoring_id: u32,
    map_id: u32,
    limit: u32,
}

#[derive(Clone)]
#[table(accessor=tab_completion,vis_private)]
pub(crate) struct LeaderboardCompletionV1 {
    #[primary_key]
    id: u32,
    #[index(hash)]
    competition_id: u32,
    cutoff: Option<Timestamp>,
    requested: Option<Timestamp>,
    finalized_at: Option<Timestamp>,
    required: Vec<LeaderboardScanRequirementV1>,
    error: Option<String>,
}

// Keep only the IDs needed by the dispatcher. Completion rows own the scan requirements.
#[table(accessor=tab_leaderboard_pending,vis_private)]
struct LeaderboardPendingV1 {
    #[primary_key]
    id: u32,
}

impl LeaderboardCompletionV1 {
    fn pending_since(&self) -> Option<Timestamp> {
        self.requested
            .filter(|_| self.finalized_at.is_none() && self.error.is_none())
    }

    fn enqueue(&self, ctx: &ReducerContext) {
        let pending = ctx.db.tab_leaderboard_pending();
        if pending.id().find(self.id).is_none() {
            pending.insert(LeaderboardPendingV1 { id: self.id });
        }
    }

    fn save(self, ctx: &ReducerContext) -> Self {
        if self.pending_since().is_some() {
            self.enqueue(ctx);
        } else {
            ctx.db.tab_leaderboard_pending().id().delete(self.id);
        }
        ctx.db.tab_completion().id().update(self)
    }
}

/// Backfill outstanding requests from before the pending table existed.
#[reducer]
fn migration_leaderboard_pending(ctx: &ReducerContext) {
    for row in ctx.db.tab_completion().iter() {
        if row.pending_since().is_some() {
            row.enqueue(ctx);
        }
    }
}

#[table(accessor=tab_final_result,vis_private)]
struct LeaderboardFinalResultV1 {
    #[primary_key]
    id: u32,
    entries: Vec<LbEntry>,
}

#[view(accessor=competition_leaderboard_completions,public)]
fn competition_leaderboard_completions(
    ctx: &ViewContext,
    competition_id: u32,
) -> Vec<LeaderboardCompletionV1> {
    let member = ctx.auth_builder(competition_id).authorize().is_ok();
    ctx.db
        .tab_completion()
        .competition_id()
        .filter(competition_id)
        .filter_map(|mut row| {
            if !member {
                if !crate::competition::node::standings_visible(
                    ctx,
                    NodeHandle::LeaderboardV1(row.id),
                ) {
                    return None;
                }
                row.required.clear();
                row.error = None;
                row.requested = None;
            }
            Some(row)
        })
        .collect()
}

pub(crate) trait LeaderboardCompletionRead {
    fn leaderboard_cutoff(&self, id: u32) -> Option<Timestamp>;
    fn leaderboard_final_result(&self, id: u32) -> Option<Vec<LbEntry>>;
    fn leaderboard_manual_finished(&self, id: u32) -> Option<bool>;
    fn leaderboard_ensure_editable(&self, node: NodeHandle) -> Result<(), String>;
}
impl<Db: CtxDbRead> LeaderboardCompletionRead for Db {
    fn leaderboard_cutoff(&self, id: u32) -> Option<Timestamp> {
        self.db_read_only().tab_completion().id().find(id)?.cutoff
    }
    fn leaderboard_final_result(&self, id: u32) -> Option<Vec<LbEntry>> {
        self.db_read_only()
            .tab_final_result()
            .id()
            .find(id)
            .map(|row| row.entries)
    }
    fn leaderboard_manual_finished(&self, id: u32) -> Option<bool> {
        self.db_read_only()
            .tab_completion()
            .id()
            .find(id)
            .map(|r| r.finalized_at.is_some())
    }
    fn leaderboard_ensure_editable(&self, node: NodeHandle) -> Result<(), String> {
        if let NodeHandle::LeaderboardV1(id) = node
            && self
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
}
pub(crate) trait LeaderboardCompletionWrite: LeaderboardCompletionRead {
    fn leaderboard_set_manual(&self, id: u32, competition_id: u32);
}
impl<Db: spacetimedb::CtxDbWrite> LeaderboardCompletionWrite for Db {
    fn leaderboard_set_manual(&self, id: u32, competition_id: u32) {
        if self.leaderboard_manual_finished(id).is_none() {
            self.db().tab_completion().insert(LeaderboardCompletionV1 {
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
}
trait LeaderboardCompletionAccess {
    fn leaderboard_authorize_finish(&self, id: u32) -> Result<LeaderboardV3, String>;
}
impl<Db: CtxDbRead + spacetimedb::CtxWithSender> LeaderboardCompletionAccess for Db {
    fn leaderboard_authorize_finish(&self, id: u32) -> Result<LeaderboardV3, String> {
        let lb = self.leaderboard_find(id)?;
        self.auth_builder(lb.parent_id)
            .permission(CompetitionPermissionsV1::LEADERBOARD_FINISH)
            .authorize()?;
        Ok(lb)
    }
}
/// Trace the monitors used by nested pipelines during cutoff evaluation.
trait LeaderboardCutoffRead {
    fn leaderboard_evaluate_cutoff(
        &self,
        id: u32,
        cutoff: Timestamp,
        pending: &[LeaderboardScanRequirementV1],
    ) -> Result<(Vec<LbEntry>, Vec<LeaderboardScanRequirementV1>), String>;
}
impl<Db: CtxDbRead> LeaderboardCutoffRead for Db {
    fn leaderboard_evaluate_cutoff(
        &self,
        id: u32,
        cutoff: Timestamp,
        pending: &[LeaderboardScanRequirementV1],
    ) -> Result<(Vec<LbEntry>, Vec<LeaderboardScanRequirementV1>), String> {
        let mut cx = LbContext::new(self, NodeHandle::LeaderboardV1(id));
        cx.cutoff = Some(cutoff);
        cx.pending_monitors = std::rc::Rc::new(pending.iter().map(|s| s.monitoring_id).collect());
        let entries = leaderboard_evaluate(&cx, id)?;
        let mut scans = Vec::new();
        for &monitor in cx.monitors.borrow().iter() {
            let source = self.monitoring_find(monitor)?;
            if source.is_configuring() {
                return Err(format!(
                    "Configure monitoring node {monitor} before finishing"
                ));
            }
            // Keep the original requirements when a live source freezes mid-scan.
            if source.is_finished() && !cx.pending_monitors.contains(&monitor) {
                continue;
            }
            for target in self.monitoring_targets(monitor) {
                scans.push(LeaderboardScanRequirementV1 {
                    monitoring_id: monitor,
                    map_id: target.map_id,
                    limit: target.limit,
                });
            }
        }
        scans.sort_unstable();
        scans.dedup();
        Ok((entries, scans))
    }
}
pub(crate) trait LeaderboardFinalization {
    fn leaderboard_begin_finalization(&self, id: u32, cutoff: Timestamp) -> Result<(), String>;
    fn leaderboard_publish(&self, row: LeaderboardCompletionV1) -> Result<(), String>;
    fn leaderboard_monitor_finished(&self, monitor: u32);
    fn leaderboard_check_pending(&self, row: LeaderboardCompletionV1) -> Result<(), String>;
}
impl LeaderboardFinalization for ReducerContext {
    fn leaderboard_begin_finalization(&self, id: u32, cutoff: Timestamp) -> Result<(), String> {
        let lb = self.leaderboard_find(id)?;
        if !lb.is_configured() || lb.template || self.competition_find(lb.parent_id)?.is_template()
        {
            return Err("Configure a live leaderboard first".into());
        }
        let mut row = self
            .db
            .tab_completion()
            .id()
            .find(id)
            .ok_or("Enable manual completion first")?;
        if row.finalized_at.is_some() {
            return Err("Already finalized".into());
        }
        let cutoff = *row.cutoff.get_or_insert(cutoff);
        let (_, scans) = self.leaderboard_evaluate_cutoff(id, cutoff, &row.required)?;
        row.required = scans;
        row.requested = Some(self.timestamp);
        row.error = None;
        for s in &row.required {
            if !self.monitoring_find(s.monitoring_id)?.is_finished() {
                self.map_scan_request(s.map_id, s.limit);
            }
        }
        self.leaderboard_check_pending(row.save(self))
    }
    fn leaderboard_check_pending(&self, row: LeaderboardCompletionV1) -> Result<(), String> {
        if let Some(since) = row.pending_since()
            && row.required.iter().all(|s| {
                self.monitoring_find(s.monitoring_id)
                    .is_ok_and(|m| m.is_finished())
                    || self.map_scan_refreshed(s.map_id, s.limit, since)
            })
        {
            self.leaderboard_publish(row)?;
        }
        Ok(())
    }
    fn leaderboard_monitor_finished(&self, monitor: u32) {
        for pending in self.db.tab_leaderboard_pending().iter() {
            if let Some(mut row) = self.db.tab_completion().id().find(pending.id)
                && row.required.iter().any(|s| s.monitoring_id == monitor)
                && let Err(error) = self.leaderboard_check_pending(row.clone())
            {
                row.error = Some(error);
                row.save(self);
            }
        }
    }
    fn leaderboard_publish(&self, mut row: LeaderboardCompletionV1) -> Result<(), String> {
        let (entries, scans) = self.leaderboard_evaluate_cutoff(
            row.id,
            row.cutoff.ok_or("No pending completion")?,
            &row.required,
        )?;
        if scans != row.required {
            return Err(
                "Monitoring inputs changed. Retry the final scan before publishing.".into(),
            );
        }
        self.db
            .tab_final_result()
            .try_insert(LeaderboardFinalResultV1 {
                id: row.id,
                entries,
            })?;
        row.finalized_at = Some(self.timestamp);
        row.error = None;
        let node = NodeHandle::LeaderboardV1(row.id);
        row.save(self);
        internal_graph_resolution_node_finished(self, node)
    }
}
fn pending_ids(ctx: &ReducerContext) -> Vec<u32> {
    ctx.db
        .tab_leaderboard_pending()
        .iter()
        .map(|r| r.id)
        .collect()
}

#[cfg(all(feature = "benchmark", not(feature = "production")))]
mod benchmark;

pub(crate) trait LeaderboardCompletionPoll {
    fn poll_leaderboard_completions(&mut self);
}
impl LeaderboardCompletionPoll for ProcedureContext {
    fn poll_leaderboard_completions(&mut self) {
        let pending = self.with_tx(|tx| pending_ids(tx));
        for id in pending {
            let outcome = self.try_with_tx(|tx| {
                let Some(row) = tx.db.tab_completion().id().find(id) else {
                    return Ok(());
                };
                tx.leaderboard_check_pending(row)?;
                Ok::<_, String>(())
            });
            if let Err(error) = outcome {
                self.with_tx(|tx| {
                    if let Some(mut row) = tx.db.tab_completion().id().find(id)
                        && row.pending_since().is_some()
                    {
                        row.error = Some(error.clone());
                        row.save(tx);
                    }
                });
            }
        }
    }
}

#[reducer]
pub(crate) fn leaderboard_manual_completion(
    ctx: &ReducerContext,
    id: u32,
    enabled: bool,
) -> Result<(), String> {
    let lb = ctx.leaderboard_authorize_finish(id)?;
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
        ctx.leaderboard_set_manual(id, lb.parent_id)
    } else {
        ctx.db.tab_leaderboard_pending().id().delete(id);
        ctx.db.tab_completion().id().delete(id);
    }
    Ok(())
}

#[reducer]
pub(crate) fn leaderboard_finish(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    ctx.leaderboard_authorize_finish(id)?;
    ctx.leaderboard_begin_finalization(id, ctx.timestamp)
}

/// Explicit override for unavailable accounts, stopped monitoring or failed scans.
#[reducer]
pub(crate) fn leaderboard_accept_available(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    ctx.leaderboard_authorize_finish(id)?;
    let row = ctx
        .db
        .tab_completion()
        .id()
        .find(id)
        .ok_or("No manual completion")?;
    if row.finalized_at.is_some() || row.cutoff.is_none() {
        return Err("No pending completion".into());
    }
    ctx.leaderboard_publish(row)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        competition::connection::{self, ConnectionKind, ConnectionRead},
        record::{MapRecordV1, MapRecordWrite},
        schedule::{self, ScheduleRead},
        test_world::{COMPETITION, World},
    };
    pub(crate) fn manual_board(w: &World) -> NodeHandle {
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
    fn migration_backfills_only_pending_requests_across_competitions() {
        let w = World::new();
        w.as_owner(|ctx| {
            for id in 1..=5 {
                ctx.leaderboard_set_manual(id, id);
                let mut row = ctx.db.tab_completion().id().find(id).unwrap();
                row.requested = (id != 3).then_some(ctx.timestamp);
                row.finalized_at = (id == 4).then_some(ctx.timestamp);
                row.error = (id == 5).then(|| "failed".into());
                ctx.db.tab_completion().id().update(row);
            }
            migration_leaderboard_pending(ctx);
            migration_leaderboard_pending(ctx);
            let pending = ctx.db.tab_leaderboard_pending();
            assert_eq!(pending.count(), 2);
            assert!(pending.id().find(1).is_some());
            assert!(pending.id().find(2).is_some());
            Ok(())
        });
    }

    #[test]
    fn monitor_completion_wakes_retries() {
        use crate::monitoring::MonitoringFinalization;
        let w = World::new();
        let monitor = crate::monitoring::tests::setup(&w, 100, 60);
        let board = manual_board(&w);
        let id = board.id();
        w.feed(board, NodeHandle::MonitoringV1(monitor), vec![]);
        w.as_owner(|ctx| {
            let pending = ctx.db.tab_leaderboard_pending();
            assert_eq!(pending.count(), 0);
            leaderboard_finish(ctx, id)?;
            assert!(pending.id().find(id).is_some());

            // Simulate changed inputs so publication fails its requirements check.
            let mut row = ctx.db.tab_completion().id().find(id).unwrap();
            row.required.clear();
            row.save(ctx);
            Ok(())
        });
        w.test
            .procedure_context(World::owner_auth())
            .poll_leaderboard_completions();
        w.as_owner(|ctx| {
            let pending = ctx.db.tab_leaderboard_pending();
            let failed = ctx.db.tab_completion().id().find(id).unwrap();
            assert!(failed.error.unwrap().contains("Monitoring inputs changed"));
            assert_eq!(pending.count(), 0);
            leaderboard_finish(ctx, id)?;
            assert_eq!(ctx.leaderboard_cutoff(id), failed.cutoff);
            assert!(pending.id().find(id).is_some());
            ctx.monitoring_begin_finalization(monitor, ctx.timestamp)?;
            ctx.monitoring_publish(monitor)?;
            assert!(ctx.node_is_finished(board));
            assert_eq!(pending.count(), 0);
            Ok(())
        });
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
                ctx.map_record_insert(MapRecordV1 {
                    map_id: first.map_id,
                    user_id: first.user_id,
                    time,
                    timestamp,
                });
            };
            add(51000, cutoff + std::time::Duration::from_secs(1));
            ctx.leaderboard_begin_finalization(board.id(), cutoff)?;
            assert!(!ctx.node_is_finished(board));
            leaderboard_accept_available(ctx, board.id())?;
            assert_eq!(ctx.db.tab_leaderboard_pending().count(), 0);
            assert!(ctx.node_is_finished(board));
            add(52000, cutoff - std::time::Duration::from_secs(1));
            assert_eq!(ctx.node_resolve_output_data(board)?[0].time, 53145);
            assert_eq!(ctx.node_resolve_output_data(monitor)?[0].time, 51000);
            Ok(())
        });
    }

    #[test]
    fn a_board_shared_by_two_inputs_follows_the_cutoff_of_each_evaluation() {
        let w = World::new();
        let monitor = NodeHandle::MonitoringV1(crate::monitoring::tests::setup(&w, 100, 60));
        let [shared, other, last] =
            ["Shared", "Other", "Last"].map(|name| w.finished_leaderboard(name));
        w.feed(shared, monitor, vec![]);
        w.feed(other, shared, vec![]);
        w.feed(last, shared, vec![]);
        w.feed(last, other, vec![]);
        w.as_owner(|ctx| {
            let times = |entries: Vec<LbEntry>| entries.iter().map(|e| e.time).collect::<Vec<_>>();
            let first = ctx.node_resolve_output_data(monitor)?[0];
            let cutoff = first.timestamp.unwrap();
            let later = cutoff + std::time::Duration::from_secs(1);
            let old = [first.time; 2];
            assert_eq!(times(ctx.node_resolve_output_data(last)?), old);

            ctx.map_record_insert(MapRecordV1 {
                map_id: first.map_id,
                user_id: first.user_id,
                time: 51000,
                timestamp: later,
            });

            for (cutoff, expected) in [(cutoff, old), (later, [51000; 2]), (cutoff, old)] {
                let (entries, scans) = ctx.leaderboard_evaluate_cutoff(last.id(), cutoff, &[])?;
                assert_eq!(times(entries), expected);
                assert_eq!(scans.len(), 1);
            }
            assert_eq!(times(ctx.node_resolve_output_data(last)?), [51000; 2]);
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
