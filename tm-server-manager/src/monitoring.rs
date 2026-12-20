use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1 as Perm, CompetitionRead,
        node::{NodeHandle, NodeWrite, Vec2},
    },
    maps::{TabTmMap, TmMapRead, TmMapWrite},
    nadeo::tab_nadeo_credentials,
    pipeline::{LbEntry, LbEntryKind, context::LbContext},
    record::standings,
    user::UserWrite,
};
use spacetimedb::{
    AnonymousViewContext, CtxDbRead, CtxDbWrite, ProcedureContext, ReducerContext, SpacetimeType,
    Table, Uuid, procedure, reducer, table, view,
};
pub(crate) mod scan;
#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone, Copy, PartialEq, Eq, SpacetimeType)]
pub(crate) enum MonitoringStatus {
    Configuring,
    Configured,
    Running,
    Paused,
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

#[table(accessor=tab_monitoring_target,vis_private)]
pub(crate) struct TargetV1 {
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

pub(crate) fn find(ctx: &impl CtxDbRead, id: u32) -> Result<MonitoringV1, String> {
    ctx.db_read_only()
        .tab_monitoring()
        .id()
        .find(id)
        .ok_or("Unknown monitoring node".into())
}
pub(crate) fn in_competition(ctx: &impl CtxDbRead, id: u32) -> impl Iterator<Item = MonitoringV1> {
    ctx.db_read_only().tab_monitoring().parent_id().filter(id)
}
pub(crate) fn targets(ctx: &impl CtxDbRead, id: u32) -> impl Iterator<Item = TargetV1> {
    ctx.db_read_only()
        .tab_monitoring_target()
        .monitoring_id()
        .filter(id)
}
#[view(accessor=competition_monitorings,public)]
fn competition_monitorings(ctx: &AnonymousViewContext, competition_id: u32) -> Vec<MonitoringV1> {
    in_competition(ctx, competition_id).collect()
}
#[view(accessor=monitoring_targets,public)]
fn monitoring_targets(ctx: &AnonymousViewContext, monitoring_id: u32) -> Vec<TargetV1> {
    targets(ctx, monitoring_id).collect()
}

pub(crate) fn rename(ctx: &impl CtxDbWrite, id: u32, name: String) -> Result<(), String> {
    let mut m = find(ctx, id)?;
    m.name = name;
    ctx.db().tab_monitoring().id().update(m);
    Ok(())
}
pub(crate) fn remove(ctx: &impl CtxDbWrite, id: u32) {
    let maps: Vec<_> = targets(ctx, id).map(|t| t.map_id).collect();
    ctx.db().tab_monitoring_target().monitoring_id().delete(id);
    ctx.db().tab_monitoring().id().delete(id);
    for map in maps {
        scan::replan(ctx, map);
    }
}
pub(crate) fn instantiate(
    ctx: &ReducerContext,
    old: MonitoringV1,
    parent_id: u32,
    position: Vec2,
) -> Result<u32, String> {
    let old_id = old.id;
    let m = ctx.db.tab_monitoring().insert(MonitoringV1 {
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
    for t in targets(ctx, old_id) {
        ctx.db.tab_monitoring_target().insert(TargetV1 {
            id: 0,
            monitoring_id: m.id,
            ..t
        });
    }
    ctx.node_create(NodeHandle::MonitoringV1(m.id), position)?;
    Ok(m.id)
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

fn authorized(ctx: &ReducerContext, id: u32, permission: Perm) -> Result<MonitoringV1, String> {
    let m = find(ctx, id)?;
    ctx.auth_builder(m.parent_id)
        .permission(permission)
        .authorize()?;
    Ok(m)
}
fn editing(ctx: &ReducerContext, id: u32) -> Result<MonitoringV1, String> {
    let m = authorized(ctx, id, Perm::MONITORING_CONFIGURE)?;
    if m.status != Configuring {
        return Err("Unconfigure monitoring before editing targets".into());
    }
    Ok(m)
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
        let m = editing(tx, monitoring_id)?;
        tx.db
            .tab_nadeo_credentials()
            .competition_id()
            .find(m.parent_id)
            .ok_or_else(|| "Configure a Nadeo account first".to_string())
    })?;
    let map = account.metadata(ctx, &map_uid).map_err(|e| e.to_string())?;
    let page = account.page(ctx, &map_uid, 0).map_err(|e| e.to_string())?;
    ctx.try_with_tx(|tx| {
        editing(tx, monitoring_id)?;
        if !account.valid(tx) {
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
        if targets(tx, monitoring_id).any(|t| t.map_id == map_id) {
            return Err("Map already monitored".into());
        }
        tx.db.tab_monitoring_target().insert(TargetV1 {
            id: 0,
            monitoring_id,
            map_id,
            limit,
            interval_seconds,
        });
        scan::ingest(tx, map_id, &page)
    })
}

fn editable_target(ctx: &ReducerContext, id: u32) -> Result<TargetV1, String> {
    let t = ctx
        .db
        .tab_monitoring_target()
        .id()
        .find(id)
        .ok_or("Unknown target")?;
    editing(ctx, t.monitoring_id)?;
    Ok(t)
}
#[reducer]
fn monitoring_target_update(
    ctx: &ReducerContext,
    id: u32,
    limit: u32,
    interval_seconds: u32,
) -> Result<(), String> {
    check_interval(interval_seconds)?;
    let old = editable_target(ctx, id)?;
    ctx.db.tab_monitoring_target().id().update(TargetV1 {
        limit,
        interval_seconds,
        ..old
    });
    Ok(())
}
#[reducer]
fn monitoring_target_remove(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    editable_target(ctx, id)?;
    ctx.db.tab_monitoring_target().id().delete(id);
    Ok(())
}
#[reducer]
pub(crate) fn monitoring_configured(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = editing(ctx, id)?;
    if targets(ctx, id).next().is_none() {
        return Err("Add a map first".into());
    }
    m.status = Configured;
    ctx.db.tab_monitoring().id().update(m);
    Ok(())
}
#[reducer]
fn monitoring_unconfigure(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = authorized(ctx, id, Perm::MONITORING_CONFIGURE)?;
    if m.status == Running {
        return Err("Pause monitoring before editing".into());
    }
    m.status = Configuring;
    ctx.db.tab_monitoring().id().update(m);
    Ok(())
}
#[reducer]
pub(crate) fn monitoring_start(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = authorized(ctx, id, Perm::MONITORING_RUN)?;
    if m.is_template
        || ctx.competition_find(m.parent_id)?.is_template()
        || !matches!(m.status, Configured | Paused)
    {
        return Err("Cannot start this monitor".into());
    }
    if ctx
        .db
        .tab_nadeo_credentials()
        .competition_id()
        .find(m.parent_id)
        .is_none()
    {
        return Err("Configure a Nadeo account first".into());
    }
    m.status = Running;
    ctx.db.tab_monitoring().id().update(m);
    for t in targets(ctx, id) {
        scan::replan(ctx, t.map_id);
    }
    Ok(())
}
#[reducer]
fn monitoring_pause(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let mut m = authorized(ctx, id, Perm::MONITORING_RUN)?;
    if m.status != Running {
        return Err("Monitoring is not running".into());
    }
    m.status = Paused;
    ctx.db.tab_monitoring().id().update(m);
    for t in targets(ctx, id) {
        scan::replan(ctx, t.map_id);
    }
    Ok(())
}
#[reducer]
fn monitoring_scan_now(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    if authorized(ctx, id, Perm::MONITORING_RUN)?.status != Running {
        return Err("Monitoring is not running".into());
    }
    for t in targets(ctx, id) {
        scan::request(ctx, t.map_id, t.limit);
    }
    Ok(())
}

pub(crate) fn output(ctx: &LbContext, id: u32) -> Vec<LbEntry> {
    if !find(ctx, id).is_ok_and(|m| m.status != Configuring) {
        return vec![];
    }
    ctx.monitors.borrow_mut().insert(id);
    let mut maps: Vec<_> = targets(ctx, id).map(|t| t.map_id).collect();
    maps.sort_unstable();
    let mut entries = Vec::new();
    for map in maps {
        for (i, r) in standings(ctx, map, ctx.cutoff).into_iter().enumerate() {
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
