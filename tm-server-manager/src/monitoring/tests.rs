use super::scan::MapScanRead;
use super::*;
use crate::{
    competition::node::NodeRead,
    pipeline::LbSettingsV3,
    test_world::{COMPETITION, World},
};
use spacetimedb::{
    Timestamp,
    http::{Body, Response},
};

pub(crate) fn setup(world: &World, limit: u32, interval: u32) -> u32 {
    let respond = |_: &spacetimedb::test_utils::TestContext, req: spacetimedb::http::Request| {
        let url = req.uri().to_string();
        let body = if url.contains("authentication/token/basic") {
            r#"{"accessToken":"access","refreshToken":"refresh"}"#
        } else if url.contains("maps/?mapUidList=abc") {
            r#" [{"mapUid":"abc","name":"Map","author":"00000000-0000-4000-8000-000000000001","authorScore":50000,"goldScore":51000,"silverScore":52000,"bronzeScore":53000}]"#
        } else {
            assert!(url.contains("/Personal_Best/map/abc/top?onlyWorld=true&offset=0&length=100"));
            r#"{"groupUid":"Personal_Best","mapUid":"abc","tops":[{"zoneName":"World","top":[{"accountId":"6ec3711d-a722-4bc3-b952-96e80410b7ff","position":51,"score":53145,"timestamp":1658783398}]}]}"#
        };
        Ok(Response::<()>::builder()
            .status(200)
            .body(Body::from_bytes(body.to_owned()))
            .unwrap())
    };
    let mut procedure = world
        .test
        .procedure_context_builder(World::owner_auth())
        .http(respond)
        .build();
    crate::nadeo::competition_nadeo_account_set(
        &mut procedure,
        COMPETITION,
        "server".into(),
        "test".into(),
    )
    .unwrap();
    let id = world.as_owner(|ctx| {
        monitoring_create(ctx, "Monitor".into(), COMPETITION, Vec2::ZERO, false)?;
        Ok(ctx
            .monitorings_with_competition(COMPETITION)
            .map(|m| m.id)
            .max()
            .unwrap())
    });
    monitoring_target_add(&mut procedure, id, "abc".into(), limit, interval).unwrap();
    world.as_owner(|ctx| {
        monitoring_configured(ctx, id)?;
        monitoring_start(ctx, id)
    });
    id
}

