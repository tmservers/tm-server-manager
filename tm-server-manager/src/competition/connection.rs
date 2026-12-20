use std::collections::{HashMap, HashSet};

use petgraph::acyclic::Acyclic;
use spacetimedb::{
    ProcedureContext, ReducerContext, SpacetimeType, Table, ViewContext, procedure, reducer, view,
};

use crate::leaderboard::completion::LeaderboardCompletionRead;
use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1,
        connection::{
            action::{ConnectionActionWrite, try_exec_action},
            data::{ConnectionDataRead, ConnectionDataV2, ConnectionDataWrite},
            start::NodeStartWrite,
        },
        node::{NodeHandle, NodeRead},
    },
    input::InputRead,
    output::OutputRead,
    pipeline::{LbEntry, context::LbContext, error::LbError, shape::LbShape},
};

pub(super) mod action;
pub(crate) mod data;
pub(crate) mod start;

#[cfg(test)]
pub(crate) use data::{
    legacy_connection_data_count, legacy_connection_data_insert, migrate_connection_data_for_test,
};

#[spacetimedb::table(accessor= tab_connection, vis_private,
    index(accessor=connection_exists,hash(columns=[origin_variant,target_variant,origin_id,target_id])),
    index(accessor=targets_of,hash(columns=[origin_variant,origin_id])),
    index(accessor=origins_of,hash(columns=[target_variant,target_id]))
)]
#[derive(Debug, Clone, Copy)]
pub struct TabConnection {
    // We need this that the Data variant can reference this.
    #[auto_inc]
    #[primary_key]
    pub id: u32,

    #[index(btree)]
    parent_id: u32,

    origin_id: u32,
    target_id: u32,
    origin_variant: u8,
    target_variant: u8,

    kind: ConnectionKind,
    status: ConnectionStatus,
}

impl TabConnection {
    #[cfg(test)]
    pub(crate) fn for_test(origin: NodeHandle, target: NodeHandle, kind: ConnectionKind) -> Self {
        let (origin_variant, origin_id) = origin.split();
        let (target_variant, target_id) = target.split();
        TabConnection {
            id: 0,
            parent_id: 1,
            origin_id,
            target_id,
            origin_variant,
            target_variant,
            kind,
            status: ConnectionStatus::Configured,
        }
    }

    pub(crate) fn origin(&self) -> NodeHandle {
        NodeHandle::combine(self.origin_variant, self.origin_id)
    }

    pub(crate) fn target(&self) -> NodeHandle {
        NodeHandle::combine(self.target_variant, self.target_id)
    }

    pub(crate) fn is_data(&self) -> bool {
        self.kind == ConnectionKind::Data
    }

    pub(crate) fn is_wait(&self) -> bool {
        self.kind == ConnectionKind::Wait
    }

    /// A data connection passes its entries on once it is configured.
    /// Like a leaderboard which gets configured it passes nothing on before, so unfinished steps never reach its target.
    pub(crate) fn passes_data(&self) -> bool {
        self.is_data() && self.status != ConnectionStatus::Configuring
    }

    pub(crate) fn is_action(&self) -> bool {
        self.kind == ConnectionKind::Action
    }

    pub(crate) fn resolve(&mut self) {
        if self.status == ConnectionStatus::Configured {
            self.status = ConnectionStatus::Resolved
        } else {
            log::info!("Connection was not in configured state but was requested to be resolved.")
        }
    }

    pub(crate) fn is_resolved(&self) -> bool {
        self.status == ConnectionStatus::Resolved
    }

    pub(crate) fn instantiate(mut self, parent_id: u32) -> Self {
        self.parent_id = parent_id;
        self.id = 0;
        self
    }

    pub(crate) fn update_origin(&mut self, new_origin: u32) {
        self.origin_id = new_origin;
    }

    pub(crate) fn update_target(&mut self, new_target: u32) {
        self.target_id = new_target;
    }
}

#[derive(Debug, SpacetimeType, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Configuring,
    Configured,
    Resolved,
}

#[derive(Debug, SpacetimeType, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    Wait,
    Data,
    Action,
}

impl ConnectionKind {
    pub(crate) fn is_data(&self) -> bool {
        matches!(self, ConnectionKind::Data)
    }
    pub(crate) fn is_wait(&self) -> bool {
        matches!(self, ConnectionKind::Wait)
    }
    pub(crate) fn is_action(&self) -> bool {
        matches!(self, ConnectionKind::Action)
    }
}

#[derive(Debug, SpacetimeType)]
pub(crate) enum ConnectionError {
    NoParallel,
    SelfCycle,
    Cycle(NodeHandle),
    NoOtherCompetition,
    NoTemplateMix,
    InvalidNodes,
    Unauthorized,
    InternalError(String),

