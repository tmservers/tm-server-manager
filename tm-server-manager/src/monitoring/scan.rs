//! A single periodic dispatcher bounds the global request rate. Each page is
//! leased before HTTP so a slow request cannot race another tick for that page.
use super::*;
use crate::{
    nadeo::{Credentials, Entry, Failure, tab_nadeo_account},
    record::{MapRecordV1, tab_map_record},
};
use spacetimedb::{ScheduleAt, Timestamp};
use std::time::Duration;

#[table(accessor=tab_scan_tick,vis_private,scheduled(map_scan_exec))]
struct Tick {
    #[primary_key]
    id: u64,
    scheduled_at: ScheduleAt,
}

#[derive(Clone)]
#[table(accessor=tab_scan_page,vis_private,index(accessor=by_offset,hash(columns=[map_id,offset])))]
pub(crate) struct Page {
    #[primary_key]
    #[auto_inc]
    id: u64,
    #[index(hash)]
    map_id: u32,
    offset: u32,
    interval_seconds: u32,
    last_success: Option<Timestamp>,
    last_start: Option<Timestamp>,
    claimed: Timestamp,
    count: u32,
    next: Timestamp,
    failures: u32,
    error: Option<String>,
    revision: u64,
    leased_until: Timestamp,
}
#[view(accessor=map_scan_coverage,public)]
fn map_scan_coverage(ctx: &AnonymousViewContext, map_id: u32) -> Vec<Page> {
    ctx.db.tab_scan_page().map_id().filter(map_id).collect()
}

fn demand(ctx: &impl CtxDbRead, map: u32, offset: u32) -> Vec<(u32, u32)> {
    ctx.db_read_only()
        .tab_monitoring_target()
        .map_id()
        .filter(map)
        .filter(|t| t.limit == 0 || offset < t.limit)
        .filter_map(|t| {
            let m = find(ctx, t.monitoring_id).ok()?;
            (m.status == Running).then_some((m.parent_id, t.interval_seconds))
        })
        .collect()
}
fn interval(demand: &[(u32, u32)]) -> u32 {
    demand.iter().map(|d| d.1).min().unwrap_or(0)
}

fn enable(ctx: &impl CtxDbWrite, map_id: u32, offset: u32) {
    let interval_seconds = interval(&demand(ctx, map_id, offset));
    if interval_seconds == 0 {
        return;
    }
    let db = ctx.db();
    if db
        .tab_scan_page()
        .by_offset()
        .filter((map_id, offset))
        .next()
        .is_none()
    {
        db.tab_scan_page().insert(Page {
            id: 0,
            map_id,
            offset,
            interval_seconds,
            last_success: None,
            last_start: None,
            claimed: Timestamp::UNIX_EPOCH,
            count: 0,
            next: Timestamp::UNIX_EPOCH,
            failures: 0,
            error: None,
            revision: 0,
            leased_until: Timestamp::UNIX_EPOCH,
        });
    }
}
pub(super) fn replan(ctx: &impl CtxDbWrite, map: u32) {
    let db = ctx.db();
    for mut page in db.tab_scan_page().map_id().filter(map) {
        page.interval_seconds = interval(&demand(ctx, map, page.offset));
        page.revision += 1;
        page.leased_until = Timestamp::UNIX_EPOCH;
        page.next = page.last_success.map_or(Timestamp::UNIX_EPOCH, |last| {
            last + Duration::from_secs(page.interval_seconds.into())
        });
        db.tab_scan_page().id().update(page);
    }
    enable(ctx, map, 0);
    // Expand one page at a time, never allocate based on an untrusted limit.
    if let Some(last) = db
        .tab_scan_page()
        .map_id()
        .filter(map)
        .max_by_key(|p| p.offset)
        && last.count == 100
        && let Some(next) = last.offset.checked_add(100)
    {
        enable(ctx, map, next)
    }
    if db.tab_scan_page().iter().any(|p| p.interval_seconds != 0) {
        if db.tab_scan_tick().id().find(1).is_none() {
            db.tab_scan_tick().insert(Tick {
                id: 1,
                scheduled_at: Duration::from_secs(1).into(),
            });
        }
    } else {
        db.tab_scan_tick().id().delete(1);
    }
}