#[test]
fn anonymous_standings_follows_live_inputs_without_disclosing_other_records() {
    use crate::{
        competition::node::{node_leaderboard, node_leaderboard_at},
        leaderboard::competition_leaderboards,
        test_world::player,
    };
    let visitor = player(7);
    let world = World::new();
    let first = setup(&world, 100, 60);
    let second = setup(&world, 100, 60);
    let board = world.finished_leaderboard("Overall");
    let downstream = world.finished_leaderboard("Prizes");
    world.feed(board, NodeHandle::MonitoringV1(first), vec![]);
    world.feed(board, NodeHandle::MonitoringV1(second), vec![]);
    world.feed(downstream, board, vec![]);
    let check = |count: usize| {
        let ctx = world.test.view_context(World::user_auth(&visitor));
        assert_eq!(competition_monitorings(&ctx, COMPETITION).len(), count);
        assert_eq!(
            competition_leaderboards(&ctx, COMPETITION).len(),
            if count > 0 { 2 } else { 0 }
        );
        for node in [board, downstream] {
            let before = Timestamp::from_micros_since_unix_epoch(1);
            assert_eq!(
                node_leaderboard_at(&ctx, 8, node.split().1, before)
                    .map(|snapshot| snapshot.standings.entries.len()),
                (count > 0).then_some(0)
            );
            let result = node_leaderboard(&ctx, 8, node.split().1, "standings".into());
            if let Some(snapshot) = &result {
                assert!(snapshot.entries.iter().all(|e| e.get_node() == node));
            }
            for kind in ["input", "raw"] {
                assert!(node_leaderboard(&ctx, 8, node.split().1, kind.into()).is_none());
            }
            assert_eq!(
                result.map(|s| s.entries.len()),
                (count > 0).then_some(count)
            );
        }
        assert!(node_leaderboard(&ctx, 1, 1, "standings".into()).is_none());
        assert!(node_leaderboard(&ctx, 9, u32::MAX, "standings".into()).is_none());
    };
    check(2);
    world.as_owner(|ctx| monitoring_pause(ctx, second));
    check(2);
    world.as_owner(|ctx| monitoring_unconfigure(ctx, second));
    check(1);
    world.as_owner(|ctx| monitoring_configured(ctx, second));
    check(1);
    {
        let ctx = world.test.view_context(World::user_auth(&visitor));
        assert!(node_leaderboard(&ctx, 9, second, "standings".into()).is_none());
        assert!(node_leaderboard(&ctx, 9, first, "standings".into()).is_some());
        assert!(monitoring_targets(&ctx, first).is_empty());
        let owner = world.test.view_context(World::owner_auth());
        assert_eq!(competition_monitorings(&owner, COMPETITION).len(), 2);
        assert_eq!(monitoring_maps(&owner, second).len(), 1);
        assert!(monitoring_maps(&ctx, second).is_empty());
        assert_eq!(monitoring_maps(&ctx, first).len(), 1);
        assert_eq!(ctx.node_resolve_output_data(board).unwrap().len(), 2);
    }
    world.as_owner(|ctx| {
        monitoring_pause(ctx, first)?;
        monitoring_unconfigure(ctx, first)
    });
    check(0);
    world.as_owner(|ctx| monitoring_start(ctx, second));
    check(1);
    world.as_owner(|ctx| {
        ctx.monitoring_begin_finalization(
            second,
            Timestamp::from_micros_since_unix_epoch(1658783398000000),
        )
    });
    check(1);
    world.as_owner(|ctx| monitoring_accept_available(ctx, second));
    check(1);
}

#[test]
fn monitoring_maps_exposes_the_saved_map_and_author_for_this_monitor() {
    use crate::user::UserRead;

    let world = World::new();
    let id = setup(&world, 100, 60);
    let ctx = world.test.view_context(World::owner_auth());
    let maps = monitoring_maps(&ctx, id);
    assert_eq!(maps.len(), 1);
    assert_eq!(maps[0].id, monitoring_targets(&ctx, id)[0].map_id);
    assert_eq!(maps[0].name, "Map");
    assert_eq!(
        ctx.user_account_from_id(maps[0].author_user_id),
        Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap()
    );
    assert!(monitoring_maps(&ctx, id + 1).is_empty());
}