    InvalidTargetNode,
    InvalidOriginNode,

    InvalidKind,

    /// The steps after the target do not work with what it gets anymore.
    Steps(String),
}

/// Since we need to check either way if the two thing have the same parent we can omit specifing the competition manually.
#[procedure]
pub(crate) fn connection_create(
    ctx: &mut ProcedureContext,
    origin: NodeHandle,
    target: NodeHandle,
    kind: ConnectionKind,
) -> Result<(), ConnectionError> {
    if origin == target {
        return Err(ConnectionError::SelfCycle);
    }

    ctx.try_with_tx(|ctx| {
        let origin_parent = ctx
            .node_get_parent(origin)
            .map_err(|e| ConnectionError::InternalError(e.to_string()))?;
        let target_parent = ctx
            .node_get_parent(target)
            .map_err(|e| ConnectionError::InternalError(e.to_string()))?;

        if origin_parent != target_parent {
            return Err(ConnectionError::NoOtherCompetition);
        }

        let parent = origin_parent;
        ctx.leaderboard_ensure_editable(target)
            .map_err(ConnectionError::InternalError)?;
        if kind.is_action() {
            ctx.auth_builder(parent)
                .permission(finish_permission(target))
                .authorize()
                .map_err(|_| ConnectionError::Unauthorized)?;
        }

        ConnectionCombination {
            origin,
            target,
            kind,
        }
        .validate()?;

        if ctx.node_is_template(origin) != ctx.node_is_template(target) {
            return Err(ConnectionError::NoTemplateMix);
        }

        ctx.auth_builder(origin_parent)
            .permission(CompetitionPermissionsV1::CONNECTION_CONNECT)
            .authorize()
            .map_err(|e| ConnectionError::Unauthorized)?;

        let mut set = HashSet::new();
        set.insert(origin);
        set.insert(target);

        let (split_connection_from_variant, split_connection_from) = origin.split();
        let (split_connection_to_variant, split_connection_to) = target.split();
        if ctx
            .db
            .tab_connection()
            .connection_exists()
            .filter((
                split_connection_from_variant,
                split_connection_to_variant,
                split_connection_from,
                split_connection_to,
            ))
            .next()
            .is_some()
        {
            return Err(ConnectionError::NoParallel);
        };

        let competition_connections = ctx
            .db
            .tab_connection()
            .parent_id()
            .filter(origin_parent)
            .collect::<Vec<_>>();

        for connection in &competition_connections {
            set.insert(NodeHandle::combine(
                connection.origin_variant,
                connection.origin_id,
            ));
            set.insert(NodeHandle::combine(
                connection.target_variant,
                connection.target_id,
            ));
        }

        let mut map = HashMap::with_capacity(set.len());
        let mut graph = petgraph::graph::Graph::new();
        for set_entry in set.into_iter() {
            let index = graph.add_node(set_entry);
            map.insert(set_entry, index);
        }

        let edge_extension = competition_connections
            .into_iter()
            .map(|c| {
                (
                    *map.get(&c.origin()).unwrap(),
                    *map.get(&c.target()).unwrap(),
                    c.kind,
                )
            })
            .collect::<Vec<_>>();

        graph.extend_with_edges(edge_extension);

        let error_context_graph = graph.clone();

        let mut graph = Acyclic::try_from_graph(graph)
            .map_err(|e| ConnectionError::Cycle(error_context_graph[e.node_id()]))?;
        graph
            .try_add_edge(*map.get(&origin).unwrap(), *map.get(&target).unwrap(), kind)
            .map_err(|e| match e {
                petgraph::acyclic::AcyclicEdgeError::Cycle(cycle) => {
                    ConnectionError::Cycle(graph[cycle.node_id()])
                }
                petgraph::acyclic::AcyclicEdgeError::SelfLoop => ConnectionError::SelfCycle,
                petgraph::acyclic::AcyclicEdgeError::InvalidEdge => ConnectionError::InvalidNodes,
            })?;

        let (origin_variant, origin_id) = origin.split();
        let (target_variant, target_id) = target.split();
        let connection = ctx
            .db
            .tab_connection()
            .try_insert(TabConnection {
                id: 0,
                parent_id: origin_parent,
                origin_id,
                target_id,
                origin_variant,
                target_variant,
                kind,
                status: ConnectionStatus::Configuring,
            })
            .map_err(|e| ConnectionError::InternalError(e.to_string()))?;

        //If we insert Data Settings we also need to add a row in the data table.
        match connection.kind {
            ConnectionKind::Wait => (),
            ConnectionKind::Data => {
                ctx.connection_data_insert(ConnectionDataV2::new(
                    connection.id,
                    connection.parent_id,
                ))
                .map_err(|e| ConnectionError::InternalError(e.to_string()))?;
                // It passes nothing on until it gets configured, which checks the target.
            }
            ConnectionKind::Action => {
                ctx.connection_action_insert_finish(parent, connection.id, target)
                    .map_err(ConnectionError::InternalError)?;
            }
        }

        Ok(())
    })
}

