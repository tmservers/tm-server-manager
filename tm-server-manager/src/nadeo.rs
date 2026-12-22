//! Nadeo server credentials stay private. HTTP failures never include credentials or response bodies.
use crate::{authorization::Authorization, competition::CompetitionPermissionsV1 as Perm};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::Deserialize;
use spacetimedb::{
    ProcedureContext, ReducerContext, SpacetimeType, Table, Timestamp, Uuid, ViewContext,
    http::Request, procedure, reducer, table, view,
};

pub(crate) const CORE: &str = "https://prod.trackmania.core.nadeo.online";
const LIVE: &str =
    "https://live-services.trackmania.nadeo.live/api/token/leaderboard/group/Personal_Best/map";

#[derive(Clone, SpacetimeType, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NadeoTokenPairV1 {
    pub access_token: String,
    refresh_token: String,
}

#[derive(Clone)]
#[table(accessor=tab_nadeo_credentials,vis_private)]
pub(crate) struct CompetitionNadeoCredentialsV1 {
    #[primary_key]
    pub competition_id: u32,
    core: NadeoTokenPairV1,
    live: NadeoTokenPairV1,
}

#[derive(Clone)]
#[table(accessor=tab_nadeo_account,vis_private)]
pub(crate) struct CompetitionNadeoAccountV1 {
    #[primary_key]
    pub competition_id: u32,
    login: String,
    authenticated_at: Timestamp,
    pub retry_at: Timestamp,
    pub error: Option<String>,
}

pub(crate) trait NadeoAccountRead {
    fn nadeo_account(&self, id: u32) -> Option<CompetitionNadeoAccountV1>;
    fn nadeo_credentials(&self, id: u32) -> Option<CompetitionNadeoCredentialsV1>;
    fn nadeo_credentials_current(&self, account: &CompetitionNadeoCredentialsV1) -> bool {
        self.nadeo_credentials(account.competition_id)
            .is_some_and(|c| c.live.access_token == account.live.access_token)
    }
}
impl<Db: spacetimedb::CtxDbRead> NadeoAccountRead for Db {
    fn nadeo_account(&self, id: u32) -> Option<CompetitionNadeoAccountV1> {
        self.db_read_only()
            .tab_nadeo_account()
            .competition_id()
            .find(id)
    }
    fn nadeo_credentials(&self, id: u32) -> Option<CompetitionNadeoCredentialsV1> {
        self.db_read_only()
            .tab_nadeo_credentials()
            .competition_id()
            .find(id)
    }
}

pub(crate) trait NadeoAccountWrite: NadeoAccountRead {
    fn nadeo_account_update(&self, account: CompetitionNadeoAccountV1);
    fn nadeo_account_delete(&self, id: u32);
}
impl<Db: spacetimedb::CtxDbWrite> NadeoAccountWrite for Db {
    fn nadeo_account_update(&self, account: CompetitionNadeoAccountV1) {
        self.db()
            .tab_nadeo_account()
            .competition_id()
            .update(account);
    }
    fn nadeo_account_delete(&self, id: u32) {
        self.db()
            .tab_nadeo_credentials()
            .competition_id()
            .delete(id);
        self.db().tab_nadeo_account().competition_id().delete(id);
    }
}

#[view(accessor=competition_nadeo_account,public)]
fn competition_nadeo_account(
    ctx: &ViewContext,
    competition_id: u32,
) -> Option<CompetitionNadeoAccountV1> {
    ctx.auth_builder(competition_id)
        .permission(Perm::NADEO_ACCOUNT_MANAGE)
        .authorize()
        .ok()?;
    ctx.nadeo_account(competition_id)
}

#[derive(Debug)]
pub(crate) enum Failure {
    Auth,
    Rate(u64),
    Other(String),
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth => f.write_str("Nadeo authentication required"),
            Self::Rate(_) => f.write_str("Nadeo rate limited"),
            Self::Other(s) => f.write_str(s),
        }
    }
}

