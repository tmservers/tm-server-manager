use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1 as Perm, CompetitionRead,
        node::{NodeHandle, NodeWrite, Vec2},
    },
    maps::{TabTmMap, TmMapRead, TmMapWrite},
    nadeo::NadeoAccountRead,
    pipeline::{LbEntry, LbEntryKind, context::LbContext},
    record::MapRecordRead,
    user::UserWrite,
};
use spacetimedb::{
    CtxDbRead, CtxDbWrite, ProcedureContext, ReducerContext, SpacetimeType, Table, Timestamp, Uuid,
    procedure, reducer, table, view,
};
mod ghost;
pub(crate) mod scan;
use scan::{MapScanRead, MapScanUpdate, MapScanWrite};
#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone, Copy, PartialEq, Eq, SpacetimeType)]
pub(crate) enum MonitoringStatus {
    Configuring,
    Configured,
    Running,
    Paused,
    Finalizing(Timestamp),
    Finished(Timestamp),
}
use MonitoringStatus::*;

#[table(accessor=tab_monitoring,vis_private)]
pub(crate) struct MonitoringV1 {
    #[primary_key]
    #[auto_inc]
    pub id: u32,
    #[index(hash)]
    pub parent_id: u32,
    name: String,
    pub is_template: bool,
    status: MonitoringStatus,
}

impl MonitoringV1 {
    pub(crate) fn started(&self) -> bool {
        matches!(self.status, Running | Paused | Finalizing(_) | Finished(_))
    }
    pub(crate) fn is_configuring(&self) -> bool {
        self.status == Configuring
    }
    pub(crate) fn is_finished(&self) -> bool {
        matches!(self.status, Finished(_))
    }
}

#[table(accessor=tab_monitoring_pending,vis_private)]
struct MonitoringPendingScanV1 {
    #[primary_key]
    id: u32,
    requested: Timestamp,
}

#[table(accessor=tab_monitoring_result,vis_private)]
struct MonitoringFinalResultV1 {
    #[primary_key]
    id: u32,
    entries: Vec<LbEntry>,
}

#[table(accessor=tab_monitoring_target,vis_private)]
pub(crate) struct MonitoringTargetV1 {
    #[primary_key]
    #[auto_inc]
    id: u32,
    #[index(hash)]
    monitoring_id: u32,
    #[index(hash)]
    pub map_id: u32,
    /// Zero requests the entire world leaderboard.
    pub limit: u32,
    interval_seconds: u32,
}

