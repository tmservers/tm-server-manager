//! A single periodic dispatcher bounds the global request rate, ghosts included. Each page is
//! leased before HTTP so a slow request cannot race another tick for that page.
use super::*;
use crate::leaderboard::completion::LeaderboardCompletionPoll;
use crate::{
    nadeo::{CompetitionNadeoCredentialsV1, Entry, Failure, NadeoAccountWrite},
    record::{MapRecordV1, MapRecordWrite},
};
use spacetimedb::AnonymousViewContext;
use spacetimedb::{ScheduleAt, Timestamp};
use std::time::Duration;

#[cfg(all(feature = "benchmark", not(feature = "production")))]
mod benchmark;

#[table(accessor=tab_scan_tick,vis_private,scheduled(map_scan_exec))]
struct MapScanTickV1 {
    #[primary_key]
    id: u64,
    scheduled_at: ScheduleAt,
}

#[derive(Clone)]
#[table(accessor=tab_scan_page,vis_private,index(accessor=by_offset,hash(columns=[map_id,offset])))]
pub(crate) struct MapScanPageV1 {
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
    #[index(btree)]
    next: Timestamp,
    failures: u32,
    error: Option<String>,
    revision: u64,
    leased_until: Timestamp,
}

// Keep paused pages outside the due range without losing their scan history.
fn disabled_schedule() -> Timestamp {
    Timestamp::from_micros_since_unix_epoch(i64::MAX)
}

#[view(accessor=map_scan_coverage,public)]
fn map_scan_coverage(ctx: &AnonymousViewContext, map_id: u32) -> Vec<MapScanPageV1> {
    ctx.db
        .tab_scan_page()
        .map_id()
        .filter(map_id)
        .map(|mut page| {
            if page.interval_seconds == 0 {
                page.next = page.last_success.unwrap_or(Timestamp::UNIX_EPOCH);
            }
            page
        })
        .collect()
}

pub(super) fn interval(demand: &[(u32, u32)]) -> u32 {
    demand.iter().map(|d| d.1).min().unwrap_or(0)
}