#[reducer]
pub(crate) fn connection_configured(
    ctx: &ReducerContext,
    connection_id: u32,
) -> Result<(), String> {
    let Some(connection) = ctx.db.tab_connection().id().find(connection_id) else {
        return Err("Connection not found.".into());
    };

    ctx.auth_builder(connection.parent_id)
        .permission(CompetitionPermissionsV1::CONNECTION_CONFIGURED)
        .authorize()?;

    connection_configure(ctx, connection)
}

/// Configures the connection once its steps work with what its origin outputs and its target with what it passes on.
fn connection_configure(ctx: &ReducerContext, mut connection: TabConnection) -> Result<(), String> {
    if connection.status != ConnectionStatus::Configuring {
        return Err("Wrong status to configure".into());
    }

    ctx.leaderboard_ensure_editable(connection.target())?;
    if connection.is_action() {
        ctx.auth_builder(connection.parent_id)
            .permission(finish_permission(connection.target()))
            .authorize()?;
        if ctx.node_is_finished(connection.origin()) {
            return Err("Connect a schedule before it fires".into());
        }
        if connection.target().is_leaderboard()
            && ctx
                .leaderboard_manual_finished(connection.target().id())
                .is_none()
        {
            return Err("Enable manual leaderboard completion first".into());
        }
    }
    if connection.is_data() {
        let Some(data) = ctx.connection_data_find(connection.id) else {
            return Err("Connection data could not be found.".into());
        };
        let origin = connection.origin();
        data.check(origin, ctx.node_output_shape(origin)?)?;
    }

    connection.status = ConnectionStatus::Configured;
    ctx.db.tab_connection().id().update(connection);

    // From now on the target gets what it passes on, so the steps after it have to work with that.
    // A failure rolls the transaction back, so the connection keeps getting configured.
    ctx.node_check_target(connection.target())?;

    // The origin could have finished already, then nothing would resolve the connection anymore.
    if ctx.node_is_finished(connection.origin()) {
        connection.resolve();
        ctx.db.tab_connection().id().update(connection);
        advance(ctx, CompetitionConnection::from(connection), ctx.timestamp);
    }

    Ok(())
}

/// Allows to change the connection again as long as its target did not take what it passes on yet.
#[reducer]
fn connection_unconfigure(ctx: &ReducerContext, connection_id: u32) -> Result<(), String> {
    let Some(mut connection) = ctx.db.tab_connection().id().find(connection_id) else {
        return Err("Connection not found.".into());
    };

    ctx.auth_builder(connection.parent_id)
        .permission(CompetitionPermissionsV1::CONNECTION_CONFIGURED)
        .authorize()?;

    ctx.leaderboard_ensure_editable(connection.target())?;
    // A resolved connection already passed everything on.
    if connection.status != ConnectionStatus::Configured {
        return Err(
            "Only configured connections which are not resolved yet can be changed again.".into(),
        );
    }

    connection.status = ConnectionStatus::Configuring;
    ctx.db.tab_connection().id().update(connection);

    // The target does not get what it passes on anymore.
    ctx.node_check_target(connection.target())?;

    Ok(())
}

#[derive(Debug, SpacetimeType)]
pub struct CompetitionConnection {
    id: u32,
    competition_id: u32,

    origin: NodeHandle,
    target: NodeHandle,

    kind: ConnectionKind,
    status: ConnectionStatus,
}

impl CompetitionConnection {
    pub(crate) fn is_action(&self) -> bool {
        self.kind == ConnectionKind::Action
    }
}

impl From<TabConnection> for CompetitionConnection {
    fn from(v: TabConnection) -> Self {
        CompetitionConnection {
            origin: NodeHandle::combine(v.origin_variant, v.origin_id),
            target: NodeHandle::combine(v.target_variant, v.target_id),
            kind: v.kind,
            id: v.id,
            status: v.status,
            competition_id: v.parent_id,
        }
    }
}

#[view(accessor=competition_connections,public)]
pub fn competition_connections(
    ctx: &ViewContext,
    competition_id: u32,
) -> Vec<CompetitionConnection> {
    ctx.db
        .tab_connection()
        .parent_id()
        .filter(competition_id)
        .map(CompetitionConnection::from)
        .collect()
}