pub(crate) trait MonitoringRead {
    fn monitoring_find(&self, id: u32) -> Result<MonitoringV1, String>;
    fn monitorings_with_competition(&self, id: u32) -> impl Iterator<Item = MonitoringV1>;
    fn monitoring_targets(&self, id: u32) -> impl Iterator<Item = MonitoringTargetV1>;
}
impl<Db: CtxDbRead> MonitoringRead for Db {
    fn monitoring_find(&self, id: u32) -> Result<MonitoringV1, String> {
        self.db_read_only()
            .tab_monitoring()
            .id()
            .find(id)
            .ok_or("Unknown monitoring node".into())
    }
    fn monitorings_with_competition(&self, id: u32) -> impl Iterator<Item = MonitoringV1> {
        self.db_read_only().tab_monitoring().parent_id().filter(id)
    }
    fn monitoring_targets(&self, id: u32) -> impl Iterator<Item = MonitoringTargetV1> {
        self.db_read_only()
            .tab_monitoring_target()
            .monitoring_id()
            .filter(id)
    }
}
pub(crate) trait MonitoringWrite: MonitoringRead {
    fn monitoring_name_edit(&self, id: u32, name: String) -> Result<(), String>;
    fn monitoring_delete(&self, id: u32);
    fn monitoring_instantiate(
        &self,
        old: MonitoringV1,
        parent_id: u32,
        position: Vec2,
    ) -> Result<u32, String>;
}
impl<Db: CtxDbWrite> MonitoringWrite for Db {
    fn monitoring_name_edit(&self, id: u32, name: String) -> Result<(), String> {
        let mut m = self.monitoring_find(id)?;
        m.name = name;
        self.db().tab_monitoring().id().update(m);
        Ok(())
    }
    fn monitoring_delete(&self, id: u32) {
        let maps: Vec<_> = self.monitoring_targets(id).map(|t| t.map_id).collect();
        self.db().tab_monitoring_target().monitoring_id().delete(id);
        self.db().tab_monitoring_pending().id().delete(id);
        self.db().tab_monitoring_result().id().delete(id);
        self.db().tab_monitoring().id().delete(id);
        for map in maps {
            self.map_scan_replan(map);
        }
    }
    fn monitoring_instantiate(
        &self,
        old: MonitoringV1,
        parent_id: u32,
        position: Vec2,
    ) -> Result<u32, String> {
        let old_id = old.id;
        let m = self.db().tab_monitoring().insert(MonitoringV1 {
            id: 0,
            parent_id,
            is_template: false,
            status: if old.status == Configuring {
                Configuring
            } else {
                Configured
            },
            ..old
        });
        for t in self.monitoring_targets(old_id) {
            self.db()
                .tab_monitoring_target()
                .insert(MonitoringTargetV1 {
                    id: 0,
                    monitoring_id: m.id,
                    ..t
                });
        }
        self.node_create(NodeHandle::MonitoringV1(m.id), position)?;
        Ok(m.id)
    }
}
trait MonitoringAccess {
    fn monitoring_authorized(&self, id: u32, permission: Perm) -> Result<MonitoringV1, String>;
    fn monitoring_editing(&self, id: u32) -> Result<MonitoringV1, String>;
    fn monitoring_editable_target(&self, id: u32) -> Result<MonitoringTargetV1, String>;
}
impl<Db: CtxDbRead + spacetimedb::CtxWithSender> MonitoringAccess for Db {
    fn monitoring_authorized(&self, id: u32, permission: Perm) -> Result<MonitoringV1, String> {
        let m = self.monitoring_find(id)?;
        self.auth_builder(m.parent_id)
            .permission(permission)
            .authorize()?;
        Ok(m)
    }
    fn monitoring_editing(&self, id: u32) -> Result<MonitoringV1, String> {
        let m = self.monitoring_authorized(id, Perm::MONITORING_CONFIGURE)?;
        if m.status != Configuring {
            return Err("Unconfigure monitoring before editing targets".into());
        }
        Ok(m)
    }
    fn monitoring_editable_target(&self, id: u32) -> Result<MonitoringTargetV1, String> {
        let t = self
            .db_read_only()
            .tab_monitoring_target()
            .id()
            .find(id)
            .ok_or("Unknown target")?;
        self.monitoring_editing(t.monitoring_id)?;
        Ok(t)
    }
}
pub(crate) trait MonitoringOutput {
    fn monitoring_output(&self, id: u32) -> Vec<LbEntry>;
}
impl MonitoringOutput for LbContext {
    fn monitoring_output(&self, id: u32) -> Vec<LbEntry> {
        self.monitors.borrow_mut().insert(id);
        let cutoff = match self.monitoring_find(id).map(|m| m.status) {
            Err(_) | Ok(Configuring) => return vec![],
            // An earlier pending deadline must not inherit PBs driven after it.
            Ok(Finished(at))
                if self.pending_monitors.contains(&id) && self.cutoff.is_some_and(|t| t < at) =>
            {
                self.cutoff
            }
            Ok(Finished(at)) if self.public_only && self.cutoff.is_some_and(|t| t < at) => {
                self.cutoff
            }
            Ok(Finished(_)) => {
                return self
                    .db_read_only()
                    .tab_monitoring_result()
                    .id()
                    .find(id)
                    .expect("finished monitor has saved standings")
                    .entries;
            }
            Ok(Finalizing(at)) => Some(self.cutoff.map_or(at, |t| t.min(at))),
            _ => self.cutoff,
        };
        let mut maps: Vec<_> = self.monitoring_targets(id).map(|t| t.map_id).collect();
        maps.sort_unstable();
        let mut entries = Vec::new();
        for map in maps {
            for (i, r) in self.map_standings(map, cutoff).into_iter().enumerate() {
                let mut entry = LbEntry::new(
                    r.user_id,
                    LbEntryKind::Standing,
                    0,
                    NodeHandle::MonitoringV1(id),
                )
                .set_map(map)
                .set_time(r.time as i32);
                entry.position = (i + 1) as u32;
                entry.timestamp = Some(r.timestamp);
                entries.push(entry);
            }
        }
        entries
    }
}

#[view(accessor=competition_monitorings,public)]
fn competition_monitorings(
    ctx: &spacetimedb::ViewContext,
    competition_id: u32,
) -> Vec<MonitoringV1> {
    let member = ctx.auth_builder(competition_id).authorize().is_ok();
    ctx.monitorings_with_competition(competition_id)
        .filter(|m| {
            member
                || crate::competition::node::standings_visible(ctx, NodeHandle::MonitoringV1(m.id))
        })
        .collect()
}
#[view(accessor=monitoring_targets,public)]
fn monitoring_targets(
    ctx: &spacetimedb::ViewContext,
    monitoring_id: u32,
) -> Vec<MonitoringTargetV1> {
    if crate::competition::node::member_of_node(ctx, NodeHandle::MonitoringV1(monitoring_id))
        .is_err()
    {
        return vec![];
    }
    ctx.monitoring_targets(monitoring_id).collect()
}

