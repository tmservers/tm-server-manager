//! Global set of observed personal bests. A repeat scan inserts exactly the same
//! row, so the datastore's set semantics eliminate duplicates even across competitions.
use spacetimedb::{
    AnonymousViewContext, CtxDbRead, CtxDbWrite, Query, Table, Timestamp, table, view,
};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[table(accessor = tab_map_record, vis_private,
    index(accessor = by_map_user, hash(columns = [map_id, user_id])))]
pub struct MapRecordV1 {
    #[index(hash)]
    pub map_id: u32,
    pub user_id: u32,
    /// Achievement time reported by Nadeo.
    pub timestamp: Timestamp,
    /// Milliseconds driven.
    pub time: u32,
}

/// Opt in to the full achievement history only for timeline and graph clients.
#[view(accessor = map_record_history, public)]
fn map_record_history(ctx: &AnonymousViewContext, map_id: u32) -> impl Query<MapRecordV1> {
    ctx.from.tab_map_record().filter(|r| r.map_id.eq(map_id))
}

#[view(accessor = map_player_records, public)]
fn map_player_records(ctx: &AnonymousViewContext, map_id: u32, user_id: u32) -> Vec<MapRecordV1> {
    ctx.map_records_for_player(map_id, user_id).collect()
}

/// Only one row per player crosses the subscription boundary.
#[view(accessor = map_records, public)]
fn map_records(ctx: &AnonymousViewContext, map_id: u32) -> Vec<MapRecordV1> {
    ctx.map_standings(map_id, None)
}

#[view(accessor = map_leaderboard_at, public)]
fn map_leaderboard_at(
    ctx: &AnonymousViewContext,
    map_id: u32,
    timestamp: Timestamp,
) -> Vec<MapRecordV1> {
    ctx.map_standings(map_id, Some(timestamp))
}

pub(crate) trait MapRecordRead {
    fn map_records_for_player(
        &self,
        map_id: u32,
        user_id: u32,
    ) -> impl Iterator<Item = MapRecordV1>;
    /// Apply the cutoff before taking personal bests so a later improvement cannot hide an eligible time.
    fn map_standings(&self, map_id: u32, cutoff: Option<Timestamp>) -> Vec<MapRecordV1>;
}

impl<Db: CtxDbRead> MapRecordRead for Db {
    fn map_records_for_player(
        &self,
        map_id: u32,
        user_id: u32,
    ) -> impl Iterator<Item = MapRecordV1> {
        self.db_read_only()
            .tab_map_record()
            .by_map_user()
            .filter((map_id, user_id))
    }
    fn map_standings(&self, map_id: u32, cutoff: Option<Timestamp>) -> Vec<MapRecordV1> {
        let mut best = HashMap::new();
        let key = |r: &MapRecordV1| (r.time, r.timestamp, r.user_id);
        for record in self.db_read_only().tab_map_record().map_id().filter(map_id) {
            if cutoff.is_some_and(|t| record.timestamp > t) {
                continue;
            }
            let old = best.entry(record.user_id).or_insert(record);
            if key(&record) < key(old) {
                *old = record;
            }
        }
        let mut entries: Vec<_> = best.into_values().collect();
        entries.sort_unstable_by_key(key);
        entries
    }
}
pub(crate) trait MapRecordWrite: MapRecordRead {
    fn map_record_insert(&self, record: MapRecordV1);
}
impl<Db: CtxDbWrite> MapRecordWrite for Db {
    fn map_record_insert(&self, record: MapRecordV1) {
        self.db().tab_map_record().insert(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replayed_and_out_of_order_pages_keep_the_eligible_best() {
        let world = crate::test_world::World::new();
        world.as_owner(|ctx| {
            let at = Timestamp::from_micros_since_unix_epoch;
            let row = |map_id, user_id, t, time| MapRecordV1 {
                map_id,
                user_id,
                timestamp: at(t),
                time,
            };
            let first = row(1, 1, 1, 200);
            let second = row(1, 2, 2, 200);
            let improved = row(1, 2, 3, 150);
            for r in [improved, second, first, improved, row(2, 1, 1, 100)] {
                ctx.map_record_insert(r);
            }
            assert_eq!(ctx.map_records_for_player(1, 2).count(), 2);
            assert_eq!(ctx.map_standings(1, Some(at(2))), [first, second]);
            assert_eq!(ctx.map_standings(1, None), [improved, first]);
            Ok(())
        });
        let cx = world.test.anonymous_view_context();
        let current = map_records(&cx, 1);
        assert_eq!(current.len(), 2);
        assert_eq!(current[0].time, 150);
        assert_eq!(map_player_records(&cx, 1, 2).len(), 2);
        assert_eq!(cx.db.tab_map_record().map_id().filter(1u32).count(), 3);
    }
}