pub(crate) fn internal_graph_resolution_node_finished(
    ctx: &ReducerContext,
    trigger: NodeHandle,
) -> Result<(), String> {
    resolve_at(ctx, trigger, ctx.timestamp)
}

pub(crate) fn resolve_at(
    ctx: &ReducerContext,
    trigger: NodeHandle,
    cutoff: spacetimedb::Timestamp,
) -> Result<(), String> {
    let affected_connections = ctx
        .db
        .tab_connection()
        .targets_of()
        .filter(trigger.split())
        .filter(|c| c.status == ConnectionStatus::Configured)
        .map(|mut c| {
            c.resolve();
            ctx.db.tab_connection().id().update(c);
            CompetitionConnection::from(c)
        });

    for affected_connection in affected_connections {
        advance(ctx, affected_connection, cutoff);
    }

    Ok(())
}

/// Lets the target of a resolved connection advance once it does not wait for anything else anymore.
fn advance(
    ctx: &ReducerContext,
    affected_connection: CompetitionConnection,
    cutoff: spacetimedb::Timestamp,
) {
    // If that connection is a action connection it cannot be the last missing connection
    // because it is not counted in the first place so we can safely skip it.
    if affected_connection.is_action() {
        try_exec_action(
            affected_connection.id,
            affected_connection.target,
            ctx,
            cutoff,
        );

        // Action connections dont influence anything else.
        return;
    }

    let pending_connections = ctx
        .db
        .tab_connection()
        .origins_of()
        .filter(affected_connection.target.split())
        // Action connections dont influence the implicit advance flow.
        // If the connection is resolved we discard it so if everything is resolved we have an empty array.
        .filter(|c| !c.is_action() && !c.is_resolved())
        .collect::<Vec<_>>();

    // When no more pending connections are left it is safe to implicitly start depending nodes.
    if pending_connections.is_empty() {
        log::warn!("The node can be started now.");

        let result = match affected_connection.target {
            // A node which cannot start is kept and tried again once a server becomes available.
            node @ NodeHandle::MatchV1(_) => ctx.node_start(node),
            NodeHandle::CompetitionV1(c) => {
                let inputs = ctx.inputs_in_parent(c);

                for input in inputs {
                    let result =
                        internal_graph_resolution_node_finished(ctx, NodeHandle::InputV1(input.id));

                    if let Err(error) = result {
                        log::error!(
                            "Implicit Flow: Node should have been ready but action failed. Error: {error}"
                        );
                    }
                }

                Ok(())
            }
            node @ NodeHandle::ScheduleV1(_) => ctx.node_start(node),
            NodeHandle::ServerV1(_) | NodeHandle::MonitoringV1(_) => unreachable!(),
            NodeHandle::RegistrationV1(_) => unreachable!(),
            NodeHandle::InputV1(n) => {
                internal_graph_resolution_node_finished(ctx, NodeHandle::InputV1(n))
            }
            NodeHandle::OutputV1(n) => {
                let output = ctx.output_find(n);
                if output.is_err() {
                    log::error!("Hit a output node but it does not exist!");
                    return;
                };
                let output = output.unwrap();

                internal_graph_resolution_node_finished(
                    ctx,
                    NodeHandle::CompetitionV1(output.get_comp_id()),
                )
            }
            NodeHandle::LeaderboardV1(n) => {
                // Explicit completion releases dependents when its result is published.
                if ctx.node_is_finished(NodeHandle::LeaderboardV1(n)) {
                    internal_graph_resolution_node_finished(ctx, NodeHandle::LeaderboardV1(n))
                } else {
                    Ok(())
                }
            }
        };

        if let Err(error) = result {
            log::error!(
                "Implicit Flow: Node should have been ready but action failed. Error: {error}"
            )
        };
    } else {
        log::info!(
            "There are still nodes that are not finished!, Pending Nodes: {pending_connections:?}"
        );
    }
}

pub(crate) trait ConnectionRead {
    /* fn connection_filter_permitted_players(
        &self,
        connection: TabConnection,
    ) -> Vec<PermittedPlayer>; */

    //fn connection_receive_leaderboard(&self, connection: TabConnection) -> Vec<PermittedPlayer>;

    /// What the connection would pass on, its steps are checked against the input on the way.
    fn connection_shape(
        &self,
        connection: TabConnection,
        input: LbShape,
    ) -> Result<LbShape, LbError>;

