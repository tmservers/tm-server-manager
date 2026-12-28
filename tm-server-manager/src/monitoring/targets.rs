use super::*;
use spacetimedb::{CtxWithSender, CtxWithTimestamp, Identity};
use std::collections::{BTreeMap, BTreeSet};

#[derive(SpacetimeType)]
pub(super) struct MonitoringTargetInput {
    pub target_id: Option<u32>,
    pub map_uid: String,
    pub limit: u32,
    pub interval_seconds: u32,
}

#[table(accessor=tab_monitoring_edit,vis_private)]
struct MonitoringEdit {
    #[primary_key]
    #[auto_inc]
    id: u64,
    monitoring_id: u32,
    revision: u32,
    editor: Identity,
    at: Timestamp,
    previous_maps: Vec<u32>,
}

pub(super) fn record_edit(
    ctx: &(impl CtxDbWrite + CtxWithSender + CtxWithTimestamp),
    mut m: MonitoringV1,
) -> Result<(), String> {
    if crate::leaderboard::completion::monitor_in_use(ctx, m.id) {
        return Err("A leaderboard is finishing with this monitor. Retry after publication".into());
    }
    m.revision = m.revision.checked_add(1).ok_or("Revision overflow")?;
    ctx.db().tab_monitoring_edit().insert(MonitoringEdit {
        id: 0,
        monitoring_id: m.id,
        revision: m.revision,
        editor: ctx.sender(),
        at: ctx.timestamp(),
        previous_maps: ctx.monitoring_targets(m.id).map(|t| t.map_id).collect(),
    });
    ctx.db().tab_monitoring().id().update(m);
    Ok(())
}

#[procedure]
pub(crate) fn monitoring_targets_set(
    ctx: &mut ProcedureContext,
    monitoring_id: u32,
    expected_revision: u32,
    targets: Vec<MonitoringTargetInput>,
) -> Result<(), String> {
    set_targets(ctx, monitoring_id, expected_revision, targets, false)
}

pub(super) fn set_targets(
    ctx: &mut ProcedureContext,
    id: u32,
    revision: u32,
    targets: Vec<MonitoringTargetInput>,
    configuring_only: bool,
) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    let mut uids = BTreeSet::new();
    for input in &targets {
        check_interval(input.interval_seconds)?;
        let uid = &input.map_uid;
        if uid.is_empty()
            || uid.len() > 64
            || !uid
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("Invalid map UID".into());
        }
        if !uids.insert(uid) {
            return Err("Map already monitored".into());
        }
        if input.target_id.is_some_and(|id| !ids.insert(id)) {
            return Err("Duplicate target".into());
        }
    }
    let check = |m: MonitoringV1| -> Result<MonitoringV1, String> {
        if matches!(m.status, Finalizing(_) | Finished(_))
            || configuring_only && m.status != Configuring
        {
            return Err("Cannot edit this monitor".into());
        }
        if targets.is_empty() && m.status != Configuring {
            return Err("A configured monitor needs at least one map".into());
        }
        if m.revision != revision {
            return Err("Monitoring targets changed. Reload before saving".into());
        }
        Ok(m)
    };
    let (existing, mut account) = ctx.try_with_tx(|tx| {
        let m = check(tx.monitoring_authorized(id, Perm::MONITORING_CONFIGURE)?)?;
        let mut existing = BTreeMap::new();
        let mut old_ids = BTreeSet::new();
        for row in tx.monitoring_targets(id) {
            old_ids.insert(row.id);
            existing.insert(
                tx.tm_map_find(row.map_id).ok_or("Missing map")?.uid,
                row.map_id,
            );
        }
        if !ids.is_subset(&old_ids) {
            return Err("Unknown monitoring target".to_string());
        }
        let account = if uids.iter().any(|uid| !existing.contains_key(*uid)) {
            Some(
                tx.nadeo_credentials(m.parent_id)
                    .ok_or("Configure a Nadeo account first")?,
            )
        } else {
            None
        };
        Ok((existing, account))
    })?;
    let mut validated = BTreeMap::new();
    if let Some(account) = &mut account {
        for uid in uids {
            if existing.contains_key(uid) {
                continue;
            }
            let map = account.metadata(ctx, uid).map_err(|e| e.to_string())?;
            let page = account.page(ctx, uid, 0).map_err(|e| e.to_string())?;
            validated.insert(uid, (map, page));
        }
    }
    ctx.try_with_tx(|tx| {
        let m = check(tx.monitoring_authorized(id, Perm::MONITORING_CONFIGURE)?)?;
        if account
            .as_ref()
            .is_some_and(|a| !tx.nadeo_credentials_current(a))
        {
            return Err("Account changed during validation".into());
        }
        let running = m.status == Running;
        let old: BTreeMap<_, _> = tx
            .monitoring_targets(id)
            .map(|t| (t.map_id, (t.limit, t.interval_seconds)))
            .collect();
        record_edit(tx, m)?;
        let table = tx.db.tab_monitoring_target();
        for row in tx.monitoring_targets(id) {
            if !ids.contains(&row.id) {
                table.id().delete(row.id);
            }
        }
        let mut new = BTreeMap::new();
        for (index, input) in targets.iter().enumerate() {
            let uid = &input.map_uid;
            let map_id = if let Some((map, page)) = validated.get(uid) {
                let map_id = match tx.tm_map_find_uid(uid) {
                    Some(map) => map.id,
                    None => {
                        let author = tx.user_id_or_insert(
                            Uuid::parse_str(&map.author).map_err(|_| "Invalid map author")?,
                        )?;
                        tx.tm_map_insert(TabTmMap::new(
                            map.name.clone(),
                            uid.clone(),
                            author,
                            map.author_score,
                            map.gold_score,
                            map.silver_score,
                            map.bronze_score,
                        ))?
                        .id
                    }
                };
                tx.map_scan_ingest(map_id, page)?;
                map_id
            } else {
                existing[uid]
            };
            new.insert(map_id, (input.limit, input.interval_seconds));
            let row = MonitoringTargetV1 {
                id: input.target_id.unwrap_or(0),
                monitoring_id: id,
                map_id,
                limit: input.limit,
                interval_seconds: input.interval_seconds,
                position: index as u32 + 1,
            };
            if input.target_id.is_some() {
                table.id().update(row);
            } else {
                table.insert(row);
            }
        }
        if running {
            for map in old.keys().filter(|k| !new.contains_key(k)) {
                tx.map_scan_replan(*map);
            }
            for (map, settings) in new {
                if old.get(&map) != Some(&settings) {
                    tx.map_scan_replan(map);
                    if !old.contains_key(&map) {
                        tx.map_scan_request(map, settings.0);
                    }
                }
            }
        }
        Ok(())
    })
}