#[view(accessor=monitoring_maps,public)]
fn monitoring_maps(ctx: &spacetimedb::ViewContext, monitoring_id: u32) -> Vec<TabTmMap> {
    let node = NodeHandle::MonitoringV1(monitoring_id);
    if crate::competition::node::member_of_node(ctx, node).is_err()
        && !crate::competition::node::standings_visible(ctx, node)
    {
        return vec![];
    }
    ctx.monitoring_targets(monitoring_id)
        .filter_map(|target| ctx.tm_map_find(target.map_id))
        .collect()
}

#[reducer]
pub(crate) fn monitoring_create(
    ctx: &ReducerContext,
    name: String,
    parent_id: u32,
    position: Vec2,
    as_template: bool,
) -> Result<(), String> {
    ctx.auth_builder(parent_id)
        .permission(Perm::MONITORING_CREATE)
        .authorize()?;
    ctx.competition_find(parent_id)?;
    let m = ctx.db.tab_monitoring().insert(MonitoringV1 {
        id: 0,
        parent_id,
        name,
        is_template: as_template,
        status: Configuring,
    });
    ctx.node_create(NodeHandle::MonitoringV1(m.id), position)
}

fn check_interval(seconds: u32) -> Result<(), String> {
    if seconds < 30 {
        return Err("Minimum scan interval is 30 seconds".into());
    }
    Ok(())
}

#[procedure]
pub(crate) fn monitoring_target_add(
    ctx: &mut ProcedureContext,
    monitoring_id: u32,
    map_uid: String,
    limit: u32,
    interval_seconds: u32,
) -> Result<(), String> {
    check_interval(interval_seconds)?;
    if map_uid.is_empty()
        || map_uid.len() > 64
        || !map_uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid map UID".into());
    }
    let mut account = ctx.try_with_tx(|tx| {
        let m = tx.monitoring_editing(monitoring_id)?;
        tx.nadeo_credentials(m.parent_id)
            .ok_or_else(|| "Configure a Nadeo account first".to_string())
    })?;
    let map = account.metadata(ctx, &map_uid).map_err(|e| e.to_string())?;
    let page = account.page(ctx, &map_uid, 0).map_err(|e| e.to_string())?;
    ctx.try_with_tx(|tx| {
        tx.monitoring_editing(monitoring_id)?;
        if !tx.nadeo_credentials_current(&account) {
            return Err("Account changed during validation".into());
        }
        let map_id = match tx.tm_map_find_uid(&map_uid) {
            Some(map) => map.id,
            None => {
                let author = tx.user_id_or_insert(
                    Uuid::parse_str(&map.author).map_err(|_| "Invalid map author")?,
                )?;
                tx.tm_map_insert(TabTmMap::new(
                    map.name.clone(),
                    map_uid.clone(),
                    author,
                    map.author_score,
                    map.gold_score,
                    map.silver_score,
                    map.bronze_score,
                ))?
                .id
            }
        };
        if tx
            .monitoring_targets(monitoring_id)
            .any(|t| t.map_id == map_id)
        {
            return Err("Map already monitored".into());
        }
        tx.db.tab_monitoring_target().insert(MonitoringTargetV1 {
            id: 0,
            monitoring_id,
            map_id,
            limit,
            interval_seconds,
        });
        tx.map_scan_ingest(map_id, &page)
    })
}

