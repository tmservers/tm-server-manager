//! Club tags and zones of all users. Unlike names they change and may be empty,
//! so every user keeps a job and is looked up again after [`REFRESH`].
//! The endpoints refuse the OAuth application of the names, they need a service account.
use super::*;
use crate::{
    env::EnvAccess,
    nadeo::{CORE, Failure, NadeoHttp},
};
use spacetimedb::{CtxDbWrite, ProcedureContext, ReducerContext, ScheduleAt, Timestamp, procedure};
use std::{collections::HashMap, time::Duration};

const TROPHIES: &str =
    "https://live-services.trackmania.nadeo.live/api/token/leaderboard/trophy/player";
const BATCH: u32 = 50;
const PACE: Duration = Duration::from_secs(5);
/// Longer than the requests of a batch can take, so batches never overlap.
const LEASE: Duration = Duration::from_secs(90);
/// Access tokens are valid for an hour.
const TOKEN_LIFETIME: Duration = Duration::from_secs(50 * 60);
const REFRESH: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// When to try an account again which Nadeo rejected.
const REJECTED: Duration = Duration::from_secs(24 * 60 * 60);

/// An interval while jobs are due, otherwise the time of the next job.
#[table(accessor=profile_tick, private, scheduled(refresh_profiles))]
struct ProfileTick {
    #[primary_key]
    id: u64,
    scheduled_at: ScheduleAt,
}

// The id keeps jobs due at the same time in one order, which bisecting relies on.
#[table(accessor=profile_job, private, index(accessor=due, btree(columns=[due, user_id])))]
struct ProfileJob {
    #[primary_key]
    user_id: u32,
    due: Timestamp,
}

#[derive(Clone)]
#[table(accessor=profile_worker, private)]
struct ProfileWorker {
    #[primary_key]
    id: u8,
    core_token: String,
    live_token: String,
    tokens_expire: Timestamp,
    retry: Timestamp,
    /// How many of the next jobs may hold an account Nadeo rejects, which fails its whole batch.
    suspects: u32,
}