pub(crate) trait NadeoHttp {
    fn nadeo_send<T: serde::de::DeserializeOwned>(
        &mut self,
        url: String,
        auth: String,
        audience: Option<&str>,
    ) -> Result<T, Failure>;
    /// GET without a body, POST with one.
    fn nadeo_request<T: serde::de::DeserializeOwned>(
        &mut self,
        url: String,
        auth: String,
        body: Option<String>,
    ) -> Result<T, Failure>;
    fn nadeo_login(
        &mut self,
        login: &str,
        password: &str,
        audience: &str,
    ) -> Result<NadeoTokenPairV1, Failure>;
}
impl NadeoHttp for ProcedureContext {
    fn nadeo_send<T: serde::de::DeserializeOwned>(
        &mut self,
        url: String,
        auth: String,
        audience: Option<&str>,
    ) -> Result<T, Failure> {
        let body = audience.map(|a| format!(r#"{{"audience":"{a}"}}"#));
        self.nadeo_request(url, auth, body)
    }

    fn nadeo_request<T: serde::de::DeserializeOwned>(
        &mut self,
        url: String,
        auth: String,
        body: Option<String>,
    ) -> Result<T, Failure> {
        let request = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(url)
            .header(
                "User-Agent",
                "tm-server-manager | github.com/tmservers/tm-server-manager",
            )
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body.unwrap_or_default())
            .map_err(|_| Failure::Other("Invalid Nadeo request".into()))?;
        send_json(self, request)
    }

    fn nadeo_login(
        &mut self,
        login: &str,
        password: &str,
        audience: &str,
    ) -> Result<NadeoTokenPairV1, Failure> {
        let basic = BASE64_STANDARD.encode(format!("{login}:{password}"));
        self.nadeo_send(
            format!("{CORE}/v2/authentication/token/basic"),
            format!("Basic {basic}"),
            Some(audience),
        )
    }
}

pub(crate) fn send_json<T: serde::de::DeserializeOwned>(
    ctx: &mut ProcedureContext,
    request: Request<String>,
) -> Result<T, Failure> {
    let response = ctx
        .http
        .send(request)
        .map_err(|_| Failure::Other("Nadeo request failed".into()))?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err(Failure::Auth),
        429 => {
            return Err(Failure::Rate(
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .unwrap_or(60),
            ));
        }
        code => return Err(Failure::Other(format!("Nadeo HTTP {code}"))),
    }
    let mut bytes = response.into_body().into_string_lossy().into_bytes();
    json::from_slice(&mut bytes).map_err(|_| Failure::Other("Malformed Nadeo response".into()))
}
trait NadeoAccountAccess {
    fn authorize_nadeo_account(&self, id: u32) -> Result<(), String>;
}
impl<Db: spacetimedb::CtxDbRead + spacetimedb::CtxWithSender> NadeoAccountAccess for Db {
    fn authorize_nadeo_account(&self, id: u32) -> Result<(), String> {
        self.auth_builder(id)
            .permission(Perm::NADEO_ACCOUNT_MANAGE)
            .authorize()
            .map(|_| ())
    }
}

#[procedure]
pub(crate) fn competition_nadeo_account_set(
    ctx: &mut ProcedureContext,
    competition_id: u32,
    login: String,
    password: String,
) -> Result<(), String> {
    ctx.try_with_tx(|tx| tx.authorize_nadeo_account(competition_id))?;
    let mut token = |audience| {
        ctx.nadeo_login(&login, &password, audience)
            .map_err(|e| e.to_string())
    };
    let core = token("NadeoServices")?;
    let live = token("NadeoLiveServices")?;
    ctx.try_with_tx(|tx| {
        tx.authorize_nadeo_account(competition_id)?;
        tx.nadeo_account_delete(competition_id);
        tx.db
            .tab_nadeo_credentials()
            .insert(CompetitionNadeoCredentialsV1 {
                competition_id,
                core: core.clone(),
                live: live.clone(),
            });
        tx.db.tab_nadeo_account().insert(CompetitionNadeoAccountV1 {
            competition_id,
            login: login.clone(),
            authenticated_at: tx.timestamp,
            retry_at: tx.timestamp,
            error: None,
        });
        Ok(())
    })
}