    /// The connections inside of a competition.
    fn connections_in_competition(
        &self,
        competition_id: u32,
    ) -> impl Iterator<Item = TabConnection>;
    /// The connections which have the node as their target.
    fn connection_origins_of(&self, node: NodeHandle) -> impl Iterator<Item = TabConnection>;
    /// The connections which have the node as their origin.
    fn connection_targets_of(&self, node: NodeHandle) -> impl Iterator<Item = TabConnection>;
}
/// The steps of a data connection, any other connection has none.
fn data_of(
    ctx: &impl spacetimedb::CtxDbRead,
    connection: &TabConnection,
) -> Result<ConnectionDataV2, LbError> {
    if !connection.is_data() {
        return Err(LbError::new(format!(
            "Connection {} is not a data connection.",
            connection.id
        )));
    }
    ctx.connection_data_find(connection.id).ok_or_else(|| {
        LbError::new(format!(
            "Data connection {} has no data, it might not be migrated yet.",
            connection.id
        ))
    })
}

/// The entries the data connection passes on from `data`, the output of its origin.
pub(crate) fn connection_resolve_leaderboard(
    cx: &LbContext,
    connection: TabConnection,
    data: Vec<LbEntry>,
) -> Result<Vec<LbEntry>, LbError> {
    data_of(cx, &connection)?.evaluate(&cx.at(connection.origin()), data)
}

impl<Db: spacetimedb::CtxDbRead> ConnectionRead for Db {
    fn connection_shape(
        &self,
        connection: TabConnection,
        input: LbShape,
    ) -> Result<LbShape, LbError> {
        data_of(self, &connection)?.check(connection.origin(), input)
    }

    fn connections_in_competition(
        &self,
        competition_id: u32,
    ) -> impl Iterator<Item = TabConnection> {
        self.db_read_only()
            .tab_connection()
            .parent_id()
            .filter(competition_id)
    }

    fn connection_origins_of(&self, node: NodeHandle) -> impl Iterator<Item = TabConnection> {
        self.db_read_only()
            .tab_connection()
            .origins_of()
            .filter(node.split())
    }

    fn connection_targets_of(&self, node: NodeHandle) -> impl Iterator<Item = TabConnection> {
        self.db_read_only()
            .tab_connection()
            .targets_of()
            .filter(node.split())
    }
}

pub(crate) trait ConnectionWrite: ConnectionRead {
    fn connection_insert(&self, connection: TabConnection) -> Result<TabConnection, String>;
    /// Copies the data of a connection over to its instantiated one.
    fn connection_data_instantiate(
        &self,
        old_connection: &TabConnection,
        new_connection: &TabConnection,
    ) -> Result<(), String>;
    fn connection_delete(&self, connection_id: u32) -> Result<(), String>;
    /// Deletes all connections involving the node.
    fn node_connections_delete(&self, node: NodeHandle);
}
impl<Db: spacetimedb::CtxDbWrite> ConnectionWrite for Db {
    fn connection_insert(&self, connection: TabConnection) -> Result<TabConnection, String> {
        Ok(self.db().tab_connection().try_insert(connection)?)
    }

    fn connection_data_instantiate(
        &self,
        old_connection: &TabConnection,
        new_connection: &TabConnection,
    ) -> Result<(), String> {
        let Some(old_connection_data) = self.connection_data_find(old_connection.id) else {
            return Err("Connection data could not be found.".into());
        };
        self.connection_data_insert(
            old_connection_data.instantiate(new_connection.id, new_connection.parent_id),
        )
    }

    fn connection_delete(&self, connection_id: u32) -> Result<(), String> {
        let Some(connection) = self.db().tab_connection().id().find(connection_id) else {
            return Err("Connection not found".into());
        };

        if connection.is_action() {
            self.connection_action_delete(connection.id);
        }
        if connection.is_data() {
            self.connection_data_delete(connection.id);
        }

        self.db().tab_connection().id().delete(connection.id);

        Ok(())
    }

    fn node_connections_delete(&self, node: NodeHandle) {
        let connections = self
            .db()
            .tab_connection()
            .origins_of()
            .filter(node.split())
            .chain(self.db().tab_connection().targets_of().filter(node.split()));
        for connection in connections {
            if connection.is_action() {
                self.connection_action_delete(connection.id);
                continue;
            }
            if connection.is_data() {
                self.connection_data_delete(connection.id);
                continue;
            }
        }
        self.db().tab_connection().origins_of().delete(node.split());
        self.db().tab_connection().targets_of().delete(node.split());
    }
}

