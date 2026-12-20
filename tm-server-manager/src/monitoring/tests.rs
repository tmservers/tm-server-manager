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

pub(super) fn setup(world: &World, limit: u32, interval: u32) -> u32 {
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
