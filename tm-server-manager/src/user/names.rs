//! Only the scheduler resolves names. Private jobs never hold OAuth credentials.
use super::*;
use crate::{
    env::EnvAccess,
    nadeo::{Failure, NadeoHttp, send_json},
};
use spacetimedb::{
    CtxDbWrite, ProcedureContext, ReducerContext, ScheduleAt, Timestamp, http::Request, procedure,
};
use std::{collections::HashMap, time::Duration};

#[table(accessor=name_tick, private, scheduled(resolve_names))]
struct NameTick {
    #[primary_key]
    id: u64,
    scheduled_at: ScheduleAt,
}

#[table(accessor=unnamed_user, private)]
struct UnnamedUser {
    #[primary_key]
    user_id: u32,
    #[index(btree)]
    due: Timestamp,
}

#[derive(Clone)]
#[table(accessor=name_worker, private)]
struct NameWorker {
    #[primary_key]
    id: u8,
    token: String,
    retry: Timestamp,
}

fn credentials(ctx: &ReducerContext) -> Option<(String, String)> {
    let id = ctx.env.NADEO_CLIENT_ID()?;
    let secret = ctx.env.NADEO_CLIENT_SECRET()?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

// Bootstrap existing users once on the first connection after deployment.
pub(crate) fn enable(ctx: &ReducerContext) {
    if ctx.db.name_worker().id().find(0).is_some() || credentials(ctx).is_none() {
        return;
    }
    ctx.db.name_worker().insert(NameWorker {
        id: 0,
        token: String::new(),
        retry: Timestamp::UNIX_EPOCH,
    });
    for user in ctx
        .db
        .tab_user()
        .iter()
        .filter(|u| u.name.trim().is_empty())
    {
        enqueue(ctx, user.id);
    }
}

pub(super) fn enqueue(db: &impl CtxDbWrite, user_id: u32) {
    let tables = db.db();
    if tables.unnamed_user().user_id().find(user_id).is_none() {
        tables.unnamed_user().insert(UnnamedUser {
            user_id,
            due: Timestamp::UNIX_EPOCH,
        });
    }
    if tables.name_tick().id().find(1).is_none() && tables.name_worker().id().find(0).is_some() {
        tables.name_tick().insert(NameTick {
            id: 1,
            scheduled_at: Duration::from_secs(5).into(),
        });
    }
}

pub(super) fn remove(db: &impl CtxDbWrite, user_id: u32) {
    let tables = db.db();
    if tables.unnamed_user().user_id().delete(user_id) && tables.unnamed_user().count() == 0 {
        tables.name_tick().id().delete(1);
    }
}

fn form(value: &str) -> String {
    value.bytes().map(|b| format!("%{b:02X}")).collect()
}

#[derive(serde::Deserialize)]
struct Token {
    access_token: String,
}

fn fetch(
    ctx: &mut ProcedureContext,
    worker: &mut NameWorker,
    credentials: &(String, String),
    batch: &[(u32, Uuid)],
) -> Result<HashMap<String, String>, Failure> {
    if worker.token.is_empty() {
        let request = Request::builder()
            .method("POST")
            .uri("https://api.trackmania.com/api/access_token")
            .header(
                "User-Agent",
                "tm-server-manager | github.com/tmservers/tm-server-manager",
            )
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!(
                "grant_type=client_credentials&client_id={}&client_secret={}",
                form(&credentials.0),
                form(&credentials.1)
            ))
            .map_err(|_| Failure::Auth)?;
        worker.token = send_json::<Token>(ctx, request)?.access_token;
    }
    let ids = batch
        .iter()
        .map(|(_, id)| format!("accountId%5B%5D={id}"))
        .collect::<Vec<_>>()
        .join("&");
    ctx.nadeo_send(
        format!("https://api.trackmania.com/api/display-names?{ids}"),
        format!("Bearer {}", worker.token),
        None,
    )
}

