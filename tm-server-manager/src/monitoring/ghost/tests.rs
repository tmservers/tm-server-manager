use super::*;
use crate::{
    monitoring::tests::setup,
    test_world::{COMPETITION, World, player},
};
use spacetimedb::{
    TimeDuration,
    http::{Body, Response},
};
use std::{cell::RefCell, rc::Rc};

const NADEO_MAP: &str = "11f05603-58f4-4289-b643-d88e4d757015";

/// Nadeo and the bucket. Tests change what they answer and read what they were asked.
#[derive(Default)]
struct Remote {
    /// Player, time and date in seconds, fastest first.
    board: Vec<(u32, u32, i64)>,
    /// Times the record lookup reports instead of the ones on the board.
    lookup: Vec<(u32, u32)>,
    lookup_status: Option<u16>,
    /// The access tokens of the account expired.
    expired: bool,
    core_refresh_status: Option<u16>,
    download_status: Option<u16>,
    upload_status: Option<u16>,
    clones: bool,
    map_type: Option<&'static str>,
    uploads: Vec<(String, String, Vec<u8>)>,
    requests: Vec<String>,
}

struct Archive {
    world: World,
    remote: Rc<RefCell<Remote>>,
    monitor: u32,
}

impl Archive {
    fn new(board: &[(u32, u32, i64)]) -> Self {
        let world = World::new();
        let monitor = setup(&world, 100, 3600);
        for (key, value) in [
            ("S3_ENDPOINT", "https://account.r2.example"),
            ("S3_BUCKET", "bucket"),
            ("S3_ACCESS_KEY", "access"),
            ("S3_SECRET_KEY", "secret"),
        ] {
            world.test.set_env(key, value).unwrap();
        }
        let remote = Remote {
            board: board.to_vec(),
            ..Default::default()
        };
        Archive {
            world,
            remote: Rc::new(RefCell::new(remote)),
            monitor,
        }
    }

    /// Lets the dispatcher tick `seconds` times, a second apart.
    fn run(&self, seconds: u32) {
        for _ in 0..seconds {
            self.world
                .test
                .clock
                .advance(TimeDuration::from_micros(1_000_000));
            // A procedure keeps the time it started at.
            let remote = self.remote.clone();
            let mut procedure = self
                .world
                .test
                .procedure_context_builder(World::owner_auth())
                .http(move |_, req| Ok(remote.borrow_mut().answer(req)))
                .build();
            scan::run(&mut procedure).unwrap();
        }
    }

    fn scan_now(&self) {
        self.world
            .as_owner(|ctx| monitoring_scan_now(ctx, self.monitor));
    }

    fn map(&self) -> u32 {
        self.world
            .as_owner(|ctx| Ok(ctx.monitoring_targets(self.monitor).next().unwrap().map_id))
    }

    /// What clients see, by time.
    fn ghosts(&self) -> Vec<MapGhost> {
        let mut ghosts = map_ghosts(&self.world.test.anonymous_view_context(), self.map());
        ghosts.sort_by_key(|g| g.time);
        ghosts
    }

    /// How often the queued ghosts were tried and why it failed.
    fn attempts(&self) -> Vec<(u32, Option<String>)> {
        self.world.as_owner(|ctx| {
            let jobs = ctx.db.tab_ghost_job();
            Ok(jobs.iter().map(|j| (j.attempts, j.error)).collect())
        })
    }

    fn pages(&self) -> usize {
        let remote = self.remote.borrow();
        let pages = remote.requests.iter().filter(|r| r.contains("/top?"));
        pages.count()
    }

    fn states(&self) -> Vec<(u32, &'static str)> {
        self.ghosts()
            .into_iter()
            .map(|g| {
                let state = match g.state {
                    GhostState::Queued => "queued",
                    GhostState::Archived(_) => "archived",
                    GhostState::Superseded => "superseded",
                    GhostState::Secret => "secret",
                    GhostState::Failed(_) => "failed",
                };
                (g.time, state)
            })
            .collect()
    }
}