// Connection Rules
// Schedule:
// -> as origin: only wait and action connection.
// -> as target: only wait (also has to be set to relative).
// Competition:
// -> as origin: data and wait.
// -> as target: data and wait.
// Input:
// -> as origin: everything.
// -> as target: not allowed.
// Output:
// -> as origin: not allowed..
// -> as target: data and wait.
// Match:
// -> as origin: Everything.
// -> as target: Everything.
// Registration:
// -> as origin: Everything.
// -> as target: Action.
// Server:
// -> as origin: not allowed.
// -> as target: not allowed.
// Leadarboard: TODO

fn finish_permission(target: NodeHandle) -> CompetitionPermissionsV1 {
    match target {
        NodeHandle::MonitoringV1(_) => CompetitionPermissionsV1::MONITORING_RUN,
        _ => CompetitionPermissionsV1::LEADERBOARD_FINISH,
    }
}

struct ConnectionCombination {
    origin: NodeHandle,
    target: NodeHandle,
    kind: ConnectionKind,
}

impl ConnectionCombination {
    fn validate(self) -> Result<(), ConnectionError> {
        let origin = self.origin;
        let target = self.target;
        let kind = self.kind;

        if target.is_input() || (matches!(target, NodeHandle::MonitoringV1(_)) && !kind.is_action())
        {
            return Err(ConnectionError::InvalidTargetNode);
        }
        if origin.is_output() {
            return Err(ConnectionError::InvalidOriginNode);
        }
        /* if origin.is_server() || target.is_server() {
            return Err("Server cannot be involved in connection.".into());
        }
        if origin.is_schedule() && kind.is_data() {
            return Err("Cannot have a schedule with data connection".into());
        } */

        if kind.is_action()
            && !(origin.is_schedule()
                && (target.is_leaderboard() || matches!(target, NodeHandle::MonitoringV1(_))))
        {
            return Err(ConnectionError::InvalidKind);
        }

        if origin.is_match() || target.is_match() {
            return Ok(());
        }

        /* if origin.is_schedule() && target.is_match() {
            return Ok(());
        } */

        //TODO cover all cases and make it reject by default.
        return Ok(());

        /* Err(format!(
            "Unhandled Case: Combination of origin: {:?} and target: {:?} is not allowed.",
            origin, target
        )) */
    }
}

#[reducer]
fn connection_delete(ctx: &ReducerContext, id: u32) -> Result<(), String> {
    let Some(connection) = ctx.db.tab_connection().id().find(id) else {
        return Err(String::new());
    };
    ctx.auth_builder(connection.parent_id)
        .permission(CompetitionPermissionsV1::CONNECTION_DELETE)
        .authorize()?;

    ctx.leaderboard_ensure_editable(connection.target())?;
    if connection.status == ConnectionStatus::Resolved {
        return Err(String::new());
    }
    ctx.connection_delete(id)
}

/// Inserts a configured data connection with the slot, returns its id.
#[cfg(test)]
pub(crate) fn data_connection_for_test(
    ctx: &ReducerContext,
    origin: NodeHandle,
    target: NodeHandle,
    slot: u16,
) -> Result<u32, String> {
    let connection = ctx.connection_insert(TabConnection::for_test(
        origin,
        target,
        ConnectionKind::Data,
    ))?;
    ctx.connection_data_insert(ConnectionDataV2::new(connection.id, 1).with_slot(slot))?;
    Ok(connection.id)
}

#[cfg(test)]
mod tests {
    use spacetimedb::test_utils::TestAuth;

    use super::*;
    use crate::{
        competition::{
            connection::data::{ConnectionDataV2, ConnectionDataWrite},
            node::NodeRead,
        },
        leaderboard::test_util::configured_leaderboard,
        pipeline::{
            LbKey, LbSettingsV3,
            shape::LbOrigins,
            steps::select::{LbSelectPlaces, LbSelectSettings},
            test_util::test_context,
        },
        tm_match::leaderboard::{MatchLeaderboardWrite, MatchRoundPlayer},
    };

    fn connect(origin: NodeHandle, target: NodeHandle, kind: ConnectionKind) -> TabConnection {
        TabConnection::for_test(origin, target, kind)
    }

