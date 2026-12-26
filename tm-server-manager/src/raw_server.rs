use base64::Engine;
use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use serde::Deserialize;
use spacetimedb::ProcedureContext;
use spacetimedb::http::Request;
use spacetimedb::{
    CtxDbRead, CtxDbWrite, Identity, ReducerContext, SpacetimeType, Table, Timestamp, Uuid,
    ViewContext, reducer, table, view,
};

use tm_server_types::config::{BuiltInMode, DriverMode};

use crate::authorization::Authorization;
use crate::raw_server::driver::RawServerDriverRead;
use crate::competition::connection::start::NodeStartWrite;
use crate::competition::node::{NodeHandle, NodeRead};
use crate::competition::server_pool::TabCompetitionServerPoolRead;
use crate::raw_server::occupation::{TabRawServerOccupationRead, TabRawServerOccupationWrite};
use crate::raw_server::player::RawServerPlayerWrite;
use crate::tm_match::{MatchRead, MatchWrite};
use crate::tm_server::ServerRead;
use crate::user::UserRead;

pub mod config;
pub mod destination;
pub mod driver;
pub mod event;
pub mod method;
pub mod occupation;
pub mod player;
pub mod replay;

#[derive(Debug)]
#[spacetimedb::table(accessor=tab_raw_server,vis_private)]
pub struct RawServerV1 {
    #[unique]
    server_login: String,

    // Account id of the server from the trackmania web services.
    server_account_id: Uuid,

    // Whenever the server has last connected or disconnected.
    // Read this together with online or offline to get the correct value.
    last_connection: Timestamp,

    /// Each server also has a ubisoft account associated with it.
    /// This is a user_account_id because you could add a user which was not seen yet.
    #[index(hash)]
    pub(crate) user_id: u32,

    #[auto_inc]
    #[primary_key]
    pub(crate) id: u32,

    // Whether the server can be reached with a bridge active.
    online: bool,

    // Can the server be provisioned or is it a fixed server?
    //capturable: bool,

    // This is necessary because at the moment a arbitrary account_id can be supplied when logging in as a server
    // as there is no way to verify it through the trackmania web services.
    // To avoid adding servers to a the pool of a user without verification (which could be an attack vector) we require manual verification from the user.
    verified: bool,
}

impl RawServerV1 {
    pub fn set_online(&mut self, when: Timestamp) {
        self.last_connection = when;
        self.online = true;
    }
    pub fn set_offline(&mut self, when: Timestamp) {
        self.last_connection = when;
        self.online = false;
    }

    pub fn is_verified(&self) -> bool {
        self.verified
    }

    pub fn is_online(&self) -> bool {
        self.online
    }

    pub(crate) fn seen_from<Db: CtxDbRead>(self, ctx: &Db) -> CompetitionRawServer {
        CompetitionRawServer {
            occupied_by: ctx.raw_server_occupation(self.id),
            server_id: self.id,
            server_login: self.server_login,
            online: self.online,
        }
    }
}

/// A raw server as competitions see it, without the account details of its owner.
#[derive(Debug, SpacetimeType)]
pub struct CompetitionRawServer {
    pub server_id: u32,
    pub server_login: String,
    pub online: bool,
    /// The node which currently runs on the server.
    pub occupied_by: Option<NodeHandle>,
}

#[view(accessor = my_raw_servers, public)]
fn my_raw_servers(ctx: &ViewContext) -> Vec<RawServerV1> {
    let Ok(user_id) = ctx.user_id() else {
        return Vec::new();
    };
    ctx.raw_servers_of_user(user_id)
}

/// The servers occupied by the nodes of a competition.
#[view(accessor = competition_occupied_servers, public)]
fn competition_occupied_servers(
    ctx: &ViewContext,
    competition_id: u32,
) -> Vec<CompetitionRawServer> {
    if ctx.auth_builder(competition_id).authorize().is_err() {
        return Vec::new();
    }

    // Matches and servers are the only nodes which occupy a raw server.
    let matches = ctx
        .matches_in_competition(competition_id)
        .map(|m| NodeHandle::MatchV1(m.id));
    let servers = ctx
        .servers_with_competition(competition_id)
        .map(|s| NodeHandle::ServerV1(s.id));
    matches
        .chain(servers)
        .filter_map(|node| ctx.occupation_with_occupier(node))
        .filter_map(|server_id| ctx.raw_server_find(server_id).ok())
        .map(|server| server.seen_from(ctx))
        .collect()
}