impl Remote {
    fn answer(&mut self, req: Request<Body>) -> Response<Body> {
        let url = req.uri().to_string();
        self.requests.push(format!("{} {url}", req.method()));
        let mut status = 200;
        let token = req.headers().get("authorization");
        let token = token.map_or("", |t| t.to_str().unwrap()).to_owned();
        if url.contains("nadeo")
            && !url.contains("/authentication/")
            && self.expired
            && !token.contains("fresh")
        {
            return Response::builder().status(401).body(Body::empty()).unwrap();
        }
        let body = if url.contains("/top?onlyWorld=true") {
            let top: Vec<_> = self
                .board
                .iter()
                .map(|(p, time, at)| {
                    format!(
                        r#"{{"accountId":"{}","score":{time},"timestamp":{at}}}"#,
                        player(*p)
                    )
                })
                .collect();
            format!(
                r#"{{"groupUid":"Personal_Best","mapUid":"abc","tops":[{{"zoneName":"World","top":[{}]}}]}}"#,
                top.join(",")
            )
            .into_bytes()
        } else if url.contains("/maps/?mapUidList=abc") {
            let kind = self.map_type.unwrap_or(r"TrackMania\\TM_Race");
            format!(
                r#"[{{"mapUid":"abc","mapId":"{NADEO_MAP}","mapType":"{kind}","hasClones":{},"name":"Map","author":"{}","authorScore":1,"goldScore":2,"silverScore":3,"bronzeScore":4}}]"#,
                self.clones,
                player(1)
            )
            .into_bytes()
        } else if url.contains("/token/refresh") {
            let audience = req.into_body().into_string_lossy();
            if audience.contains("NadeoServices") {
                status = self.core_refresh_status.unwrap_or(200);
            }
            br#"{"accessToken":"fresh","refreshToken":"fresh"}"#.to_vec()
        } else if url.contains("/v2/mapRecords/by-account/") {
            assert!(url.contains(NADEO_MAP));
            status = self.lookup_status.unwrap_or(200);
            let (p, time, _) = *self
                .board
                .iter()
                .find(|(p, ..)| url.contains(&player(*p)))
                .unwrap();
            let time = self
                .lookup
                .iter()
                .find(|(other, _)| *other == p)
                .map_or(time, |(_, time)| *time);
            format!(
                r#"[{{"accountId":"{}","recordScore":{{"respawnCount":0,"score":0,"time":{time}}},"url":"https://core.example/mapRecords/{p}-{time}/replay"}}]"#,
                player(p)
            )
            .into_bytes()
        } else if url.ends_with("/replay") {
            assert!(
                !req.headers().contains_key("authorization"),
                "a file host does not get the token"
            );
            status = self.download_status.unwrap_or(200);
            format!("GBX {url}").into_bytes()
        } else {
            assert_eq!(req.method(), "PUT", "unexpected request {url}");
            status = self.upload_status.unwrap_or(200);
            let name = req.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .to_owned();
            self.uploads
                .push((url, name, req.into_body().into_bytes().to_vec()));
            b"<Error><Code>AccessDenied</Code></Error>".to_vec()
        };
        Response::builder()
            .status(status)
            .body(Body::from_bytes(body))
            .unwrap()
    }
}

#[test]
fn record_ids_are_valid_and_tell_records_apart() {
    let at = |s: i64| Timestamp::from_micros_since_unix_epoch(s * 1_000_000);
    let now = 1_766_686_538;
    let mut seen = std::collections::HashSet::new();
    for map in [0, 1, 2, u32::MAX] {
        for user in [0, 1, 2, 1 << 30, u32::MAX] {
            for date in [now, now + 1] {
                let id = record_id(map, user, at(date));
                assert!(seen.insert(id), "{map} {user} {date} is not unique");
                assert_eq!(record_date(id), at(date));
                assert_eq!(id, record_id(map, user, at(date)));
                let text = id.to_string();
                assert_eq!(&text[14..15], "7");
                assert!("89ab".contains(&text[19..20]));
            }
        }
    }
}

#[test]
fn archives_only_the_top_three_and_each_ghost_once() {
    let archive = Archive::new(&[(1, 100, 10), (2, 200, 20), (3, 300, 20), (4, 400, 30)]);
    archive.run(30);
    let expected = [(100, "archived"), (200, "archived"), (300, "archived")];
    assert_eq!(archive.states(), expected);
    archive.scan_now();
    archive.run(30);
    assert_eq!(archive.states(), expected);

    let remote = archive.remote.borrow();
    assert_eq!(remote.uploads.len(), 3);
    for (ghost, player) in archive.ghosts().iter().zip(1..) {
        let key = format!("ghosts/{}.Ghost.Gbx", ghost.id);
        // Clients find the file with the ghost of this record by its ID.
        let (_, _, bytes) = remote
            .uploads
            .iter()
            .find(|(url, ..)| *url == format!("https://account.r2.example/bucket/{key}"))
            .unwrap();
        assert_eq!(
            bytes,
            format!(
                "GBX https://core.example/mapRecords/{player}-{}/replay",
                ghost.time
            )
            .as_bytes()
        );
        let GhostState::Archived(file) = &ghost.state else {
            panic!()
        };
        assert_eq!(file.size as usize, bytes.len());
    }
}