#[test]
fn bronze_fallback_includes_empty_maps_and_players_without_records() {
    use crate::pipeline::{
        evaluate_steps,
        steps::script::{LbScriptOutput, LbScriptSettings},
    };
    let world = World::new();
    let id = setup(&world, 100, 60);
    let monitor = NodeHandle::MonitoringV1(id);
    world.as_owner(|ctx| {
        monitoring_pause(ctx, id)?;
        monitoring_unconfigure(ctx, id)?;
        for i in 1..25 {
            let map = ctx.tm_map_insert(TabTmMap::new(
                format!("Map {i}"),
                format!("map{i}"),
                1,
                40000,
                45000,
                50000,
                60000 + i,
            ))?;
            ctx.db.tab_monitoring_target().insert(MonitoringTargetV1 {
                id: 0,
                monitoring_id: id,
                map_id: map.id,
                limit: 100,
                interval_seconds: 60,
                position: 0,
            });
        }
        monitoring_configured(ctx, id)
    });
    let board = world.finished_leaderboard("Tournament");
    world.feed(board, monitor, vec![]);
    let view = world.test.anonymous_view_context();
    let cx = LbContext::new(&view, board);
    assert_eq!(cx.monitored_map_ids().len(), 25);
    assert_eq!(cx.monitored_map_ids(), cx.at(monitor).monitored_map_ids());
    let mut entries = view.node_resolve_output_data(monitor).unwrap();
    let player = entries[0].user_id;
    let register = |id| LbEntry::new(id, LbEntryKind::Standing, 1, NodeHandle::RegistrationV1(1));
    entries.extend([register(player), register(player + 1)]);
    let script = |source: String| {
        LbSettingsV3::Script(LbScriptSettings {
            source,
            output: LbScriptOutput::Standings,
        })
    };
    let source = include_str!("../../../tm-server-manager-book/src/bronze_fallback.rhai");
    let rows = evaluate_steps(&cx, &[script(source.into())], entries.clone()).unwrap();
    // The first map's real 53145 is slower than bronze (53000). Never cap a driven time.
    let baseline = 53000 + 24 * 60000 + 300;
    assert_eq!(
        rows.iter()
            .map(|r| (r.user_id, r.time, r.position))
            .collect::<Vec<_>>(),
        vec![(player + 1, baseline, 1), (player, baseline + 145, 2)]
    );
    let mut fast = entries[0];
    fast.user_id = player + 2;
    fast.time = 50000;
    entries.push(fast);
    let rows = evaluate_steps(&cx, &[script(source.into())], entries.clone()).unwrap();
    assert_eq!(
        (rows[0].user_id, rows[0].time),
        (player + 2, baseline - 3000)
    );
    entries.remove(1);
    let rows = evaluate_steps(
        &cx,
        &[script(source.replace(
            "registered_only = false",
            "registered_only = true",
        ))],
        entries,
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].user_id, player + 1);
}