fn claim(db: &ReducerContext) -> Option<(NameWorker, (String, String), Vec<(u32, Uuid)>)> {
    let mut worker = db.db.name_worker().id().find(0)?;
    let now = db.timestamp;
    if worker.retry > now {
        return None;
    }
    let mut batch = Vec::new();
    for work in db
        .db
        .unnamed_user()
        .due()
        .filter(..=now)
        .take(50)
        .collect::<Vec<_>>()
    {
        match db.db.tab_user().id().find(work.user_id) {
            Some(u) if u.name.trim().is_empty() => batch.push((u.id, u.account_id)),
            _ => {
                remove(db, work.user_id);
            }
        }
    }
    if batch.is_empty() {
        return None;
    }
    let creds = credentials(db)?;
    worker.retry = now + Duration::from_secs(90);
    Some((db.db.name_worker().id().update(worker), creds, batch))
}

#[procedure]
fn resolve_names(ctx: &mut ProcedureContext, _tick: NameTick) -> Result<(), String> {
    if ctx.sender() != ctx.database_identity() {
        return Err("Scheduler only".into());
    }
    run(ctx);
    Ok(())
}

fn run(ctx: &mut ProcedureContext) {
    let Some((mut worker, creds, batch)) = ctx.with_tx(|tx| claim(tx)) else {
        return;
    };
    let result = fetch(ctx, &mut worker, &creds, &batch);
    ctx.with_tx(|tx| {
        let mut worker = worker.clone();
        if !tx
            .db()
            .name_worker()
            .id()
            .find(0)
            .is_some_and(|s| s.retry == worker.retry)
        {
            return;
        }
        let now = tx.timestamp;
        worker.retry = now;
        if credentials(tx).as_ref() != Some(&creds) {
            worker.token.clear();
        } else {
            match &result {
                Ok(names) => {
                    for (id, account) in &batch {
                        let Some(mut user) = tx.db.tab_user().id().find(*id) else {
                            remove(tx, *id);
                            continue;
                        };
                        if !user.name.trim().is_empty() || user.account_id != *account {
                            remove(tx, *id);
                            continue;
                        }
                        if let Some(name) = names
                            .get(&account.to_string())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                        {
                            user.name = name.to_owned();
                            tx.db.tab_user().id().update(user);
                            remove(tx, *id);
                        } else if let Some(mut work) = tx.db.unnamed_user().user_id().find(*id) {
                            // A missing result must not block later batches.
                            work.due = now + Duration::from_secs(3600);
                            tx.db.unnamed_user().user_id().update(work);
                        }
                    }
                }
                Err(error) => {
                    log::warn!("Display name lookup failed: {error}");
                    let delay = match error {
                        Failure::Auth | Failure::Refused => {
                            worker.token.clear();
                            60
                        }
                        Failure::Rate(s) => (*s).clamp(5, 86400),
                        Failure::Other(_) => 60,
                    };
                    worker.retry = now + Duration::from_secs(delay);
                }
            }
        }
        tx.db().name_worker().id().update(worker);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_world::{World, player};
    use spacetimedb::http::{Body, Response};
    fn account(n: u32) -> Uuid {
        Uuid::parse_str(&player(n)).unwrap()
    }
    fn configured() -> World {
        let w = World::new();
        w.as_owner(|ctx| {
            ctx.user_id_or_insert(account(20))?;
            assert_eq!(ctx.db.name_tick().count(), 0);
            assert_eq!(ctx.db.unnamed_user().count(), 1);
            Ok(())
        });
        for key in ["NADEO_CLIENT_ID", "NADEO_CLIENT_SECRET"] {
            w.test.set_env(key, "a&b").unwrap();
        }
        w.as_owner(|ctx| {
            enable(ctx);
            enable(ctx);
            assert_eq!(ctx.db.name_tick().count(), 1);
            Ok(())
        });
        w
    }
    #[test]
    fn backfills_existing_and_new_accounts_and_keeps_server_names() {
        let w = configured();
        w.as_owner(|ctx| {
            ctx.user_id_or_insert(account(21))?;
            ctx.user_id_or_insert(account(22))?;
            Ok(())
        });
        let mut p = w
            .test
            .procedure_context_builder(World::owner_auth())
            .http(|db, req| {
                let body = if req.uri().path() == "/api/access_token" {
                    assert!(
                        req.into_body()
                            .into_string_lossy()
                            .contains("client_secret=%61%26%62")
                    );
                    r#"{"access_token":"token"}"#.to_owned()
                } else {
                    assert_eq!(req.headers()["authorization"], "Bearer token");
                    assert_eq!(
                        req.uri()
                            .query()
                            .unwrap()
                            .matches("accountId%5B%5D=")
                            .count(),
                        3
                    );
                    db.with_reducer_tx(World::owner_auth(), |ctx| {
                        ctx.user_update_name(account(21), "In game".into());
                        Ok::<_, String>(())
                    })
                    .unwrap();
                    format!(r#"{{"{}":" First ","{}":"Late"}}"#, player(20), player(21))
                };
                Ok(Response::<()>::builder()
                    .status(200)
                    .body(Body::from_bytes(body))
                    .unwrap())
            })
            .build();
        run(&mut p);
        w.as_owner(|ctx| {
            for (n, name) in [(20, "First"), (21, "In game"), (22, "")] {
                let id = ctx.user_insert(UserV1::new(account(n)))?;
                assert_eq!(ctx.user_name(id), name);
            }
            assert_eq!(ctx.db.unnamed_user().count(), 1);
            assert!(
                ctx.db
                    .unnamed_user()
                    .user_id()
                    .find(ctx.user_id_of_account(account(22)).unwrap())
                    .is_some()
            );
            assert!(claim(ctx).is_none());
            Ok(())
        });
    }
    #[test]
    fn drains_two_batches_then_sleeps_until_another_blank_user_arrives() {
        let w = configured();
        w.as_owner(|ctx| {
            for n in 20..=70 {
                ctx.user_id_or_insert(account(n))?;
            }
            assert_eq!(ctx.db.unnamed_user().count(), 51);
            Ok(())
        });
        let mut p = w
            .test
            .procedure_context_builder(World::owner_auth())
            .http(|_, req| {
                let body = if req.uri().path() == "/api/access_token" {
                    r#"{"access_token":"token"}"#.to_owned()
                } else {
                    let pairs = req
                        .uri()
                        .query()
                        .unwrap()
                        .split('&')
                        .map(|arg| {
                            let (_, id) = arg.split_once('=').unwrap();
                            format!(r#""{id}":"Found""#)
                        })
                        .collect::<Vec<_>>();
                    format!("{{{}}}", pairs.join(","))
                };
                Ok(Response::<()>::builder()
                    .status(200)
                    .body(Body::from_bytes(body))
                    .unwrap())
            })
            .build();
        for remaining in [1, 0] {
            run(&mut p);
            w.as_owner(|ctx| {
                assert_eq!(ctx.db.unnamed_user().count(), remaining);
                assert_eq!(ctx.db.name_tick().count(), remaining);
                Ok(())
            });
        }
        w.as_owner(|ctx| {
            enable(ctx);
            let id = ctx.user_id_or_insert(account(20))?;
            assert_eq!(ctx.user_name(id), "Found");
            assert_eq!(ctx.db.unnamed_user().count(), 0);
            ctx.user_id_or_insert(account(71))?;
            assert_eq!(ctx.db.name_tick().count(), 1);
            let mut login = UserV1::new(account(71));
            login.set_name("Login".into());
            ctx.user_insert(login)?;
            assert_eq!(ctx.db.unnamed_user().count(), 0);
            assert_eq!(ctx.db.name_tick().count(), 0);
            Ok(())
        });
    }

    #[test]
    fn rate_limit_retains_queue_and_defers_next_batch() {
        let w = configured();
        w.as_owner(|ctx| {
            for n in 21..=75 {
                ctx.user_id_or_insert(account(n))?;
            }
            Ok(())
        });
        let mut p = w
            .test
            .procedure_context_builder(World::owner_auth())
            .http(|_, req| {
                if req.uri().path() == "/api/access_token" {
                    return Ok(Response::<()>::builder()
                        .status(200)
                        .body(Body::from_bytes(r#"{"access_token":"token"}"#.to_string()))
                        .unwrap());
                }
                assert_eq!(
                    req.uri()
                        .query()
                        .unwrap()
                        .matches("accountId%5B%5D=")
                        .count(),
                    50
                );
                Ok(Response::<()>::builder()
                    .status(429)
                    .header("Retry-After", "300")
                    .body(Body::from_bytes(Vec::<u8>::new()))
                    .unwrap())
            })
            .build();
        run(&mut p);
        w.as_owner(|ctx| {
            assert_eq!(ctx.db.unnamed_user().count(), 56);
            assert!(claim(ctx).is_none());
            Ok(())
        });
    }
}