#[test]
fn ghosts_that_leave_the_top_three_stay() {
    let archive = Archive::new(&[(1, 100, 10), (2, 200, 20), (3, 300, 20)]);
    archive.run(30);
    // The third player falls to fourth place and the second one improves.
    archive.remote.borrow_mut().board = vec![(4, 50, 40), (1, 100, 10), (2, 150, 50), (3, 300, 20)];
    archive.scan_now();
    archive.run(30);
    let archived = [50, 100, 150, 200, 300].map(|time| (time, "archived"));
    assert_eq!(archive.states(), archived);
    assert_eq!(archive.remote.borrow().uploads.len(), 5);
}

#[test]
fn a_replaced_ghost_is_never_stored_as_the_old_record() {
    let archive = Archive::new(&[(1, 100, 10)]);
    archive.remote.borrow_mut().lookup = vec![(1, 90)];
    archive.run(20);
    assert_eq!(archive.states(), [(100, "superseded")]);
    assert!(archive.remote.borrow().uploads.is_empty());
    archive.remote.borrow_mut().board = vec![(1, 90, 60)];
    archive.scan_now();
    archive.run(20);
    assert_eq!(archive.states(), [(90, "archived"), (100, "superseded")]);
}

#[test]
fn secret_records_and_other_kinds_of_maps_are_not_downloaded() {
    let secret = Archive::new(&[(1, 100, 10)]);
    secret.remote.borrow_mut().lookup = vec![(1, u32::MAX)];
    let stunt = Archive::new(&[(1, 100, 10)]);
    stunt.remote.borrow_mut().map_type = Some(r"TrackMania\\TM_Stunt");
    for (archive, state) in [(&secret, "secret"), (&stunt, "failed")] {
        archive.run(20);
        assert_eq!(archive.states(), [(100, state)]);
        let remote = archive.remote.borrow();
        assert!(!remote.requests.iter().any(|r| r.ends_with("/replay")));
    }
}

#[test]
fn maps_with_clones_ask_for_their_own_mode() {
    for (clones, mode) in [(false, "TimeAttack"), (true, "TimeAttackClone")] {
        let archive = Archive::new(&[(1, 100, 10)]);
        archive.remote.borrow_mut().clones = clones;
        archive.run(20);
        assert_eq!(archive.states(), [(100, "archived")]);
        let remote = archive.remote.borrow();
        let lookup = remote.requests.iter().find(|r| r.contains("/v2/")).unwrap();
        assert!(lookup.ends_with(&format!("gameMode={mode}")), "{lookup}");
    }
}

#[test]
fn a_dead_core_login_stops_neither_the_scans_nor_the_other_ghosts() {
    let archive = Archive::new(&[(1, 100, 10), (2, 200, 20), (3, 300, 20)]);
    archive.remote.borrow_mut().expired = true;
    archive.remote.borrow_mut().core_refresh_status = Some(401);
    archive.run(20);
    let reason = Some("Map lookup: Nadeo authentication required".into());
    assert_eq!(archive.attempts(), vec![(1, reason); 3]);
    let pages = archive.pages();
    archive.scan_now();
    archive.run(10);
    assert_eq!(archive.pages(), pages + 1);
}

#[test]
fn a_scan_that_renews_its_login_keeps_the_core_login_alive() {
    let archive = Archive::new(&[]);
    archive.remote.borrow_mut().expired = true;
    archive.run(1);
    let refreshed = |r: &&String| r.contains("token/refresh");
    let refreshes = archive
        .remote
        .borrow()
        .requests
        .iter()
        .filter(refreshed)
        .count();
    assert_eq!(refreshes, 2);
    // A ghost found later uses the renewed core login without another refresh.
    archive.remote.borrow_mut().board = vec![(1, 100, 10)];
    archive.remote.borrow_mut().core_refresh_status = Some(401);
    archive.scan_now();
    archive.run(20);
    assert_eq!(archive.states(), [(100, "archived")]);
}

#[test]
fn a_refused_lookup_tells_the_reason_and_tries_again() {
    let archive = Archive::new(&[(1, 100, 10)]);
    archive.remote.borrow_mut().lookup_status = Some(403);
    archive.run(20);
    let reason = Some("Record lookup: Refused by Nadeo".into());
    assert_eq!(archive.attempts(), [(1, reason)]);
    archive.remote.borrow_mut().lookup_status = None;
    archive.run(80);
    assert_eq!(archive.states(), [(100, "archived")]);
}

#[test]
fn the_address_cloudflare_shows_works_as_the_endpoint() {
    let archive = Archive::new(&[(1, 100, 10)]);
    let shown = "https://account.r2.example/bucket";
    archive.world.test.set_env("S3_ENDPOINT", shown).unwrap();
    archive.run(20);
    let file = format!("{shown}/ghosts/{}.Ghost.Gbx", archive.ghosts()[0].id);
    assert_eq!(archive.remote.borrow().uploads[0].0, file);
}