impl ProfileWorker {
    /// Bisects the suspects, so one bad account cannot block the others.
    fn batch_size(&self) -> u32 {
        match self.suspects {
            0 => BATCH,
            suspects => suspects.div_ceil(2),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Credentials {
    login: String,
    password: String,
}

fn credentials(ctx: &ReducerContext) -> Option<Credentials> {
    let login = ctx.env.NADEO_SERVICE_LOGIN()?;
    let password = ctx.env.NADEO_SERVICE_PASSWORD()?;
    (!login.is_empty() && !password.is_empty()).then_some(Credentials { login, password })
}

/// Queues the existing users on the first connection with credentials.
pub(crate) fn enable(ctx: &ReducerContext) {
    if ctx.db.profile_worker().id().find(0).is_some() || credentials(ctx).is_none() {
        return;
    }
    ctx.db.profile_worker().insert(ProfileWorker {
        id: 0,
        core_token: String::new(),
        live_token: String::new(),
        tokens_expire: Timestamp::UNIX_EPOCH,
        retry: Timestamp::UNIX_EPOCH,
        suspects: 0,
    });
    for user in ctx.db.tab_user().iter() {
        if ctx.db.profile_job().user_id().find(user.id).is_none() {
            ctx.db.profile_job().insert(ProfileJob {
                user_id: user.id,
                due: Timestamp::UNIX_EPOCH,
            });
        }
    }
    schedule(ctx, PACE.into());
}

pub(super) fn enqueue(db: &impl CtxDbWrite, user_id: u32) {
    let tables = db.db();
    tables.profile_job().insert(ProfileJob {
        user_id,
        due: Timestamp::UNIX_EPOCH,
    });
    if tables.profile_worker().id().find(0).is_some() {
        schedule(db, PACE.into());
    }
}

fn schedule(db: &impl CtxDbWrite, at: ScheduleAt) {
    let ticks = db.db().profile_tick();
    match ticks.id().find(1) {
        Some(tick) if tick.scheduled_at == at => return,
        Some(_) => {
            ticks.id().delete(1);
        }
        None => {}
    }
    ticks.insert(ProfileTick {
        id: 1,
        scheduled_at: at,
    });
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClubTag {
    account_id: String,
    club_tag: Option<String>,
}

#[derive(serde::Deserialize)]
struct Trophies {
    rankings: Vec<Ranking>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ranking {
    account_id: String,
    zones: Vec<Zone>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Zone {
    zone_name: String,
}

struct Profiles {
    club_tags: HashMap<String, String>,
    zones: HashMap<String, String>,
}

fn fetch(
    ctx: &mut ProcedureContext,
    worker: &mut ProfileWorker,
    credentials: &Credentials,
    batch: &[(u32, Uuid)],
) -> Result<Profiles, Failure> {
    let now = ctx.timestamp;
    if worker.tokens_expire <= now {
        let Credentials { login, password } = credentials;
        let core = ctx.nadeo_login(login, password, "NadeoServices")?;
        let live = ctx.nadeo_login(login, password, "NadeoLiveServices")?;
        worker.core_token = core.access_token;
        worker.live_token = live.access_token;
        worker.tokens_expire = now + TOKEN_LIFETIME;
    }
    let list = |separator, item: fn(&Uuid) -> String| {
        let items: Vec<_> = batch.iter().map(|(_, account)| item(account)).collect();
        items.join(separator)
    };
    let club_tags: Vec<ClubTag> = ctx.nadeo_request(
        format!(
            "{CORE}/accounts/clubTags/?accountIdList={}",
            list(",", Uuid::to_string)
        ),
        format!("nadeo_v1 t={}", worker.core_token),
        None,
    )?;
    let trophies: Trophies = ctx.nadeo_request(
        TROPHIES.into(),
        format!("nadeo_v1 t={}", worker.live_token),
        Some(format!(
            r#"{{"listPlayer":[{}]}}"#,
            list(",", |account| format!(r#"{{"accountId":"{account}"}}"#))
        )),
    )?;
    Ok(Profiles {
        club_tags: club_tags
            .into_iter()
            .map(|tag| (tag.account_id, tag.club_tag.unwrap_or_default()))
            .collect(),
        // From the world down to the region, joined like the game server does.
        zones: trophies
            .rankings
            .into_iter()
            .map(|ranking| {
                let names: Vec<_> = ranking.zones.into_iter().map(|z| z.zone_name).collect();
                (ranking.account_id, names.join("|"))
            })
            .collect(),
    })
}

fn claim(ctx: &ReducerContext) -> Option<(ProfileWorker, Credentials, Vec<(u32, Uuid)>)> {
    let mut worker = ctx.db.profile_worker().id().find(0)?;
    let Some(credentials) = credentials(ctx) else {
        // The next connection with credentials enables it again.
        ctx.db.profile_worker().id().delete(0);
        ctx.db.profile_tick().id().delete(1);
        return None;
    };
    let now = ctx.timestamp;
    let jobs = ctx.db.profile_job();
    let Some(next) = jobs.due().filter(Timestamp::UNIX_EPOCH..).next() else {
        ctx.db.profile_tick().id().delete(1);
        return None;
    };
    if next.due > now {
        schedule(ctx, ScheduleAt::Time(next.due));
        return None;
    }
    // Stays until nothing is due, so an aborted lookup is tried again.
    schedule(ctx, PACE.into());
    if worker.retry > now {
        return None;
    }
    let batch: Vec<_> = jobs
        .due()
        .filter(..=now)
        .take(worker.batch_size() as usize)
        .filter_map(|job| ctx.db.tab_user().id().find(job.user_id))
        .map(|user| (user.id, user.account_id))
        .collect();
    worker.retry = now + LEASE;
    Some((
        ctx.db.profile_worker().id().update(worker),
        credentials,
        batch,
    ))
}

#[procedure]
fn refresh_profiles(ctx: &mut ProcedureContext, _tick: ProfileTick) -> Result<(), String> {
    if ctx.sender() != ctx.database_identity() {
        return Err("Scheduler only".into());
    }
    run(ctx);
    Ok(())
}

fn run(ctx: &mut ProcedureContext) {
    let Some((mut worker, used, batch)) = ctx.with_tx(|tx| claim(tx)) else {
        return;
    };
    let result = fetch(ctx, &mut worker, &used, &batch);
    ctx.with_tx(|tx| {
        let workers = tx.db.profile_worker();
        if workers.id().find(0).is_none_or(|w| w.retry != worker.retry) {
            return;
        }
        let mut worker = worker.clone();
        let now = tx.timestamp;
        worker.retry = now;
        match &result {
            Ok(profiles) => {
                worker.suspects = worker.suspects.saturating_sub(batch.len() as u32);
                for &(id, account) in &batch {
                    store(tx, id, &account.to_string(), profiles);
                    defer(tx, id, now + REFRESH);
                }
            }
            Err(error) => {
                log::warn!("Club tag and zone lookup failed: {error}");
                let delay = match error {
                    Failure::Auth => {
                        worker.tokens_expire = Timestamp::UNIX_EPOCH;
                        600
                    }
                    Failure::Rate(seconds) => (*seconds).clamp(5, 86400),
                    Failure::Other(_) => {
                        worker.suspects = batch.len() as u32;
                        if let &[(id, _)] = &batch[..] {
                            defer(tx, id, now + REJECTED);
                            worker.suspects = 0;
                        }
                        60
                    }
                };
                worker.retry = now + Duration::from_secs(delay);
            }
        }
        if credentials(tx).as_ref() != Some(&used) {
            worker.tokens_expire = Timestamp::UNIX_EPOCH;
            worker.retry = now;
        }
        workers.id().update(worker);
    });
}

fn defer(ctx: &ReducerContext, user_id: u32, due: Timestamp) {
    ctx.db
        .profile_job()
        .user_id()
        .update(ProfileJob { user_id, due });
}

/// Every client subscribes to the users, so only changes are written.
fn store(ctx: &ReducerContext, id: u32, account: &str, profiles: &Profiles) {
    let Some(mut user) = ctx.db.tab_user().id().find(id) else {
        return;
    };
    // Nadeo rejects unknown accounts here, a missing one has no club tag.
    let club_tag = profiles.club_tags.get(account).map_or("", String::as_str);
    // Unknown accounts are left out here, which says nothing about the zone.
    let zone = profiles.zones.get(account).unwrap_or(&user.zone);
    if user.club_tag == club_tag && user.zone == *zone {
        return;
    }
    let zone = zone.clone();
    user.club_tag = club_tag.to_owned();
    user.zone = zone;
    ctx.db.tab_user().id().update(user);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_world::{World, player};
    use spacetimedb::{
        TimeDuration,
        http::{Body, Request, Response},
    };
    use std::{cell::RefCell, rc::Rc};

    fn account(n: u32) -> Uuid {
        Uuid::parse_str(&player(n)).unwrap()
    }

    /// What Nadeo knows and which paths were requested.
    #[derive(Default)]
    struct Nadeo {
        club_tags: HashMap<String, &'static str>,
        zones: HashMap<String, &'static [&'static str]>,
        refused_login: bool,
        rate_limited: bool,
        /// Fails every request it is part of, as an account id Nadeo does not accept.
        bad: Option<String>,
        requests: Vec<String>,
    }

    impl Nadeo {
        fn answer(&mut self, req: Request) -> (u16, String) {
            let (parts, body) = req.into_parts();
            let body = body.into_string_lossy();
            let path = parts.uri.path().to_owned();
            let auth = parts.headers["authorization"].to_str().unwrap().to_owned();
            self.requests.push(path.clone());
            match path.as_str() {
                "/v2/authentication/token/basic" => {
                    // service:secret
                    assert_eq!(auth, "Basic c2VydmljZTpzZWNyZXQ=");
                    if self.refused_login {
                        return (401, String::new());
                    }
                    let token = if body.contains("NadeoLiveServices") {
                        "live"
                    } else {
                        "core"
                    };
                    let tokens = format!(r#"{{"accessToken":"{token}","refreshToken":""}}"#);
                    (200, tokens)
                }
                "/accounts/clubTags/" => {
                    assert_eq!((parts.method.as_str(), &*auth), ("GET", "nadeo_v1 t=core"));
                    if self.rate_limited {
                        return (429, String::new());
                    }
                    let ids = parts.uri.query().unwrap();
                    let ids = ids.strip_prefix("accountIdList=").unwrap();
                    if self.bad.as_ref().is_some_and(|bad| ids.contains(bad)) {
                        return (400, String::new());
                    }
                    let tags: Vec<_> = ids
                        .split(',')
                        .filter_map(|id| Some((id, self.club_tags.get(id)?)))
                        .map(|(id, tag)| {
                            format!(r#"{{"accountId":"{id}","clubTag":"{tag}","timestamp":""}}"#)
                        })
                        .collect();
                    (200, format!("[{}]", tags.join(",")))
                }
                "/api/token/leaderboard/trophy/player" => {
                    assert_eq!((parts.method.as_str(), &*auth), ("POST", "nadeo_v1 t=live"));
                    let rankings: Vec<_> = self
                        .zones
                        .iter()
                        .filter(|(id, _)| body.contains(&format!(r#"{{"accountId":"{id}"}}"#)))
                        .map(|(id, zones)| {
                            let zones: Vec<_> = zones
                                .iter()
                                .map(|name| format!(r#"{{"zoneId":"","zoneName":"{name}"}}"#))
                                .collect();
                            let zones = zones.join(",");
                            format!(
                                r#"{{"accountId":"{id}","countPoint":1,"echelon":5,"zones":[{zones}]}}"#
                            )
                        })
                        .collect();
                    (200, format!(r#"{{"rankings":[{}]}}"#, rankings.join(",")))
                }
                path => panic!("unexpected request to {path}"),
            }
        }
    }

    struct Fixture {
        world: World,
        nadeo: Rc<RefCell<Nadeo>>,
    }

    impl Fixture {
        /// Players 20 up to the number next to the owner, before there were credentials.
        fn new(players: u32) -> Self {
            let world = World::new();
            world.as_owner(|ctx| {
                for n in 20..20 + players {
                    ctx.user_id_or_insert(account(n))?;
                }
                assert_eq!(ctx.db.profile_tick().count(), 0);
                Ok(())
            });
            let set = |key, value: &str| world.test.set_env(key, value).unwrap();
            set("NADEO_SERVICE_LOGIN", "service");
            set("NADEO_SERVICE_PASSWORD", "secret");
            world.as_owner(crate::client_connected);
            Fixture {
                world,
                nadeo: Rc::default(),
            }
        }

        /// Runs the worker once, returns the paths it requested.
        fn run(&self) -> Vec<String> {
            let nadeo = self.nadeo.clone();
            let mut ctx = self
                .world
                .test
                .procedure_context_builder(World::owner_auth())
                .http(move |_, req| {
                    let (status, body) = nadeo.borrow_mut().answer(req);
                    Ok(Response::<()>::builder()
                        .status(status)
                        .body(Body::from_bytes(body))
                        .unwrap())
                })
                .build();
            super::run(&mut ctx);
            std::mem::take(&mut self.nadeo.borrow_mut().requests)
        }

        fn wait(&self, duration: Duration) {
            let micros = duration.as_micros() as i64;
            self.world
                .test
                .clock
                .advance(TimeDuration::from_micros(micros));
        }

        fn profile(&self, n: u32) -> (String, String) {
            self.world.as_owner(|ctx| {
                let user = ctx.db.tab_user().account_id().find(account(n)).unwrap();
                Ok((user.club_tag, user.zone))
            })
        }

        fn due(&self) -> usize {
            self.world
                .as_owner(|ctx| Ok(ctx.db.profile_job().due().filter(..=ctx.timestamp).count()))
        }

        fn tick(&self) -> ScheduleAt {
            self.world
                .as_owner(|ctx| Ok(ctx.db.profile_tick().id().find(1).unwrap().scheduled_at))
        }
    }

    fn profile(club_tag: &str, zone: &str) -> (String, String) {
        (club_tag.into(), zone.into())
    }

    #[test]
    fn fills_existing_users_and_follows_changes_after_a_week() {
        let f = Fixture::new(2);
        {
            let mut nadeo = f.nadeo.borrow_mut();
            nadeo.club_tags.insert(player(20), "$F00TAG");
            nadeo
                .zones
                .insert(player(20), &["World", "Europe", "Germany"]);
            nadeo.zones.insert(player(21), &["World", "Asia"]);
        }
        f.run();
        assert_eq!(f.profile(20), profile("$F00TAG", "World|Europe|Germany"));
        assert_eq!(f.profile(21), profile("", "World|Asia"));

        // Nothing is due anymore, so the worker sleeps until the refresh.
        assert!(f.run().is_empty());
        assert!(matches!(f.tick(), ScheduleAt::Time(_)));

        // The first one left the club, Nadeo does not list the zone of the second one.
        {
            let mut nadeo = f.nadeo.borrow_mut();
            nadeo.club_tags.clear();
            nadeo.club_tags.insert(player(21), "NEW");
            nadeo.zones.remove(&player(21));
        }
        f.wait(REFRESH);
        f.run();
        assert_eq!(f.profile(20), profile("", "World|Europe|Germany"));
        assert_eq!(f.profile(21), profile("NEW", "World|Asia"));
    }

    #[test]
    fn a_new_user_wakes_the_sleeping_worker() {
        let f = Fixture::new(0);
        f.run();
        assert!(f.run().is_empty());
        assert!(matches!(f.tick(), ScheduleAt::Time(_)));
        f.nadeo.borrow_mut().club_tags.insert(player(30), "TAG");
        f.world
            .as_owner(|ctx| ctx.user_id_or_insert(account(30)).map(|_| ()));
        assert_eq!(f.tick(), PACE.into());
        // The tokens of the first run are still valid.
        assert_eq!(
            f.run(),
            [
                "/accounts/clubTags/",
                "/api/token/leaderboard/trophy/player"
            ]
        );
        assert_eq!(f.profile(30), profile("TAG", ""));
        f.wait(REFRESH);
        assert_eq!(f.run().len(), 4, "expired tokens are requested again");
    }

    #[test]
    fn a_rejected_account_does_not_block_the_others() {
        // Two batches with the owner.
        let f = Fixture::new(BATCH + 10);
        {
            let mut nadeo = f.nadeo.borrow_mut();
            nadeo.bad = Some(player(33));
            for n in 20..20 + BATCH + 10 {
                nadeo.club_tags.insert(player(n), "TAG");
            }
        }
        // The bisection of 50 takes up to 7 requests, the rest one or two more.
        let mut runs = 0;
        while f.due() > 0 {
            f.run();
            f.wait(Duration::from_secs(60));
            runs += 1;
            assert!(runs <= 9, "{} users are stuck", f.due());
        }
        for n in 20..20 + BATCH + 10 {
            let tag = if n == 33 { "" } else { "TAG" };
            assert_eq!(f.profile(n).0, tag, "player {n}");
        }
        f.nadeo.borrow_mut().bad = None;
        f.wait(REJECTED);
        f.run();
        assert_eq!(f.profile(33).0, "TAG");
    }

    #[test]
    fn refused_logins_and_rate_limits_back_off_without_losing_users() {
        let f = Fixture::new(1);
        f.nadeo.borrow_mut().club_tags.insert(player(20), "TAG");
        f.nadeo.borrow_mut().refused_login = true;
        assert_eq!(f.run(), ["/v2/authentication/token/basic"]);
        assert!(f.run().is_empty());

        f.wait(Duration::from_secs(600));
        f.nadeo.borrow_mut().refused_login = false;
        f.nadeo.borrow_mut().rate_limited = true;
        assert!(!f.run().is_empty());
        // Without a header the limit is assumed to last a minute.
        f.wait(Duration::from_secs(59));
        assert!(f.run().is_empty());
        assert_eq!(f.due(), 2);

        f.wait(Duration::from_secs(1));
        f.nadeo.borrow_mut().rate_limited = false;
        f.run();
        assert_eq!(f.profile(20).0, "TAG");
    }

    #[test]
    fn stops_without_credentials_and_resumes_with_them() {
        let f = Fixture::new(1);
        f.world.test.unset_env("NADEO_SERVICE_PASSWORD").unwrap();
        assert!(f.run().is_empty());
        f.world.as_owner(|ctx| {
            assert_eq!(ctx.db.profile_tick().count(), 0);
            Ok(())
        });
        f.nadeo.borrow_mut().club_tags.insert(player(20), "TAG");
        f.world
            .test
            .set_env("NADEO_SERVICE_PASSWORD", "secret")
            .unwrap();
        f.world.as_owner(crate::client_connected);
        f.run();
        assert_eq!(f.profile(20).0, "TAG");
    }
}