#[reducer]
fn competition_nadeo_account_remove(
    ctx: &ReducerContext,
    competition_id: u32,
) -> Result<(), String> {
    ctx.authorize_nadeo_account(competition_id)?;
    ctx.nadeo_account_delete(competition_id);
    Ok(())
}

impl CompetitionNadeoCredentialsV1 {
    fn get<T: serde::de::DeserializeOwned>(
        &mut self,
        ctx: &mut ProcedureContext,
        url: String,
        live: bool,
    ) -> Result<T, Failure> {
        let tokens = if live { &mut self.live } else { &mut self.core };
        let auth = |t: &str| format!("nadeo_v1 t={t}");
        match ctx.nadeo_send(url.clone(), auth(&tokens.access_token), None) {
            Err(Failure::Auth) => {}
            result => return result,
        }
        let fresh: NadeoTokenPairV1 = ctx.nadeo_send(
            format!("{CORE}/v2/authentication/token/refresh"),
            auth(&tokens.refresh_token),
            Some(if live {
                "NadeoLiveServices"
            } else {
                "NadeoServices"
            }),
        )?;
        ctx.try_with_tx(|tx| {
            let mut stored = tx
                .nadeo_credentials(self.competition_id)
                .ok_or(Failure::Auth)?;
            let previous = if live {
                &mut stored.live
            } else {
                &mut stored.core
            };
            if previous.refresh_token != tokens.refresh_token {
                return Err(Failure::Other("Nadeo account changed".into()));
            }
            *previous = fresh.clone();
            tx.db
                .tab_nadeo_credentials()
                .competition_id()
                .update(stored);
            Ok(())
        })?;
        *tokens = fresh;
        ctx.nadeo_send(url, auth(&tokens.access_token), None)
    }

    pub fn metadata(&mut self, ctx: &mut ProcedureContext, uid: &str) -> Result<Metadata, Failure> {
        let maps: Vec<Metadata> = self.get(ctx, format!("{CORE}/maps/?mapUidList={uid}"), false)?;
        maps.into_iter()
            .find(|m| m.map_uid == uid)
            .ok_or_else(|| Failure::Other("Unknown map UID".into()))
    }

    pub fn page(
        &mut self,
        ctx: &mut ProcedureContext,
        uid: &str,
        offset: u32,
    ) -> Result<Vec<Entry>, Failure> {
        let board: Board = self.get(
            ctx,
            format!("{LIVE}/{uid}/top?onlyWorld=true&offset={offset}&length=100"),
            true,
        )?;
        board.entries(uid)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Metadata {
    pub map_uid: String,
    pub name: String,
    pub author: String,
    pub author_score: u32,
    pub gold_score: u32,
    pub silver_score: u32,
    pub bronze_score: u32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Board {
    group_uid: String,
    map_uid: String,
    tops: Vec<Zone>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Zone {
    zone_name: String,
    top: Vec<RawEntry>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEntry {
    account_id: String,
    score: u32,
    timestamp: i64,
}

pub(crate) struct Entry {
    pub player: Uuid,
    pub time: u32,
    pub timestamp: Timestamp,
}
impl Board {
    fn entries(self, uid: &str) -> Result<Vec<Entry>, Failure> {
        let invalid = || Failure::Other("Invalid world leaderboard".into());
        if self.group_uid != "Personal_Best" || self.map_uid != uid {
            return Err(invalid());
        }
        let top = self
            .tops
            .into_iter()
            .find(|z| z.zone_name == "World")
            .ok_or_else(invalid)?
            .top;
        if top.len() > 100 {
            return Err(invalid());
        }
        top.into_iter()
            .map(|r| {
                if r.score == 0 || r.score > i32::MAX as u32 || r.timestamp < 0 {
                    return Err(invalid());
                }
                Ok(Entry {
                    player: Uuid::parse_str(&r.account_id).map_err(|_| invalid())?,
                    time: r.score,
                    timestamp: Timestamp::from_micros_since_unix_epoch(
                        r.timestamp.checked_mul(1_000_000).ok_or_else(invalid)?,
                    ),
                })
            })
            .collect()
    }
}