#[table(accessor= tab_raw_server_identity, vis_private)]
struct RawServerIdentity {
    #[unique]
    identity: Identity,
    #[primary_key]
    server_id: u32,
}

/// Elevates an annonymous connection to a trackmania dedicated server sidecar.
/// password of the server doesn't get saved but rather verified for validity.
#[spacetimedb::procedure]
pub fn login_as_server(
    ctx: &mut ProcedureContext,
    login: String,
    password: String,
    user_account_id: Uuid,
    seamless: bool,
) -> Result<u32, String> {
    let request = Request::builder()
        .method("POST")
        .uri("https://prod.trackmania.core.nadeo.online/v2/authentication/token/basic")
        .header(
            "Authorization",
            format!(
                "Basic {}",
                BASE64_STANDARD.encode(login.clone() + ":" + password.as_str())
            ),
        )
        .header("Content-Type", "application/json")
        .header("User-Agent", "tm-server-manager | central")
        .body(r#"{ "audience": "NadeoServices" }"#)
        .map_err(|e| e.to_string())?;
    let result = ctx
        .http
        .send(request)
        .map_err(|e| format!("Internal Error! The HTTP request could not be sent! Error: {e}"))?;

    let status = result.status();

    if !status.is_success() {
        log::error!("Login attempt from server ({}) was not a success", login);
        return Err("Server registration failed because credential were wrong".into());
    }

    #[derive(Debug, Deserialize)]
    #[allow(non_snake_case)]
    struct NadeoServerToken {
        accessToken: String,
    }

    #[derive(Debug, Deserialize)]
    struct NadeoServerClaims {
        sub: String,
    }

    let mut body_string = result.into_body().into_string_lossy();

    let token =
        unsafe { json::from_str::<NadeoServerToken>(&mut body_string).map_err(|e| e.to_string())? };
    let payload = token.accessToken.split(".").collect::<Vec<_>>()[1].to_string();
    let mut payload = BASE64_URL_SAFE_NO_PAD.decode(payload).unwrap();
    let claims = json::from_slice::<NadeoServerClaims>(&mut payload).map_err(|e| e.to_string())?;

    let server_account_id = Uuid::parse_str(&claims.sub).unwrap();
    let identity = ctx.sender();

    let id = ctx.try_with_tx::<u32, String>(|ctx| {
        if let Some(mut server) = ctx.db.tab_raw_server().server_login().find(&login) {
            let server_id = server.id;
            if ctx.user_account_from_id(server.user_id) != user_account_id {
                server.verified = false;
            }
            server.set_online(ctx.timestamp);
            ctx.db.tab_raw_server().id().update(server);
            // The bridge which logs in may be another version, it reports its modes again.
            driver::raw_server_driver_forget(ctx, server_id);

            let mut server_ident = ctx
                .db
                .tab_raw_server_identity()
                .server_id()
                .find(server_id)
                .unwrap();
            server_ident.identity = identity;

            ctx.db
                .tab_raw_server_identity()
                .server_id()
                .update(server_ident);

            //RECOVERY
            if let Some(occupation) = ctx.raw_server_occupation(server_id)
                && occupation.is_match()
            {
                let match_id = occupation.id();

                if seamless {
                    ctx.match_recovery_exit_seamless(match_id);
                } else {
                    ctx.match_recovery_exit_forced(match_id);
                }
            }

            // The server is online again for the nodes which wait for one.
            ctx.node_starts_retry(server_id);

            Ok(server_id)
        } else {
            // Server has never been seen before so create a new one.
            let server = ctx.db.tab_raw_server().try_insert(RawServerV1 {
                id: 0,
                server_login: login.clone(),
                server_account_id,
                user_id: ctx.user_id_from_account(user_account_id),
                verified: false,
                online: true,
                last_connection: ctx.timestamp,
            })?;

            ctx.db
                .tab_raw_server_identity()
                .try_insert(RawServerIdentity {
                    identity,
                    server_id: server.id,
                })?;
            Ok(server.id)
        }
    })?;

    log::info!("Server {} successfully authorized!", login);

    Ok(id)
}

#[reducer]
pub(crate) fn raw_server_verify(ctx: &ReducerContext, server_id: u32) -> Result<(), String> {
    let user_id = ctx.user_id()?;

    let mut server = ctx
        .db
        .tab_raw_server()
        .id()
        .find(server_id)
        .ok_or("Couldnt find server with login")?;

    if server.user_id == user_id {
        if server.verified {
            Err("Server was already verified.".into())
        } else {
            server.verified = true;
            ctx.db.tab_raw_server().id().update(server);

            // The server can be used by the nodes which wait for one.
            ctx.node_starts_retry(server_id);

            Ok(())
        }
    } else {
        Err("Not permitted to edit the server".into())
    }
}

pub(crate) trait TabRawServerRead {
    fn raw_server_last_connection(&self, server_id: u32) -> Timestamp;

    fn get_raw_server_id(&self, identity: Identity) -> Result<u32, String>;

    fn raw_server_find(&self, server_id: u32) -> Result<RawServerV1, String>;
    fn raw_servers_of_user(&self, user_id: u32) -> Vec<RawServerV1>;
}
pub(crate) trait TabRawServerWrite: TabRawServerRead {
    /// Takes a free server of the pool for the node, one whose bridge plays the mode if the node plays one of the driver.
    fn raw_server_pool_assign(
        &self,
        node_handle: NodeHandle,
        mode: Option<DriverMode>,
    ) -> Result<u32, String>;
    fn raw_server_disconnected(&self, server_id: u32)
    where
        Self: spacetimedb::CtxWithTimestamp;
}

impl<Db: CtxDbRead> TabRawServerRead for Db {
    fn raw_server_last_connection(&self, server_id: u32) -> Timestamp {
        self.db_read_only()
            .tab_raw_server()
            .id()
            .find(server_id)
            .unwrap()
            .last_connection
    }

    fn get_raw_server_id(&self, identity: Identity) -> Result<u32, String> {
        let Some(id) = self
            .db_read_only()
            .tab_raw_server_identity()
            .identity()
            .find(identity)
        else {
            return Err("Could not find server corresponding to that identity".into());
        };
        Ok(id.server_id)
    }

    fn raw_server_find(&self, server_id: u32) -> Result<RawServerV1, String> {
        let Some(server) = self.db_read_only().tab_raw_server().id().find(server_id) else {
            return Err("Could not find server corresponding to that id".into());
        };
        Ok(server)
    }

    fn raw_servers_of_user(&self, user_id: u32) -> Vec<RawServerV1> {
        self.db_read_only()
            .tab_raw_server()
            .user_id()
            .filter(user_id)
            .collect()
    }
}

impl<Db: CtxDbWrite> TabRawServerWrite for Db {
    fn raw_server_pool_assign(
        &self,
        node_handle: NodeHandle,
        mode: Option<DriverMode>,
    ) -> Result<u32, String> {
        let available_servers = self.server_pool_available(self.node_get_parent(node_handle)?);
        if available_servers.is_empty() {
            return Err("No server is assigned to the match and there are no servers left to auto provision. Cannot start the match!".into());
        }

        let Some(server) = available_servers
            .iter()
            .find(|server| mode.is_none_or(|mode| self.raw_server_plays(server.id, mode)))
        else {
            return Err(format!(
                "None of the {} free servers plays {}. Their bridges have to be updated to a version which does.",
                available_servers.len(),
                mode.map(mode_name).unwrap_or_default()
            ));
        };
        let server_id = server.id;

        self.raw_server_occupation_add(node_handle, server_id)?;

        Ok(server_id)
    }

    fn raw_server_disconnected(&self, server_id: u32)
    where
        Self: spacetimedb::CtxWithTimestamp,
    {
        let mut server = self.db().tab_raw_server().id().find(server_id).unwrap();

        server.set_offline(self.timestamp());

        log::info!("Server {} went offline", server.server_login);
        self.db().tab_raw_server().id().update(server);

        self.raw_server_player_server_remove(server_id);

        if let Some(occupation) = self.raw_server_occupation(server_id)
            && occupation.is_match()
        {
            let match_id = occupation.id();

            self.match_recovery_enter(match_id, false);
        }
    }
}

/// The name of a mode in messages, e.g. `rounds-v1`.
pub(crate) fn mode_name(mode: DriverMode) -> String {
    match mode {
        DriverMode::BuiltIn(mode) => BuiltInMode::name(mode),
    }
}

#[cfg(all(feature = "benchmark", not(feature = "production")))]
pub(crate) fn bench_server(ctx: &spacetimedb::ReducerContext) {
    ctx.db.tab_raw_server_identity().insert(RawServerIdentity {
        identity: ctx.sender(),
        server_id: 1,
    });
}