pub(crate) fn request(ctx: &ReducerContext, map: u32, limit: u32) {
    for mut p in ctx.db.tab_scan_page().map_id().filter(map) {
        if p.interval_seconds != 0 && (limit == 0 || p.offset < limit) {
            p.next = ctx.timestamp;
            ctx.db.tab_scan_page().id().update(p);
        }
    }
}

pub(super) fn ingest(ctx: &ReducerContext, map_id: u32, entries: &[Entry]) -> Result<(), String> {
    for r in entries {
        let user_id = ctx.user_id_or_insert(r.player)?;
        ctx.db.tab_map_record().insert(MapRecordV1 {
            map_id,
            user_id,
            timestamp: r.timestamp,
            time: r.time,
        });
    }
    Ok(())
}

fn claim(ctx: &ReducerContext) -> Option<(Page, Credentials, String)> {
    let now = ctx.timestamp;
    let mut due: Vec<_> = ctx
        .db
        .tab_scan_page()
        .iter()
        .filter(|p| p.interval_seconds > 0 && p.next <= now && p.leased_until <= now)
        .collect();
    due.sort_unstable_by_key(|p| (p.next, p.id));
    for mut page in due {
        let mut accounts: Vec<_> = demand(ctx, page.map_id, page.offset)
            .into_iter()
            .filter_map(|(id, _)| ctx.db.tab_nadeo_account().competition_id().find(id))
            .filter(|a| a.retry_at <= now)
            .collect();
        accounts.sort_unstable_by_key(|a| a.competition_id);
        accounts.dedup_by_key(|a| a.competition_id);
        if accounts.is_empty() {
            continue;
        }
        let mut account = accounts.swap_remove(ctx.random::<u32>() as usize % accounts.len());
        let credentials = ctx
            .db
            .tab_nadeo_credentials()
            .competition_id()
            .find(account.competition_id)?;
        let uid = ctx.tm_map_find(page.map_id)?.uid;
        page.revision += 1;
        page.claimed = now;
        page.leased_until = now + Duration::from_secs(60);
        account.retry_at = now + Duration::from_secs(2);
        ctx.db.tab_nadeo_account().competition_id().update(account);
        return Some((ctx.db.tab_scan_page().id().update(page), credentials, uid));
    }
    None
}

fn complete(
    ctx: &ReducerContext,
    lease: &Page,
    account: &Credentials,
    result: &Result<Vec<Entry>, Failure>,
) -> Result<(), String> {
    let Some(mut page) = ctx.db.tab_scan_page().id().find(lease.id) else {
        return Ok(());
    };
    if page.revision != lease.revision || !account.valid(ctx) {
        return Ok(());
    }
    let now = ctx.timestamp;
    let mut status = ctx
        .db
        .tab_nadeo_account()
        .competition_id()
        .find(account.competition_id)
        .ok_or("Missing account")?;
    page.leased_until = Timestamp::UNIX_EPOCH;
    match result {
        Ok(entries) => {
            ingest(ctx, page.map_id, entries)?;
            page.count = entries.len() as u32;
            page.last_success = Some(now);
            page.last_start = Some(lease.claimed);
            page.failures = 0;
            page.error = None;
            status.error = None;
            page.next = now + Duration::from_secs(page.interval_seconds.into());
            if page.count == 100
                && let Some(next) = page.offset.checked_add(100)
            {
                enable(ctx, page.map_id, next)
            }
        }
        Err(err) => {
            page.failures = page.failures.saturating_add(1);
            page.error = Some(err.to_string());
            let delay = match err {
                Failure::Auth => 3600,
                Failure::Rate(s) => (*s).clamp(1, 86400),
                _ => 1 << page.failures.min(8),
            };
            status.retry_at = now + Duration::from_secs(delay);
            status.error = page.error.clone();
            page.next = now + Duration::from_secs(delay.min(10));
        }
    }
    ctx.db.tab_nadeo_account().competition_id().update(status);
    ctx.db.tab_scan_page().id().update(page);
    Ok(())
}