#[test]
fn a_refused_download_retries_without_blaming_the_account() {
    let archive = Archive::new(&[(1, 100, 10)]);
    archive.remote.borrow_mut().download_status = Some(403);
    archive.run(20);
    assert_eq!(archive.states(), [(100, "queued")]);
    archive.world.as_owner(|ctx| {
        assert_eq!(ctx.nadeo_account(COMPETITION).unwrap().error, None);
        Ok(())
    });
    let refreshed = |r: &String| r.contains("token/refresh");
    assert!(!archive.remote.borrow().requests.iter().any(refreshed));
    archive.remote.borrow_mut().download_status = None;
    archive.run(70);
    assert_eq!(archive.states(), [(100, "archived")]);
}

#[test]
fn a_failed_upload_gives_up_in_the_end_and_a_manual_scan_tries_again() {
    let archive = Archive::new(&[(1, 100, 10)]);
    archive.remote.borrow_mut().upload_status = Some(500);
    archive.run(20);
    assert_eq!(archive.states(), [(100, "queued")]);
    let reason = Some("Upload: HTTP 500 AccessDenied".into());
    assert_eq!(archive.attempts(), [(1, reason)]);
    for _ in 0..MAX_ATTEMPTS {
        archive
            .world
            .test
            .clock
            .advance(TimeDuration::from_micros(3 * 3600 * 1_000_000));
        archive.run(10);
    }
    assert_eq!(archive.states(), [(100, "failed")]);
    let uploads = archive.remote.borrow().uploads.clone();
    assert_eq!(uploads.len(), MAX_ATTEMPTS as usize);
    // Every attempt overwrites the same file.
    assert!(uploads.iter().all(|u| u.0 == uploads[0].0));

    archive.remote.borrow_mut().upload_status = None;
    archive.scan_now();
    archive.run(20);
    assert_eq!(archive.states(), [(100, "archived")]);
}

#[test]
fn a_monitor_finishes_before_its_ghosts_and_they_still_arrive() {
    let archive = Archive::new(&[(1, 100, 10), (2, 200, 20), (3, 300, 20)]);
    let tick = || {
        archive
            .world
            .as_owner(|ctx| Ok(crate::monitoring::scan::ticking(ctx)))
    };
    archive
        .world
        .as_owner(|ctx| monitoring_finish(ctx, archive.monitor));
    archive.run(2);
    archive.world.as_owner(|ctx| {
        ctx.monitoring_check_pending()?;
        assert!(ctx.monitoring_find(archive.monitor)?.is_finished());
        Ok(())
    });
    assert!(archive.states().iter().all(|(_, s)| *s == "queued"));
    assert!(tick(), "queued ghosts keep the dispatcher alive");
    archive.run(30);
    assert!(archive.states().iter().all(|(_, s)| *s == "archived"));
    assert!(!tick(), "nothing is left to do");
}

#[test]
fn work_is_always_five_seconds_apart_and_final_scans_go_first() {
    let archive = Archive::new(&[(1, 100, 10), (2, 200, 20), (3, 300, 20)]);
    let work = || {
        let remote = archive.remote.borrow();
        let pages = remote.requests.iter().filter(|r| r.contains("/top?"));
        (pages.count(), remote.uploads.len())
    };
    archive.run(1);
    assert_eq!(work(), (1, 0));
    archive.run(4);
    assert_eq!(work(), (1, 0));
    // Always due from here on, so pages and ghosts take turns.
    let mut seen = vec![];
    for _ in 0..4 {
        archive.scan_now();
        archive.run(5);
        seen.push(work());
    }
    assert_eq!(seen, [(1, 1), (2, 1), (2, 2), (3, 2)]);
    archive
        .world
        .as_owner(|ctx| monitoring_finish(ctx, archive.monitor));
    archive.run(1);
    assert_eq!(work(), (4, 2), "the last scan skips the turn of the ghost");
    archive.run(4);
    assert_eq!(work(), (4, 2), "finishing keeps the pace");
    archive.run(1);
    assert_eq!(work(), (4, 3));
}

#[test]
fn without_a_bucket_nothing_is_queued() {
    let archive = Archive::new(&[(1, 100, 10)]);
    archive.world.test.set_env("S3_BUCKET", "").unwrap();
    archive.run(20);
    assert!(archive.ghosts().is_empty());
    assert_eq!(archive.remote.borrow().requests.len(), 1);
}

#[test]
fn file_names_are_readable_and_safe() {
    let name = file_name("$i$a1bLaser$$ $fff- \"Größe\"/\\", "$oPlayer", 53_145);
    assert_eq!(name, "Laser$ - Größe - Player - 0'53''145.Ghost.Gbx");
    assert_eq!(
        disposition("Größe 1'.Gbx"),
        "attachment; filename*=UTF-8''Gr%C3%B6%C3%9Fe%201%27.Gbx"
    );
}