pub(crate) trait MapScanRead {
    fn map_scan_refreshed(&self, map: u32, limit: u32, since: Timestamp) -> bool;
    fn map_scan_demand(&self, map: u32, offset: u32) -> Vec<(u32, u32)>;
}
impl<Db: CtxDbRead> MapScanRead for Db {
    /// Require a contiguous fresh prefix, including the last short page for full scans.
    fn map_scan_refreshed(&self, map: u32, limit: u32, since: Timestamp) -> bool {
        let mut offset = 0u32;
        loop {
            let Some(p) = self
                .db_read_only()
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

    fn map_scan_demand(&self, map: u32, offset: u32) -> Vec<(u32, u32)> {
        self.db_read_only()
            .tab_monitoring_target()
            .map_id()
            .filter(map)
            .filter(|t| t.limit == 0 || offset < t.limit)
            .filter_map(|t| {
                let m = self.monitoring_find(t.monitoring_id).ok()?;
                matches!(m.status, Running | Finalizing(_))
                    .then_some((m.parent_id, t.interval_seconds))
            })
            .collect()
    }
}
pub(crate) trait MapScanWrite: MapScanRead {
    fn map_scan_enable(&self, map_id: u32, offset: u32);
    fn map_scan_replan(&self, map: u32);
    /// The dispatcher only runs while there are pages to scan or ghosts to fetch.
    fn map_scan_tick_sync(&self);
    fn map_scan_ingest(&self, map_id: u32, entries: &[Entry]) -> Result<(), String>;
}
impl<Db: CtxDbWrite> MapScanWrite for Db {
    fn map_scan_enable(&self, map_id: u32, offset: u32) {
        let interval_seconds = interval(&self.map_scan_demand(map_id, offset));
        if interval_seconds == 0 {
            return;
        }
        let db = self.db();
        if db
            .tab_scan_page()
            .by_offset()
            .filter((map_id, offset))
            .next()
            .is_none()
        {
            db.tab_scan_page().insert(MapScanPageV1 {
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
    fn map_scan_replan(&self, map: u32) {
        let db = self.db();
        for mut page in db.tab_scan_page().map_id().filter(map) {
            page.interval_seconds = interval(&self.map_scan_demand(map, page.offset));
            page.revision += 1;
            page.leased_until = Timestamp::UNIX_EPOCH;
            page.next = if page.interval_seconds == 0 {
                disabled_schedule()
            } else if page.next == disabled_schedule() {
                // Resume immediately, as before the index.
                page.last_success.unwrap_or(Timestamp::UNIX_EPOCH)
            } else {
                let planned = page.last_success.map_or(Timestamp::UNIX_EPOCH, |last| {
                    last + Duration::from_secs(page.interval_seconds.into())
                });
                // Replanning a shared map must not postpone an explicit refresh.
                page.next.min(planned)
            };
            db.tab_scan_page().id().update(page);
        }
        self.map_scan_enable(map, 0);
        // Expand one page at a time, never allocate based on an untrusted limit.
        if let Some(last) = db
            .tab_scan_page()
            .map_id()
            .filter(map)
            .max_by_key(|p| p.offset)
            && last.count == 100
            && let Some(next) = last.offset.checked_add(100)
        {
            self.map_scan_enable(map, next)
        }
        self.map_scan_tick_sync();
    }
    fn map_scan_tick_sync(&self) {
        let db = self.db();
        let scanning = db
            .tab_scan_page()
            .next()
            .filter(..disabled_schedule())
            .any(|p| p.interval_seconds != 0);
        if scanning || ghost::has_jobs(self) {
            if db.tab_scan_tick().id().find(1).is_none() {
                db.tab_scan_tick().insert(MapScanTickV1 {
                    id: 1,
                    scheduled_at: Duration::from_secs(1).into(),
                });
            }
        } else {
            db.tab_scan_tick().id().delete(1);
        }
    }
    fn map_scan_ingest(&self, map_id: u32, entries: &[Entry]) -> Result<(), String> {
        for r in entries {
            let user_id = self.user_id_or_insert(r.player)?;
            self.map_record_insert(MapRecordV1 {
                map_id,
                user_id,
                timestamp: r.timestamp,
                time: r.time,
            });
        }
        Ok(())
    }
}
pub(crate) trait MapScanUpdate: MapScanWrite {
    fn map_scan_request(&self, map: u32, limit: u32);
    /// Returns whether the result was still wanted.
    fn map_scan_complete(
        &self,
        lease: &MapScanPageV1,
        account: &CompetitionNadeoCredentialsV1,
        result: &Result<Vec<Entry>, Failure>,
    ) -> Result<bool, String>;
}
impl<Db: CtxDbWrite + spacetimedb::CtxWithTimestamp> MapScanUpdate for Db {
    fn map_scan_request(&self, map: u32, limit: u32) {
        for mut p in self.db().tab_scan_page().map_id().filter(map) {
            if p.interval_seconds != 0 && (limit == 0 || p.offset < limit) {
                p.next = self.timestamp();
                self.db().tab_scan_page().id().update(p);
            }
        }
    }
    fn map_scan_complete(
        &self,
        lease: &MapScanPageV1,
        account: &CompetitionNadeoCredentialsV1,
        result: &Result<Vec<Entry>, Failure>,
    ) -> Result<bool, String> {
        let Some(mut page) = self.db().tab_scan_page().id().find(lease.id) else {
            return Ok(false);
        };
        if page.revision != lease.revision || !self.nadeo_credentials_current(account) {
            return Ok(false);
        }
        let now = self.timestamp();
        let mut status = self
            .nadeo_account(account.competition_id)
            .ok_or("Missing account")?;
        page.leased_until = Timestamp::UNIX_EPOCH;
        match result {
            Ok(entries) => {
                self.map_scan_ingest(page.map_id, entries)?;
                page.count = entries.len() as u32;
                page.last_success = Some(now);
                page.last_start = Some(lease.claimed);
                page.failures = 0;
                page.error = None;
                status.error = None;
                // A newer request made during
                // HTTP must survive this response, even for long scan intervals.
                if page.next == lease.next {
                    page.next = now + Duration::from_secs(page.interval_seconds.into());
                }
                if page.count == 100
                    && let Some(next) = page.offset.checked_add(100)
                {
                    self.map_scan_enable(page.map_id, next)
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
        self.nadeo_account_update(status);
        self.db().tab_scan_page().id().update(page);
        Ok(true)
    }
}
trait MapScanClaim {
    fn map_scan_claim(&self) -> Option<(MapScanPageV1, CompetitionNadeoCredentialsV1, String)>;
}
impl<Db: CtxDbWrite + spacetimedb::CtxWithTimestamp + spacetimedb::CtxWithRng> MapScanClaim for Db {
    fn map_scan_claim(&self) -> Option<(MapScanPageV1, CompetitionNadeoCredentialsV1, String)> {
        let now = self.timestamp();
        let pages = self.db().tab_scan_page();
        let mut due = Vec::new();
        // Bound upgrade writes per tick even if many pages were paused before indexing.
        let mut migrations_left = 100;
        for mut page in pages.next().filter(..=now) {
            if page.interval_seconds == 0 {
                if migrations_left > 0 {
                    page.next = disabled_schedule();
                    pages.id().update(page);
                    migrations_left -= 1;
                }
            } else if page.leased_until <= now {
                due.push(page);
            }
        }
        due.sort_unstable_by_key(|p| (p.next, p.id));
        for mut page in due {
            let mut accounts: Vec<_> = self
                .map_scan_demand(page.map_id, page.offset)
                .into_iter()
                .filter_map(|(id, _)| self.nadeo_account(id))
                .filter(|a| a.retry_at <= now)
                .collect();
            accounts.sort_unstable_by_key(|a| a.competition_id);
            accounts.dedup_by_key(|a| a.competition_id);
            if accounts.is_empty() {
                continue;
            }
            let mut account = accounts.swap_remove(self.random::<u32>() as usize % accounts.len());
            let credentials = self.nadeo_credentials(account.competition_id)?;
            let uid = self.tm_map_find(page.map_id)?.uid;
            page.revision += 1;
            page.claimed = now;
            page.leased_until = now + Duration::from_secs(60);
            account.retry_at = now + Duration::from_secs(2);
            self.nadeo_account_update(account);
            return Some((
                self.db().tab_scan_page().id().update(page),
                credentials,
                uid,
            ));
        }
        None
    }
}

/// When the last work was sent to Nadeo and of which kind it was.
#[table(accessor=tab_nadeo_pace,vis_private)]
struct NadeoPaceV1 {
    #[primary_key]
    id: u8,
    last: Timestamp,
    page: bool,
}

enum Work {
    Page(Box<(MapScanPageV1, CompetitionNadeoCredentialsV1, String)>),
    Ghost(Box<ghost::GhostClaim>),
}

/// Hands out one page or one ghost every five seconds, over all competitions.
/// Results that wait for their last scans get a page every second, ghosts can wait for them.
fn dispatch(ctx: &ReducerContext) -> Option<Work> {
    let paces = ctx.db.tab_nadeo_pace();
    let pace = paces.id().find(0);
    let finishing = finishing(ctx);
    // A bit less than the ticks are apart, they never are exactly on time.
    let gap = Duration::from_millis(if finishing { 900 } else { 4900 });
    if pace.as_ref().is_some_and(|p| ctx.timestamp < p.last + gap) {
        return None;
    }
    let page = || ctx.map_scan_claim().map(|c| Work::Page(Box::new(c)));
    let ghost = || ghost::claim(ctx).map(|c| Work::Ghost(Box::new(c)));
    // Take turns, neither may starve the other.
    let work = if !finishing && pace.as_ref().is_some_and(|p| p.page) {
        ghost().or_else(page)
    } else {
        page().or_else(ghost)
    }?;
    let row = NadeoPaceV1 {
        id: 0,
        last: ctx.timestamp,
        page: matches!(work, Work::Page(_)),
    };
    if pace.is_some() {
        paces.id().update(row);
    } else {
        paces.insert(row);
    }
    Some(work)
}

pub(super) fn run(ctx: &mut ProcedureContext) -> Result<(), String> {
    match ctx.with_tx(|tx| dispatch(tx)) {
        Some(Work::Page(claim)) => {
            let (lease, mut account, uid) = *claim;
            let result = account.page(ctx, &uid, lease.offset);
            ctx.try_with_tx(|tx| {
                if tx.map_scan_complete(&lease, &account, &result)?
                    && lease.offset == 0
                    && let Ok(entries) = &result
                {
                    ghost::detect(tx, lease.map_id, entries)?;
                }
                Ok(())
            })
        }
        Some(Work::Ghost(mut claim)) => {
            let result = ghost::transfer(ctx, &mut claim);
            ctx.with_tx(|tx| ghost::complete(tx, &claim, &result));
            Ok(())
        }
        None => Ok(()),
    }
}

#[procedure]
fn map_scan_exec(ctx: &mut ProcedureContext, _tick: MapScanTickV1) -> Result<(), String> {
    if ctx.sender() != ctx.database_identity() {
        return Err("Only the scheduler may dispatch scans".into());
    }
    run(ctx)?;
    ctx.poll_leaderboard_completions();
    ctx.try_with_tx(|tx| tx.monitoring_check_pending())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_world::World;

    #[test]
    fn paused_pages_leave_the_schedule_and_resume_immediately() {
        let w = World::new();
        let id = super::super::tests::setup(&w, 100, 3600);
        complete_test_page(&w);
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(3_000_000));
        let map = w.as_owner(|ctx| {
            assert!(ctx.map_scan_claim().is_none());
            monitoring_pause(ctx, id)?;
            let pages = ctx.db.tab_scan_page();
            assert!(pages.next().filter(..disabled_schedule()).next().is_none());
            let mut page = pages.iter().next().unwrap();
            // Simulate a paused page written by the previous module.
            page.next = page.last_success.unwrap();
            let map = pages.id().update(page).map_id;
            assert!(ctx.map_scan_claim().is_none());
            assert!(pages.next().filter(..disabled_schedule()).next().is_none());
            Ok(map)
        });
        let coverage = map_scan_coverage(&w.test.anonymous_view_context(), map);
        assert_eq!(coverage[0].next, coverage[0].last_success.unwrap());
        w.as_owner(|ctx| {
            monitoring_start(ctx, id)?;
            assert!(ctx.db.tab_scan_tick().id().find(1).is_some());
            assert_eq!(ctx.map_scan_claim().unwrap().0.map_id, map);
            Ok(())
        });
    }

    #[test]
    fn overdue_page_can_be_reclaimed_only_after_its_lease_expires() {
        let w = World::new();
        super::super::tests::setup(&w, 100, 60);
        let first = w.as_owner(|ctx| Ok(ctx.map_scan_claim().unwrap().0));
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(59_000_000));
        w.as_owner(|ctx| {
            assert!(ctx.map_scan_claim().is_none());
            Ok(())
        });
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(1_000_000));
        w.as_owner(|ctx| {
            let retry = ctx.map_scan_claim().unwrap().0;
            assert_eq!(retry.id, first.id);
            assert!(retry.revision > first.revision);
            Ok(())
        });
    }

    #[test]
    fn publication_waits_for_a_successful_scan_after_the_cutoff() {
        use crate::{
            competition::node::NodeRead,
            leaderboard::{
                self, LeadearboardRead,
                completion::{self, LeaderboardFinalization},
            },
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
            ctx.leaderboard_begin_finalization(
                board.id(),
                Timestamp::from_micros_since_unix_epoch(1700000000000000),
            )?;
            let (page, account, _) = ctx.map_scan_claim().unwrap();
            ctx.map_scan_complete(&page, &account, &Err(Failure::Rate(30)))
        });
        let mut procedure = w.test.procedure_context(World::owner_auth());
        procedure.poll_leaderboard_completions();
        assert!(!w.test.anonymous_view_context().node_is_finished(board));
        // The page is due again after 10s, but its account is rate limited for 30s.
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(10_000_000));
        w.as_owner(|ctx| {
            assert!(ctx.map_scan_claim().is_none());
            Ok(())
        });
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(21_000_000));
        w.as_owner(|ctx| {
            let (page, account, _) = ctx.map_scan_claim().unwrap();
            ctx.map_scan_complete(&page, &account, &Ok(vec![]))
        });
        procedure.poll_leaderboard_completions();
        let cx = w.test.anonymous_view_context();
        assert!(cx.node_is_finished(board));
        assert_eq!(cx.node_resolve_output_data(board).unwrap()[0].time, 53145);
    }

    #[test]
    fn refresh_during_http_stays_due_after_success() {
        let w = World::new();
        let id = super::super::tests::setup(&w, 100, 3600);
        let (page, account, _) = w.as_owner(|ctx| Ok(ctx.map_scan_claim().unwrap()));
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(3_000_000));
        w.as_owner(|ctx| {
            monitoring_scan_now(ctx, id)?;
            ctx.map_scan_complete(&page, &account, &Ok(vec![]))?;
            let (fresh, _, _) = ctx.map_scan_claim().expect("refresh remains due");
            assert_eq!(fresh.id, page.id);
            assert!(fresh.revision > page.revision);
            Ok(())
        });
    }

    #[test]
    fn finishing_during_http_waits_for_an_immediate_second_request() {
        use crate::competition::node::NodeRead;
        let w = World::new();
        let id = super::super::tests::setup(&w, 100, 3600);
        let (page, account, _) = w.as_owner(|ctx| Ok(ctx.map_scan_claim().unwrap()));
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(3_000_000));
        w.as_owner(|ctx| {
            monitoring_finish(ctx, id)?;
            ctx.map_scan_complete(&page, &account, &Ok(vec![]))?;
            ctx.monitoring_check_pending()?;
            assert!(!ctx.node_is_finished(NodeHandle::MonitoringV1(id)));
            Ok(())
        });
        complete_test_page(&w);
        assert!(
            w.test
                .anonymous_view_context()
                .node_is_finished(NodeHandle::MonitoringV1(id))
        );
    }

    #[test]
    fn full_page_expands_and_a_stale_lease_cannot_publish() {
        let w = World::new();
        let id = super::super::tests::setup(&w, 0, 60);
        w.as_owner(|ctx| {
            let (page, account, _) = ctx.map_scan_claim().unwrap();
            let entries = (1..=100)
                .map(|id| Entry {
                    player: Uuid::from_u128(id),
                    time: 1000 + id as u32,
                    timestamp: ctx.timestamp,
                })
                .collect();
            ctx.map_scan_complete(&page, &account, &Ok(entries))?;
            let pages = ctx.db.tab_scan_page().map_id().filter(page.map_id);
            assert_eq!(pages.count(), 2);
            monitoring_pause(ctx, id)?;
            ctx.map_scan_complete(&page, &account, &Err(Failure::Rate(300)))?;
            let p = ctx.db.tab_scan_page().id().find(page.id).unwrap();
            assert_eq!(p.interval_seconds, 0);
            assert_eq!(p.failures, 0);
            assert!(ctx.db.tab_scan_tick().id().find(1).is_none());
            Ok(())
        })
    }
}

#[cfg(test)]
pub(super) fn complete_test_page(w: &crate::test_world::World) {
    w.as_owner(|ctx| {
        let (page, account, _) = ctx.map_scan_claim().unwrap();
        ctx.map_scan_complete(&page, &account, &Ok(vec![]))?;
        ctx.monitoring_check_pending()
    });
}

#[cfg(test)]
pub(super) fn ticking(ctx: &ReducerContext) -> bool {
    ctx.db.tab_scan_tick().id().find(1).is_some()
}