    #[test]
    fn a_node_gets_the_entries_of_all_its_data_connections() {
        let test = test_context(&[]);
        let leaderboard = NodeHandle::LeaderboardV1(3);
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            for origin in [NodeHandle::MatchV1(1), NodeHandle::MatchV1(2)] {
                let connection =
                    ctx.connection_insert(connect(origin, leaderboard, ConnectionKind::Data))?;
                ctx.connection_data_insert(ConnectionDataV2::new(connection.id, 1))?;
            }
            // Only data connections pass entries on.
            ctx.connection_insert(connect(
                NodeHandle::RegistrationV1(1),
                leaderboard,
                ConnectionKind::Wait,
            ))?;
            Ok::<_, String>(())
        })
        .unwrap();

        let shape = test
            .anonymous_view_context()
            .node_input_shape(leaderboard)
            .unwrap();

        assert_eq!(shape.origins, LbOrigins::Many);
        assert!(shape.rounds && !shape.standings);
    }

    /// Two matches go into leaderboard 1, which goes into leaderboard 2 selecting the first places.
    fn configured_after_a_leaderboard(scope: Vec<LbKey>) -> spacetimedb::test_utils::TestContext {
        let test = test_context(&[]);
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            configured_leaderboard(ctx, 1, Vec::new());
            configured_leaderboard(
                ctx,
                2,
                vec![
                    LbSettingsV3::Match,
                    LbSettingsV3::Select(LbSelectSettings {
                        scope: scope.clone(),
                        places: LbSelectPlaces::FirstN(1),
                    }),
                ],
            );
            for (origin, target) in [
                (NodeHandle::MatchV1(1), NodeHandle::LeaderboardV1(1)),
                (NodeHandle::MatchV1(2), NodeHandle::LeaderboardV1(1)),
                (NodeHandle::LeaderboardV1(1), NodeHandle::LeaderboardV1(2)),
            ] {
                let connection =
                    ctx.connection_insert(connect(origin, target, ConnectionKind::Data))?;
                ctx.connection_data_insert(ConnectionDataV2::new(connection.id, 1))?;
            }
            Ok::<_, String>(())
        })
        .unwrap();
        test
    }

    #[test]
    fn steps_saved_while_a_leaderboard_before_them_got_configured_are_checked_again() {
        // Leaderboard 2 was checked while leaderboard 1 still output nothing, now it gets the rounds of two matches.
        let test = configured_after_a_leaderboard(Vec::new());

        let error = test
            .anonymous_view_context()
            .node_check_dependents(NodeHandle::LeaderboardV1(1))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "LeaderboardV1(2) step 2: Places only exist in a single leaderboard, merge the entries or select per origin."
        );
    }

    #[test]
    fn steps_which_still_work_with_what_they_get_now_pass_the_check_again() {
        let test = configured_after_a_leaderboard(vec![LbKey::Origin]);

        let checked = test
            .anonymous_view_context()
            .node_check_dependents(NodeHandle::LeaderboardV1(1));

        assert!(checked.is_ok());
    }

    #[test]
    fn only_unresolved_connections_keep_a_node_waiting() {
        let test = test_context(&[]);
        let target = NodeHandle::MatchV1(9);
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            let mut finished = connect(NodeHandle::MatchV1(1), target, ConnectionKind::Data);
            finished.resolve();
            ctx.connection_insert(finished)?;
            ctx.connection_insert(connect(
                NodeHandle::MatchV1(2),
                target,
                ConnectionKind::Wait,
            ))?;
            // Actions only trigger something, the match does not rely on them.
            ctx.connection_insert(connect(
                NodeHandle::MatchV1(3),
                target,
                ConnectionKind::Action,
            ))?;
            Ok::<_, String>(())
        })
        .unwrap();

        let pending = test.anonymous_view_context().node_pending_origins(target);

        assert_eq!(pending, vec![NodeHandle::MatchV1(2)]);
    }

    #[test]
    fn a_passing_node_is_finished_once_everything_before_it_is() {
        let test = test_context(&[]);
        let (waiting, done) = (NodeHandle::OutputV1(1), NodeHandle::OutputV1(2));
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            ctx.connection_insert(connect(
                NodeHandle::MatchV1(1),
                waiting,
                ConnectionKind::Data,
            ))?;
            Ok::<_, String>(())
        })
        .unwrap();

        let cx = test.anonymous_view_context();

        assert!(!cx.node_is_finished(waiting));
        assert!(cx.node_is_finished(done));
    }

    #[test]
    fn only_targets_which_took_the_output_rely_on_a_node() {
        let test = test_context(&[]);
        let origin = NodeHandle::MatchV1(1);
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            for (target, kind, resolved) in [
                (NodeHandle::MatchV1(2), ConnectionKind::Data, true),
                (NodeHandle::MatchV1(3), ConnectionKind::Data, false),
                (NodeHandle::MatchV1(4), ConnectionKind::Action, true),
            ] {
                let mut connection = connect(origin, target, kind);
                if resolved {
                    connection.resolve();
                }
                ctx.connection_insert(connection)?;
            }
            Ok::<_, String>(())
        })
        .unwrap();

        let dependents = test.anonymous_view_context().node_dependents(origin);

        assert_eq!(dependents, vec![NodeHandle::MatchV1(2)]);
    }

    fn select_first() -> LbSettingsV3 {
        LbSettingsV3::Select(LbSelectSettings {
            scope: Vec::new(),
            places: LbSelectPlaces::FirstN(1),
        })
    }

    /// Matches 1 and 2 go into leaderboard 1, which goes into leaderboard 2 through a connection still getting configured.
    /// Its steps were saved while leaderboard 1 got configured and output nothing, returns its id.
    fn half_configured(
        connection_steps: Vec<LbSettingsV3>,
        target_steps: Vec<LbSettingsV3>,
    ) -> (spacetimedb::test_utils::TestContext, u32) {
        let test = test_context(&[
            (1, tm_server_types::config::TmMode::Rounds),
            (2, tm_server_types::config::TmMode::Rounds),
        ]);
        let id = test
            .with_reducer_tx(TestAuth::internal(), |ctx| {
                configured_leaderboard(ctx, 1, Vec::new());
                configured_leaderboard(ctx, 2, target_steps.clone());
                for match_id in [1, 2] {
                    ctx.match_round_player_insert(MatchRoundPlayer::for_test(
                        match_id,
                        match_id * 10,
                        1,
                        5,
                    ))?;
                    data_connection_for_test(
                        ctx,
                        NodeHandle::MatchV1(match_id),
                        NodeHandle::LeaderboardV1(1),
                        0,
                    )?;
                }
                let mut connection = connect(
                    NodeHandle::LeaderboardV1(1),
                    NodeHandle::LeaderboardV1(2),
                    ConnectionKind::Data,
                );
                connection.status = ConnectionStatus::Configuring;
                let connection = ctx.connection_insert(connection)?;
                ctx.connection_data_insert(
                    ConnectionDataV2::new(connection.id, 1).with_settings(connection_steps.clone()),
                )?;
                Ok::<_, String>(connection.id)
            })
            .unwrap();
        (test, id)
    }

    fn configure(test: &spacetimedb::test_utils::TestContext, id: u32) -> Result<(), String> {
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            let connection = ctx.db.tab_connection().id().find(id).unwrap();
            connection_configure(ctx, connection)
        })
    }

    fn status(test: &spacetimedb::test_utils::TestContext, id: u32) -> ConnectionStatus {
        test.with_reducer_tx(TestAuth::internal(), |ctx| {
            Ok::<_, String>(ctx.db.tab_connection().id().find(id).unwrap().status)
        })
        .unwrap()
    }

    #[test]
    fn a_connection_still_getting_configured_does_not_block_the_nodes_around_it() {
        // Places without a match step do not work with the rounds leaderboard 1 outputs now.
        let (test, _) = half_configured(vec![select_first()], Vec::new());
        let cx = test.anonymous_view_context();

        // This is what configuring leaderboard 1 checks.
        assert!(
            cx.node_check_dependents(NodeHandle::LeaderboardV1(1))
                .is_ok()
        );
        assert!(
            cx.node_input_shape(NodeHandle::LeaderboardV1(2))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn configuring_a_connection_with_broken_steps_names_the_connection() {
        let (test, id) = half_configured(vec![select_first()], Vec::new());

        let error = configure(&test, id).unwrap_err();

        assert_eq!(
            error,
            format!(
                "Connection {id} step 1: Places only exist in standings, add a match or merge step first."
            )
        );
        assert_eq!(status(&test, id), ConnectionStatus::Configuring);
    }

    #[test]
    fn configuring_a_connection_checks_the_steps_after_it() {
        // The connection passes the rounds of two matches on, leaderboard 2 selects places of a single one.
        let (test, id) = half_configured(Vec::new(), vec![LbSettingsV3::Match, select_first()]);

        let error = configure(&test, id).unwrap_err();

        assert_eq!(
            error,
            "LeaderboardV1(2) step 2: Places only exist in a single leaderboard, merge the entries or select per origin."
        );
        assert_eq!(status(&test, id), ConnectionStatus::Configuring);
    }

    #[test]
    fn the_target_gets_the_entries_once_the_connection_is_configured() {
        let (test, id) = half_configured(Vec::new(), Vec::new());
        let users = |test: &spacetimedb::test_utils::TestContext| -> Vec<u32> {
            test.anonymous_view_context()
                .node_resolve_output_data(NodeHandle::LeaderboardV1(2))
                .unwrap()
                .iter()
                .map(|e| e.user_id)
                .collect()
        };

        assert!(users(&test).is_empty());
        configure(&test, id).unwrap();

        assert_eq!(users(&test), vec![10, 20]);
        assert_eq!(status(&test, id), ConnectionStatus::Configured);
    }
}
