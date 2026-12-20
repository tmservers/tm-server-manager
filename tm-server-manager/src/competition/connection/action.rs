use spacetimedb::{ReducerContext, SpacetimeType, reducer, table};

use crate::leaderboard::completion::LeaderboardFinalization;
use crate::monitoring::MonitoringFinalization;
use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1,
        connection::{ConnectionStatus, internal_graph_resolution_node_finished, tab_connection},
        node::NodeHandle,
    },
    registration::RegistrationWrite,
    tm_match::MatchWrite,
};

#[table(accessor=tab_connection_action, vis_private)]
pub struct TabConnectionAction {
    #[index(hash)]
    competition_id: u32,
    #[primary_key]
    pub connection_id: u32,

    action: ConnectionAction,
}

impl TabConnectionAction {
    pub(super) fn new(
        target: NodeHandle,
        parent_id: u32,
        connection_id: u32,
    ) -> Result<Self, String> {
        Ok(Self {
            competition_id: parent_id,
            connection_id,
            action: match target {
                NodeHandle::MatchV1(_) => {
                    ConnectionAction::MatchV1(ConnectionActionMatch::TryStart)
                }
                NodeHandle::CompetitionV1(_) => unreachable!(),
                NodeHandle::ScheduleV1(_) => unreachable!(),
                NodeHandle::ServerV1(_) => unreachable!(),
                NodeHandle::MonitoringV1(_) => ConnectionAction::FinishMonitoring,
                NodeHandle::InputV1(_) => unreachable!(),
                NodeHandle::OutputV1(_) => unreachable!(),
                NodeHandle::LeaderboardV1(_) => ConnectionAction::FinishLeaderboard,
                NodeHandle::RegistrationV1(_) => {
                    ConnectionAction::RegistrationV1(ConnectionActionRegistration::Open)
                }
            },
        })
    }

    fn get_match(&self) -> ConnectionActionMatch {
        match self.action {
            ConnectionAction::MatchV1(connection_action_match) => connection_action_match,
            _ => unreachable!(),
        }
    }

    fn get_registration(&self) -> ConnectionActionRegistration {
        match self.action {
            ConnectionAction::RegistrationV1(action) => action,
            _ => unreachable!(),
        }
    }
}

#[reducer]
fn connection_action_update(
    ctx: &ReducerContext,
    connection_id: u32,
    action: ConnectionAction,
) -> Result<(), String> {
    let Some(connection) = ctx.db.tab_connection().id().find(connection_id) else {
        return Err("connection could not be found!".into());
    };

    match connection.target() {
        NodeHandle::MatchV1(_) => {
            if !action.is_match() {
                return Err("Wrong action".into());
            }
        }
        NodeHandle::RegistrationV1(_) => {
            if !action.is_registration() {
                return Err("Wrong action".into());
            }
        }
        _ => return Err("Invalid target for action".into()),
    }

    if connection.status != ConnectionStatus::Configuring {
        return Err("Wrong status to chnge config".into());
    }

    ctx.auth_builder(connection.parent_id)
        .permission(CompetitionPermissionsV1::CONNECTION_CONNECT)
        .authorize()?;

    let Some(mut data) = ctx
        .db
        .tab_connection_action()
        .connection_id()
        .find(connection_id)
    else {
        return Err("Connection action could not be found.".into());
    };

    data.action = action;

    ctx.db.tab_connection_action().connection_id().update(data);

    Ok(())
}

// Versioning works be e.g.:
// MatchV1A2(ConnectionActionMatchV2)
#[derive(Debug, SpacetimeType)]
enum ConnectionAction {
    MatchV1(ConnectionActionMatch),
    RegistrationV1(ConnectionActionRegistration),
    FinishLeaderboard,
    FinishMonitoring,
}

impl ConnectionAction {
    fn is_match(&self) -> bool {
        matches!(self, ConnectionAction::MatchV1(_))
    }
    fn is_registration(&self) -> bool {
        matches!(self, ConnectionAction::RegistrationV1(_))
    }
}

#[derive(Debug, SpacetimeType, Clone, Copy)]
enum ConnectionActionMatch {
    TryStart,
    ForceStart,
}

#[derive(Debug, SpacetimeType, Clone, Copy)]
enum ConnectionActionRegistration {
    Open,
    Close,
}

pub(super) fn try_exec_action(
    connection: u32,
    target: NodeHandle,
    ctx: &ReducerContext,
    cutoff: spacetimedb::Timestamp,
) {
    let action = ctx
        .db
        .tab_connection_action()
        .connection_id()
        .find(connection)
        .unwrap();
    match target {
        NodeHandle::MatchV1(m) => {
            let match_action = action.get_match();
            match match_action {
                ConnectionActionMatch::TryStart => {
                    if let Err(error) = ctx.match_try_start(m) {
                        log::error!(
                            "Explicit Flow: match_try_start action failed through connection {} Error: {}",
                            connection,
                            error
                        );
                    }
                }
                ConnectionActionMatch::ForceStart => todo!(),
            }
        }
        NodeHandle::CompetitionV1(_) => unreachable!(),
        NodeHandle::ServerV1(_) => unreachable!(),
        NodeHandle::MonitoringV1(id) => {
            if let Err(e) = ctx.monitoring_begin_finalization(id, cutoff) {
                log::error!("Failed to finish monitoring {id}: {e}");
            }
        }
        NodeHandle::ScheduleV1(_) => unreachable!(),
        NodeHandle::LeaderboardV1(id) => {
            if let Err(e) = ctx.leaderboard_begin_finalization(id, cutoff) {
                log::error!("Failed to finish leaderboard {id}: {e}");
            }
        }
        NodeHandle::RegistrationV1(r) => {
            let registration_action = action.get_registration();
            match registration_action {
                ConnectionActionRegistration::Open => {
                    if let Err(err) = ctx.registration_open(r) {
                        log::error!(
                            "Explicit Flow: registration_open action failed through connection {} Error: {}",
                            connection,
                            err
                        );
                    }
                }
                ConnectionActionRegistration::Close => {
                    let result = ctx.registration_close(r).and_then(|()| {
                        internal_graph_resolution_node_finished(ctx, NodeHandle::RegistrationV1(r))
                    });
                    if let Err(err) = result {
                        log::error!(
                            "Explicit Flow: registration_close action failed through connection {} Error: {}",
                            connection,
                            err
                        );
                    }
                }
            }
        }
        NodeHandle::InputV1(_) => unreachable!(),
        NodeHandle::OutputV1(_) => unreachable!(),
    }
}

pub(crate) trait ConnectionActionWrite {
    fn connection_action_insert_finish(
        &self,
        competition_id: u32,
        connection_id: u32,
        target: NodeHandle,
    ) -> Result<(), String>;
    fn connection_action_delete(&self, connection_id: u32);
}
impl<Db: spacetimedb::CtxDbWrite> ConnectionActionWrite for Db {
    fn connection_action_insert_finish(
        &self,
        competition_id: u32,
        connection_id: u32,
        target: NodeHandle,
    ) -> Result<(), String> {
        use spacetimedb::Table;
        self.db()
            .tab_connection_action()
            .insert(TabConnectionAction::new(
                target,
                competition_id,
                connection_id,
            )?);
        Ok(())
    }

    fn connection_action_delete(&self, connection_id: u32) {
        self.db()
            .tab_connection_action()
            .connection_id()
            .delete(connection_id);
    }
}