#[test]
fn shared_scans_and_pipeline_keep_achievement_time() {
    let world = World::new();
    let full = setup(&world, 0, 300);
    let fast = setup(&world, 100, 30);
    let origin = NodeHandle::MonitoringV1(full);
    let cx = world.test.anonymous_view_context();
    let rows = cx.node_resolve_output_data(origin).unwrap();
    assert_eq!(rows.len(), 1);
    let r = rows[0];
    assert_eq!((r.position, r.time), (1, 53145));
    let t = Timestamp::from_micros_since_unix_epoch(1658783398000000);
    assert_eq!(r.timestamp, Some(t));
    assert_eq!(scan::interval(&cx.map_scan_demand(r.map_id, 0)), 30);
    assert_eq!(scan::interval(&cx.map_scan_demand(r.map_id, 100)), 300);
    world.as_owner(|ctx| monitoring_pause(ctx, fast));
    let cx = world.test.anonymous_view_context();
    assert_eq!(scan::interval(&cx.map_scan_demand(r.map_id, 0)), 300);
    let target = world.finished_leaderboard("Cut");
    world.feed(
        target,
        origin,
        vec![LbSettingsV3::AchievedSince(
            t + std::time::Duration::from_secs(1),
        )],
    );
    assert!(
        world
            .test
            .anonymous_view_context()
            .node_resolve_output_data(target)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn finishing_freezes_the_cutoff_and_releases_only_this_monitors_demand() {
    use crate::record::{MapRecordV1, MapRecordWrite};
    let world = World::new();
    let id = setup(&world, 0, 30);
    let other = NodeHandle::MonitoringV1(setup(&world, 100, 90));
    let node = NodeHandle::MonitoringV1(id);
    let board = world.finished_leaderboard("Qualification");
    world.feed(board, node, vec![]);
    world.as_owner(|ctx| {
        let first = ctx.node_resolve_output_data(node)?[0];
        let cutoff = first.timestamp.unwrap();
        let delta = std::time::Duration::from_secs(1);
        let add = |time, timestamp| {
            ctx.map_record_insert(MapRecordV1 {
                map_id: first.map_id,
                user_id: first.user_id,
                time,
                timestamp,
            })
        };
        add(51000, cutoff + delta);
        ctx.monitoring_begin_finalization(id, cutoff)?;
        ctx.monitoring_check_pending()?;
        assert!(!ctx.node_is_finished(node));
        assert!(!ctx.node_is_finished(board));
        assert!(monitoring_unconfigure(ctx, id).is_err());
        assert_eq!(ctx.node_resolve_output_data(node)?[0].time, 53145);
        monitoring_accept_available(ctx, id)?;
        assert!(ctx.node_is_finished(node));
        assert!(ctx.node_is_finished(board));
        assert!(monitoring_start(ctx, id).is_err());
        assert!(monitoring_unconfigure(ctx, id).is_err());
        assert!(monitoring_finish(ctx, id).is_err());
        assert!(monitoring_accept_available(ctx, id).is_err());
        add(52000, cutoff - delta);
        assert_eq!(ctx.node_resolve_output_data(node)?[0].time, 53145);
        assert_eq!(ctx.node_resolve_output_data(board)?[0].time, 53145);
        assert_eq!(ctx.node_resolve_output_data(other)?[0].time, 51000);
        assert_eq!(scan::interval(&ctx.map_scan_demand(first.map_id, 0)), 90);
        assert!(ctx.map_scan_demand(first.map_id, 100).is_empty());
        Ok(())
    });
}

#[test]
fn configuring_input_blocks_publication() {
    use crate::leaderboard::completion::{leaderboard_finish, tests::manual_board};
    let w = World::new();
    let id = setup(&w, 100, 60);
    let board = manual_board(&w);
    w.feed(board, NodeHandle::MonitoringV1(id), vec![]);
    w.as_owner(|ctx| {
        monitoring_pause(ctx, id)?;
        monitoring_unconfigure(ctx, id)?;
        assert!(
            leaderboard_finish(ctx, board.id())
                .unwrap_err()
                .contains("Configure monitoring")
        );
        assert!(!ctx.node_is_finished(board));
        Ok(())
    });
}

#[test]
fn monitor_freezing_during_publication_keeps_the_earlier_board_cutoff() {
    use crate::{
        leaderboard::completion::{LeaderboardFinalization, tests::manual_board},
        record::{MapRecordV1, MapRecordWrite},
    };
    let w = World::new();
    let id = setup(&w, 100, 60);
    let node = NodeHandle::MonitoringV1(id);
    let board = manual_board(&w);
    w.feed(board, node, vec![]);
    w.as_owner(|ctx| {
        let first = ctx.node_resolve_output_data(node)?[0];
        let cutoff = first.timestamp.unwrap();
        let later = cutoff + std::time::Duration::from_secs(10);
        ctx.leaderboard_begin_finalization(board.id(), cutoff)?;
        assert!(!ctx.node_is_finished(board));
        let monitor = ctx.monitoring_find(id)?;
        assert!(
            targets::record_edit(ctx, monitor)
                .unwrap_err()
                .contains("leaderboard")
        );
        ctx.map_record_insert(MapRecordV1 {
            map_id: first.map_id,
            user_id: first.user_id,
            time: 50000,
            timestamp: later,
        });
        ctx.monitoring_begin_finalization(id, later)?;
        Ok(())
    });
    scan::complete_test_page(&w);
    let cx = w.test.anonymous_view_context();
    assert!(cx.node_is_finished(board));
    assert_eq!(cx.node_resolve_output_data(board).unwrap()[0].time, 53145);
    assert_eq!(cx.node_resolve_output_data(node).unwrap()[0].time, 50000);
}

#[test]
fn schedule_finishes_paused_monitor_after_fresh_scan() {
    scheduled_finish(false);
}

#[test]
fn failed_schedule_retries_at_original_cutoff_without_starting_the_monitor() {
    scheduled_finish(true);
}

fn scheduled_finish(retry: bool) {
    use crate::{
        competition::connection::{self, ConnectionKind, ConnectionRead},
        schedule::{self, ScheduleRead},
    };
    let w = World::new();
    let id = setup(&w, 100, 60);
    let node = NodeHandle::MonitoringV1(id);
    let source = w.as_owner(|ctx| {
        monitoring_pause(ctx, id)?;
        schedule::schedule_create(ctx, "Deadline".into(), COMPETITION, Vec2::ZERO, 0, false)?;
        let schedule = ctx
            .schedules_with_competition(COMPETITION)
            .next()
            .unwrap()
            .id;
        schedule::schedule_configured(ctx, schedule)?;
        Ok(NodeHandle::ScheduleV1(schedule))
    });
    let mut procedure = w.test.procedure_context(World::owner_auth());
    connection::connection_create(&mut procedure, source, node, ConnectionKind::Action).unwrap();
    let cutoff = w.as_owner(|ctx| {
        let connection = ctx.connection_origins_of(node).next().unwrap().id;
        connection::connection_configured(ctx, connection)?;
        if retry {
            monitoring_unconfigure(ctx, id)?;
        }
        schedule::schedule_manual_run(ctx, source.id())?;
        assert_eq!(ctx.node_is_finished(source), !retry);
        assert_eq!(
            ctx.connection_origins_of(node)
                .next()
                .unwrap()
                .is_resolved(),
            !retry
        );
        Ok(ctx.timestamp)
    });
    if retry {
        w.test
            .clock
            .advance(spacetimedb::TimeDuration::from_micros(5_000_000));
    }
    w.as_owner(|ctx| {
        if retry {
            let failure = ctx.schedule_failure(source.id()).unwrap();
            assert_eq!(failure.cutoff, cutoff);
            assert!(!failure.error.is_empty());
            schedule::schedule_manual_run(ctx, source.id())?;
            assert_eq!(ctx.schedule_failure(source.id()).unwrap().cutoff, cutoff);
            monitoring_configured(ctx, id)?;
            schedule::schedule_manual_run(ctx, source.id())?;
        }
        assert!(ctx.schedule_failure(source.id()).is_none());
        assert!(ctx.node_is_finished(source));
        assert!(
            ctx.connection_origins_of(node)
                .next()
                .unwrap()
                .is_resolved()
        );
        assert!(matches!(ctx.monitoring_find(id)?.status, Finalizing(at) if at == cutoff));
        Ok(())
    });
    scan::complete_test_page(&w);
    assert!(w.test.anonymous_view_context().node_is_finished(node));
}

#[test]
fn live_edits_preserve_slots_and_shared_demand_and_reject_stale_saves() {
    use targets::monitoring_targets_set;
    let world = World::new();
    let id = setup(&world, 100, 60);
    let other = setup(&world, 100, 90);
    let read = || {
        world
            .test
            .anonymous_view_context()
            .monitoring_targets(id)
            .collect::<Vec<_>>()
    };
    let original = read().remove(0);
    let input = |target_id, uid: &str| MonitoringTargetInput {
        target_id,
        map_uid: uid.into(),
        limit: 100,
        interval_seconds: 60,
    };
    let respond = |_: &spacetimedb::test_utils::TestContext, req: spacetimedb::http::Request| {
        let url = req.uri().to_string();
        let body = if url.contains("authentication/token/basic") {
            r#"{"accessToken":"access","refreshToken":"refresh"}"#
        } else if url.contains("mapUidList=def") {
            r#"[{"mapUid":"def","name":"Second","author":"00000000-0000-4000-8000-000000000001","authorScore":50000,"goldScore":51000,"silverScore":52000,"bronzeScore":53000}]"#
        } else if url.contains("/map/def/top") {
            r#"{"groupUid":"Personal_Best","mapUid":"def","tops":[{"zoneName":"World","top":[]}]}"#
        } else {
            assert!(url.contains("mapUidList=unknown"));
            "[]"
        };
        Ok(Response::<()>::builder()
            .status(200)
            .body(Body::from_bytes(body.to_owned()))
            .unwrap())
    };
    let mut procedure = world
        .test
        .procedure_context_builder(World::owner_auth())
        .http(respond)
        .build();
    let mut save =
        |revision, targets| monitoring_targets_set(&mut procedure, id, revision, targets);
    let slot = Some(original.id);
    let foreign = world
        .test
        .anonymous_view_context()
        .monitoring_targets(other)
        .next()
        .unwrap();
    assert!(save(1, vec![input(Some(foreign.id), "abc")]).is_err());
    assert!(save(1, vec![input(slot, "abc"), input(slot, "def")]).is_err());
    assert!(save(1, vec![]).is_err());
    assert!(save(1, vec![input(slot, "abc"), input(None, "abc")]).is_err());
    assert!(save(1, vec![input(slot, "def"), input(None, "unknown")]).is_err());
    assert_eq!(read()[0].map_id, original.map_id);
    save(1, vec![input(slot, "def"), input(None, "abc")]).unwrap();
    let rows = read();
    let second = rows[0].map_id;
    assert_eq!(rows[0].id, original.id);
    assert_eq!((rows[0].position, rows[1].position), (1, 2));
    assert!(save(1, vec![input(slot, "def")]).is_err());
    {
        let view = world.test.anonymous_view_context();
        let cx = LbContext::new(&view, NodeHandle::MonitoringV1(id));
        assert_eq!(
            cx.monitored_map_ids_ordered(),
            vec![second, original.map_id]
        );
        assert_eq!(cx.monitored_map_ids(), vec![original.map_id, second]);
    }
    save(2, vec![input(Some(rows[1].id), "abc"), input(slot, "def")]).unwrap();
    assert_eq!(read()[1].id, original.id);
    save(3, vec![input(slot, "def")]).unwrap();
    world.as_owner(|ctx| {
        assert!(matches!(ctx.monitoring_find(id)?.status, Running));
        assert_eq!(scan::interval(&ctx.map_scan_demand(original.map_id, 0)), 90);
        assert_eq!(scan::interval(&ctx.map_scan_demand(second, 0)), 60);
        assert_eq!(ctx.monitoring_targets(other).count(), 1);
        monitoring_pause(ctx, id)
    });
    save(4, vec![input(slot, "def")]).unwrap();
    world.as_owner(|ctx| {
        assert!(ctx.map_scan_demand(second, 0).is_empty());
        monitoring_start(ctx, id)?;
        monitoring_finish(ctx, id)
    });
    assert!(save(5, vec![input(slot, "def")]).is_err());
    world.as_owner(|ctx| monitoring_accept_available(ctx, id));
    assert!(save(5, vec![input(slot, "def")]).is_err());
}

#[test]
fn legacy_zero_positions_follow_map_ids_until_first_save() {
    let world = World::new();
    let id = setup(&world, 100, 60);
    world.as_owner(|ctx| {
        let table = ctx.db.tab_monitoring_target();
        let mut first = ctx.monitoring_targets(id).next().unwrap();
        first.position = 0;
        let old = first.map_id;
        let next = ctx
            .tm_map_insert(TabTmMap::new("New".into(), "new".into(), 1, 1, 2, 3, 4))?
            .id;
        first.map_id = next;
        table.id().update(first);
        table.insert(MonitoringTargetV1 {
            id: 0,
            monitoring_id: id,
            map_id: old,
            limit: 100,
            interval_seconds: 60,
            position: 0,
        });
        assert_eq!(
            ctx.monitoring_targets(id)
                .map(|t| (t.position, t.map_id))
                .collect::<Vec<_>>(),
            vec![(1, old), (2, next)]
        );
        Ok(())
    });
}