#[reducer]
fn monitoring_target_update(
    ctx: &ReducerContext,
    id: u32,
    limit: u32,
    interval_seconds: u32,
) -> Result<(), String> {
    check_interval(interval_seconds)?;
    let old = ctx.monitoring_editable_target(id)?;
    ctx.db
        .tab_monitoring_target()
        .id()
        .update(MonitoringTargetV1 {
            limit,
            interval_seconds,
            ..old
        });
    Ok(())
}
#[reducer]
fn monitoring_target_remove(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    ctx.monitoring_editable_target(id)?;
    ctx.db.tab_monitoring_target().id().delete(id);
    Ok(())
}
#[reducer]
pub(crate) fn monitoring_configured(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = ctx.monitoring_editing(id)?;
    if ctx.monitoring_targets(id).next().is_none() {
        return Err("Add a map first".into());
    }
    m.status = Configured;
    ctx.db.tab_monitoring().id().update(m);
    Ok(())
}
#[reducer]
fn monitoring_unconfigure(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = ctx.monitoring_authorized(id, Perm::MONITORING_CONFIGURE)?;
    if matches!(m.status, Finalizing(_) | Finished(_)) {
        return Err("Monitoring finalization has started".into());
    }
    if m.status == Running {
        return Err("Pause monitoring before editing".into());
    }
    m.status = Configuring;
    ctx.db.tab_monitoring().id().update(m);
    Ok(())
}
#[reducer]
pub(crate) fn monitoring_start(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = ctx.monitoring_authorized(id, Perm::MONITORING_RUN)?;
    if m.is_template
        || ctx.competition_find(m.parent_id)?.is_template()
        || !matches!(m.status, Configured | Paused)
    {
        return Err("Cannot start this monitor".into());
    }
    if ctx.nadeo_credentials(m.parent_id).is_none() {
        return Err("Configure a Nadeo account first".into());
    }
    m.status = Running;
    ctx.db.tab_monitoring().id().update(m);
    for t in ctx.monitoring_targets(id) {
        ctx.map_scan_replan(t.map_id);
    }
    Ok(())
}
#[reducer]
fn monitoring_pause(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = ctx.monitoring_authorized(id, Perm::MONITORING_RUN)?;
    if m.status != Running {
        return Err("Monitoring is not running".into());
    }
    m.status = Paused;
    ctx.db.tab_monitoring().id().update(m);
    for t in ctx.monitoring_targets(id) {
        ctx.map_scan_replan(t.map_id);
    }
    Ok(())
}
#[reducer]
fn monitoring_scan_now(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    if ctx.monitoring_authorized(id, Perm::MONITORING_RUN)?.status != Running {
        return Err("Monitoring is not running".into());
    }
    for t in ctx.monitoring_targets(id) {
        ctx.map_scan_request(t.map_id, t.limit);
        ghost::retry_failed(ctx, t.map_id);
    }
    Ok(())
}

/// Whether the results of a monitor or a leaderboard wait for their last scans.
fn finishing(ctx: &ReducerContext) -> bool {
    ctx.db.tab_monitoring_pending().count() != 0
        || crate::leaderboard::completion::leaderboards_finishing(ctx)
}

pub(crate) trait MonitoringFinalization {
    fn monitoring_begin_finalization(&self, id: u32, cutoff: Timestamp) -> Result<(), String>;
    fn monitoring_publish(&self, id: u32) -> Result<(), String>;
    fn monitoring_check_pending(&self) -> Result<(), String>;
}
impl MonitoringFinalization for ReducerContext {
    fn monitoring_begin_finalization(&self, id: u32, cutoff: Timestamp) -> Result<(), String> {
        let mut m = self.monitoring_find(id)?;
        if m.is_template
            || self.competition_find(m.parent_id)?.is_template()
            || !matches!(m.status, Configured | Running | Paused)
        {
            return Err("Finish requires a configured, running or paused live monitor".into());
        }
        let needs_scan = m.status != Running;
        m.status = Finalizing(cutoff);
        self.db.tab_monitoring().id().update(m);
        self.db
            .tab_monitoring_pending()
            .insert(MonitoringPendingScanV1 {
                id,
                requested: self.timestamp,
            });
        for t in self.monitoring_targets(id) {
            if needs_scan {
                self.map_scan_replan(t.map_id);
            }
            self.map_scan_request(t.map_id, t.limit);
        }
        Ok(())
    }

    fn monitoring_publish(&self, id: u32) -> Result<(), String> {
        let mut m = self.monitoring_find(id)?;
        let Finalizing(cutoff) = m.status else {
            return Err("No pending monitoring finish".into());
        };
        let node = NodeHandle::MonitoringV1(id);
        // Keep the exact standings even if another competition discovers older PBs later.
        let entries = LbContext::new(self, node).monitoring_output(id);
        self.db
            .tab_monitoring_result()
            .insert(MonitoringFinalResultV1 { id, entries });
        m.status = Finished(cutoff);
        self.db.tab_monitoring().id().update(m);
        self.db.tab_monitoring_pending().id().delete(id);
        for t in self.monitoring_targets(id) {
            self.map_scan_replan(t.map_id);
        }
        crate::competition::connection::internal_graph_resolution_node_finished(self, node)?;
        // This may have stopped the last dispatcher, so wake waiting boards here too.
        use crate::leaderboard::completion::LeaderboardFinalization;
        self.leaderboard_monitor_finished(id);
        Ok(())
    }

    fn monitoring_check_pending(&self) -> Result<(), String> {
        for pending in self.db.tab_monitoring_pending().iter() {
            if self
                .monitoring_targets(pending.id)
                .all(|t| self.map_scan_refreshed(t.map_id, t.limit, pending.requested))
            {
                self.monitoring_publish(pending.id)?;
            }
        }
        Ok(())
    }
}

#[reducer]
fn monitoring_finish(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    ctx.monitoring_authorized(id, Perm::MONITORING_RUN)?;
    ctx.monitoring_begin_finalization(id, ctx.timestamp)
}

#[reducer]
fn monitoring_accept_available(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    ctx.monitoring_authorized(id, Perm::MONITORING_RUN)?;
    ctx.monitoring_publish(id)
}