#[procedure]
fn map_scan_exec(ctx: &mut ProcedureContext, _tick: Tick) -> Result<(), String> {
    if ctx.sender() != ctx.database_identity() {
        return Err("Only the scheduler may dispatch scans".into());
    }
    if let Some((lease, mut account, uid)) = ctx.with_tx(|tx| claim(tx)) {
        let result = account.page(ctx, &uid, lease.offset);
        ctx.try_with_tx(|tx| complete(tx, &lease, &account, &result))?;
    }
    crate::leaderboard::completion::poll(ctx);
    Ok(())
}

/// Require a contiguous fresh prefix, including the last short page for full scans.
pub(crate) fn refreshed(ctx: &ReducerContext, map: u32, limit: u32, since: Timestamp) -> bool {
    let mut offset = 0u32;
    loop {
        let Some(p) = ctx
            .db
            .tab_scan_page()
            .by_offset()
            .filter((map, offset))
            .next()
        else {
            return false;
        };
        if !p.last_start.is_some_and(|t| t >= since) {
            return false;
        }
        if p.count < 100 {
            return true;
        }
        let Some(next) = offset.checked_add(100) else {
            return true;
        };
        if limit != 0 && next >= limit {
            return true;
        }
        offset = next;
    }
}

#[cfg(test)]
pub(super) fn effective(ctx: &impl CtxDbRead, map: u32, offset: u32) -> u32 {
    interval(&demand(ctx, map, offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_world::World;

    #[test]
    fn publication_waits_for_a_successful_scan_after_the_cutoff() {
        use crate::{
            competition::node::NodeRead,
            leaderboard::{self, LeadearboardRead, completion},
            test_world::COMPETITION,
        };
        let w = World::new();
        let id = super::super::tests::setup(&w, 0, 60);
        let board = w.as_owner(|ctx| {
            leaderboard::leaderboard_create(
                ctx,
                "Result".into(),
                COMPETITION,
                Vec2::ZERO,
                0,
                false,
            )?;
            let id = ctx
                .leaderboards_with_competition(COMPETITION)
                .next()
                .unwrap()
                .id;
            completion::leaderboard_manual_completion(ctx, id, true)?;
            leaderboard::leaderboard_configured(ctx, id)?;
            Ok(NodeHandle::LeaderboardV1(id))
        });
        w.feed(board, NodeHandle::MonitoringV1(id), vec![]);
        w.as_owner(|ctx| {
            completion::begin(
                ctx,
                board.id(),
                Timestamp::from_micros_since_unix_epoch(1700000000000000),
            )?;
            let (page, account, _) = claim(ctx).unwrap();
            complete(ctx, &page, &account, &Err(Failure::Rate(30)))
        });
        let mut procedure = w.test.procedure_context(World::owner_auth());
        completion::poll(&mut procedure);
        assert!(!w.test.anonymous_view_context().node_is_finished(board));
        w.test.clock
            .advance(spacetimedb::TimeDuration::from_micros(31_000_000));
        w.as_owner(|ctx| {
            let (page, account, _) = claim(ctx).unwrap();
            complete(ctx, &page, &account, &Ok(vec![]))
        });
        completion::poll(&mut procedure);
        let cx = w.test.anonymous_view_context();
        assert!(cx.node_is_finished(board));
        assert_eq!(cx.node_resolve_output_data(board).unwrap()[0].time, 53145);
    }

    #[test]
    fn full_page_expands_and_a_stale_lease_cannot_publish() {
        let w = World::new();
        let id = super::super::tests::setup(&w, 0, 60);
        w.as_owner(|ctx| {
            let (page, account, _) = claim(ctx).unwrap();
            let entries = (1..=100)
                .map(|id| Entry {
                    player: Uuid::from_u128(id),
                    time: 1000 + id as u32,
                    timestamp: ctx.timestamp,
                })
                .collect();
            complete(ctx, &page, &account, &Ok(entries))?;
            let pages = ctx.db.tab_scan_page().map_id().filter(page.map_id);
            assert_eq!(pages.count(), 2);
            monitoring_pause(ctx, id)?;
            complete(ctx, &page, &account, &Err(Failure::Rate(300)))?;
            let p = ctx.db.tab_scan_page().id().find(page.id).unwrap();
            assert_eq!(p.interval_seconds, 0);
            assert_eq!(p.failures, 0);
            assert!(ctx.db.tab_scan_tick().id().find(1).is_none());
            Ok(())
        })
    }
}
