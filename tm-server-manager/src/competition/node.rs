use std::collections::{HashMap, HashSet};

use spacetimedb::{ProcedureContext, ReducerContext, SpacetimeType, Uuid, procedure, reducer};

use crate::leaderboard::completion::LeaderboardCompletionRead;
use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1, CompetitionRead, CompetitionWrite,
        connection::{
            ConnectionRead, ConnectionWrite, connection_resolve_leaderboard,
            data::ConnectionDataRead, start::node_start_failure_clear,
        },
        roles::CompetitionMemberRead,
        tab_competition__view,
    },
    input::{InputRead, InputWrite},
    leaderboard::{LeadearboardRead, LeaderboardWrite, leaderboard_evaluate},
    monitoring::{MonitoringOutput, MonitoringRead, MonitoringWrite},
    output::{OutputRead, OutputWrite},
    pipeline::{
        LbEntry, context::LbContext, error::LbError, modes::match_standings, shape::LbShape,
    },
    raw_server::player::PermittedPlayer,
    registration::{RegistrationRead, RegistrationWrite, team::TeamRead},
    schedule::{ScheduleRead, ScheduleWrite},
    tm_match::{
        MatchRead, MatchStatus, MatchWrite,
        entrant::{MatchEntrantRead, MatchEntrantWrite},
        leaderboard::MatchLeadearboardRead,
    },
    tm_server::{ServerRead, ServerWrite},
    user::UserRead,
};
mod position;

pub use position::*;

#[derive(Debug, PartialEq, Eq, Clone, Copy, SpacetimeType, Hash)]
#[non_exhaustive]
pub enum NodeHandle {
    MatchV1(u32),
    CompetitionV1(u32),
    ScheduleV1(u32),
    ServerV1(u32),
    InputV1(u32),
    OutputV1(u32),
    RegistrationV1(u32),
    LeaderboardV1(u32),
    MonitoringV1(u32),
}

// This is done because of a petgraph trait bound.
impl Default for NodeHandle {
    fn default() -> Self {
        log::error!(
            "Tried to call the deafault implementation of NodeKindHandle.
            This should not be possible and is only implemented because of a petgraph trait bound."
        );
        panic!()
    }
}

impl NodeHandle {
    pub(crate) fn split(self) -> (u8, u32) {
        match self {
            NodeHandle::MatchV1(m) => (1, m),
            NodeHandle::CompetitionV1(c) => (2, c),
            NodeHandle::ScheduleV1(s) => (3, s),
            NodeHandle::ServerV1(m) => (4, m),
            NodeHandle::InputV1(h) => (5, h),
            NodeHandle::OutputV1(h) => (6, h),
            NodeHandle::RegistrationV1(r) => (7, r),
            NodeHandle::LeaderboardV1(l) => (8, l),
            NodeHandle::MonitoringV1(id) => (9, id),
        }
    }

    pub(crate) fn combine(variant: u8, value: u32) -> Self {
        match variant {
            1 => Self::MatchV1(value),
            2 => Self::CompetitionV1(value),
            3 => Self::ScheduleV1(value),
            4 => Self::ServerV1(value),
            5 => Self::InputV1(value),
            6 => Self::OutputV1(value),
            7 => Self::RegistrationV1(value),
            8 => Self::LeaderboardV1(value),
            9 => Self::MonitoringV1(value),
            _ => unreachable!(),
        }
    }

    /* pub(crate) fn is_template(&self, ctx: &ReducerContext) -> bool {
        match self {
            NodeHandle::MatchV1(m) => {
                let node = ctx.match_find(*m).unwrap();
                node.is_template()
            }
            NodeHandle::CompetitionV1(c) => {
                let node = ctx.db.tab_competition().id().find(c).unwrap();
                node.is_template()
            }
            NodeHandle::ScheduleV1(s) => {
                let node = ctx.db.tab_schedule().id().find(s).unwrap();
                node.is_template()
            }
            NodeHandle::ServerV1(n) => {
                let node = ctx.server_find(*n).unwrap();
                node.is_template()
            }
            NodeHandle::RegistrationV1(reg) => {
                let node = ctx.db.tab_registration().id().find(reg).unwrap();
                node.is_template()
            }
            NodeHandle::InputV1(n) => {
                let node = ctx.db.tab_input().id().find(n).unwrap();
                node.is_template()
            }
            NodeHandle::OutputV1(n) => {
                let node = ctx.db.tab_output().id().find(n).unwrap();
                node.is_template()
            }
            NodeHandle::LeaderboardV1(n) => {
                let node = ctx.db.tab_leaderboard_v2().id().find(n).unwrap();
                node.is_template()
            }
        }
    } */

    pub(crate) fn is_match(&self) -> bool {
        matches!(self, NodeHandle::MatchV1(_))
    }
    pub(crate) fn is_server(&self) -> bool {
        matches!(self, NodeHandle::ServerV1(_))
    }
    pub(crate) fn is_input(&self) -> bool {
        matches!(self, NodeHandle::InputV1(_))
    }
    pub(crate) fn is_output(&self) -> bool {
        matches!(self, NodeHandle::OutputV1(_))
    }
    pub(crate) fn is_competition(&self) -> bool {
        matches!(self, NodeHandle::CompetitionV1(_))
    }
    pub(crate) fn is_registration(&self) -> bool {
        matches!(self, NodeHandle::RegistrationV1(_))
    }
    pub(crate) fn is_schedule(&self) -> bool {
        matches!(self, NodeHandle::ScheduleV1(_))
    }
    pub(crate) fn is_leaderboard(&self) -> bool {
        matches!(self, NodeHandle::LeaderboardV1(_))
    }

    pub(crate) fn id(&self) -> u32 {
        self.split().1
    }
}

/* pub trait NodeType {
    fn ready(&self, ctx: &ReducerContext) -> Result<(), String>;
}

impl NodeType for NodeHandle {
    fn ready(&self, ctx: &ReducerContext) -> Result<(), String> {
        match self {
            NodeHandle::MatchV1(match_id) => ctx.match_set_preparation(*match_id, ctx.timestamp),
            NodeHandle::CompetitionV1(c) => todo!(), // trigger the input node.
            NodeHandle::ServerV1(_) => todo!(),
            NodeHandle::ScheduleV1(s) => ctx.schedule_start_relative(*s, ctx.timestamp),
            NodeHandle::RegistrationV1(r) => unreachable!(),
            NodeHandle::InputV1(_) => todo!(),
            NodeHandle::OutputV1(_) => todo!(),
            // Nothing should really happen here because the leaderboard will recompute itself.
            NodeHandle::LeaderboardV1(_) => Ok(()),
        }
    }
} */

#[reducer]
pub(crate) fn node_delete(ctx: &ReducerContext, node: NodeHandle) -> Result<(), String> {
    let parent = ctx.node_get_parent(node)?;
    ctx.auth_builder(parent)
        .permission(CompetitionPermissionsV1::NODE_DELETE)
        .authorize()?;

    ctx.node_delete(node)
}

pub(crate) trait NodeRead {
    fn node_permitted_players_input(&self, node: NodeHandle) -> Vec<PermittedPlayer>;
    fn node_get_parent(&self, node: NodeHandle) -> Result<u32, String>;
    fn node_resolve_input_data(&self, node: NodeHandle) -> Result<Vec<LbEntry>, LbError>;
    fn node_resolve_output_data(&self, node: NodeHandle) -> Result<Vec<LbEntry>, LbError>;
    /// What the node would get as input from its configured data connections, the steps on the way are checked.
    fn node_input_shape(&self, node: NodeHandle) -> Result<LbShape, LbError>;
    /// What the node would output, the steps on the way are checked.
    fn node_output_shape(&self, node: NodeHandle) -> Result<LbShape, LbError>;
    /// Checks the steps after the node again, they were checked against what it output back then.
    /// Connections still getting configured pass nothing on, they are checked when they get configured.
    fn node_check_dependents(&self, node: NodeHandle) -> Result<(), LbError>;
    /// Checks the steps of the node again because what it gets changed, and everything after it.
    fn node_check_target(&self, node: NodeHandle) -> Result<(), LbError>;
    /// The nodes this node still waits for, action connections do not count.
    fn node_pending_origins(&self, node: NodeHandle) -> Vec<NodeHandle>;
    /// The nodes which already took what this node passes on, action connections do not count.
    fn node_dependents(&self, node: NodeHandle) -> Vec<NodeHandle>;
    /// Whether the node is done, so what it outputs does not change anymore.
    fn node_is_finished(&self, node: NodeHandle) -> bool;
    fn node_is_template(&self, node: NodeHandle) -> bool;
}
impl<Db: spacetimedb::CtxDbRead> NodeRead for Db {
    fn node_permitted_players_input(&self, node: NodeHandle) -> Vec<PermittedPlayer> {
        let mut map: HashMap<Uuid, PermittedPlayer> = HashMap::new();

        let parent = self.node_get_parent(node).unwrap();

        let tree = self.competition_ancestors(parent);
        for comp in tree {
            map.extend(self.competition_members(comp).into_iter().filter_map(|m| {
                if m.get_permissions()
                    .has(CompetitionPermissionsV1::TRACKMANIA_SPECTATE_MATCHES)
                {
                    let account_id = self.user_account_from_id(m.user());
                    return Some((account_id, PermittedPlayer::new(account_id, false, true)));
                }
                None
            }))
        }
        let players: Vec<u32> = match node {
            // The players of a match are frozen with its entrants, only the spectators can still change.
            NodeHandle::MatchV1(match_id) => self.match_players(match_id),
            _ => {
                let cx = LbContext::new(self, node);
                resolve_input_data(&cx, node)
                    .and_then(|input| match_standings(&cx, input))
                    .unwrap_or_else(|error| {
                        log::error!(
                            "The permitted players of {node:?} could not be resolved: {error}"
                        );
                        Vec::new()
                    })
                    .into_iter()
                    // Everyone of a team may play, substitutes too.
                    .flat_map(|p| self.participant_users(p.participant()))
                    .collect()
            }
        };
        // The players override them being spectators.
        map.extend(players.into_iter().map(|user_id| {
            let account_id = self.user_account_from_id(user_id);
            (account_id, PermittedPlayer::new(account_id, false, false))
        }));

        map.into_values().collect()
    }

    fn node_get_parent(&self, node: NodeHandle) -> Result<u32, String> {
        match node {
            NodeHandle::MatchV1(m) => {
                if let Some(ma) = self.match_find(m) {
                    Ok(ma.get_comp_id())
                } else {
                    Err("Match couldnt be found.".into())
                }
            }
            NodeHandle::CompetitionV1(c) => {
                if let Some(co) = self.db_read_only().tab_competition().id().find(c) {
                    let id = co.parent_id;
                    if id != 0 {
                        Ok(id)
                    } else {
                        Err("Compeittion without Parent cannot be part of a connection".into())
                    }
                } else {
                    Err("Competition could not be found".into())
                }
            }
            NodeHandle::ScheduleV1(s) => Ok(self.schedule_find(s)?.parent_id()),
            NodeHandle::ServerV1(s) => Ok(self.server_find(s)?.parent_id()),
            NodeHandle::RegistrationV1(reg) => Ok(self.registration_find(reg)?.get_comp_id()),
            NodeHandle::InputV1(node) => Ok(self.input_find(node)?.get_comp_id()),
            NodeHandle::OutputV1(node) => Ok(self.output_find(node)?.get_comp_id()),
            NodeHandle::MonitoringV1(id) => Ok(self.monitoring_find(id)?.parent_id),
            NodeHandle::LeaderboardV1(node) => Ok(self.leaderboard_find(node)?.get_comp_id()),
        }
    }

    fn node_resolve_input_data(&self, node: NodeHandle) -> Result<Vec<LbEntry>, LbError> {
        resolve_input_data(&LbContext::new(self, node), node)
    }

    fn node_resolve_output_data(&self, node: NodeHandle) -> Result<Vec<LbEntry>, LbError> {
        resolve_output_data(&LbContext::new(self, node), node)
    }

    fn node_input_shape(&self, node: NodeHandle) -> Result<LbShape, LbError> {
        self.connection_origins_of(node)
            .filter(|c| c.passes_data())
            .try_fold(LbShape::default(), |shape, connection| {
                let output = self.node_output_shape(connection.origin())?;
                Ok(shape.combine(self.connection_shape(connection, output)?))
            })
    }

    fn node_output_shape(&self, node: NodeHandle) -> Result<LbShape, LbError> {
        match node {
            NodeHandle::ScheduleV1(_) | NodeHandle::ServerV1(_) => Ok(LbShape::default()),
            NodeHandle::MatchV1(_) => Ok(LbShape::rounds(node)),
            NodeHandle::CompetitionV1(n) => match self.outputs_in_parent(n).next() {
                Some(output) => self.node_input_shape(NodeHandle::OutputV1(output.id)),
                None => Ok(LbShape::default()),
            },
            NodeHandle::OutputV1(_) => self.node_input_shape(node),
            NodeHandle::InputV1(n) => match self.input_find(n) {
                Ok(input) => self.node_input_shape(NodeHandle::CompetitionV1(input.get_comp_id())),
                Err(_) => Ok(LbShape::default()),
            },
            NodeHandle::RegistrationV1(r) => Ok(match self.registration_find(r) {
                Ok(registration) if registration.is_team() => LbShape::team_standings(node),
                _ => LbShape::standings(node),
            }),
            NodeHandle::MonitoringV1(_) => Ok(LbShape {
                maps: true,
                ..LbShape::standings(node)
            }),
            NodeHandle::LeaderboardV1(n) => self.leaderboard_output_shape(n),
        }
    }

    fn node_check_dependents(&self, node: NodeHandle) -> Result<(), LbError> {
        node_check_dependents_inner(self, node, &mut HashSet::new())
    }

    fn node_check_target(&self, node: NodeHandle) -> Result<(), LbError> {
        node_check_target_inner(self, node, &mut HashSet::new())
    }

    fn node_pending_origins(&self, node: NodeHandle) -> Vec<NodeHandle> {
        self.connection_origins_of(node)
            .filter(|c| !c.is_action() && !c.is_resolved())
            .map(|c| c.origin())
            .collect()
    }

    fn node_dependents(&self, node: NodeHandle) -> Vec<NodeHandle> {
        self.connection_targets_of(node)
            .filter(|c| !c.is_action() && c.is_resolved())
            .map(|c| c.target())
            .collect()
    }

    fn node_is_finished(&self, node: NodeHandle) -> bool {
        match node {
            NodeHandle::MatchV1(m) => self
                .match_find(m)
                .is_some_and(|m| m.status() == MatchStatus::Ended),
            NodeHandle::ScheduleV1(s) => self.schedule_find(s).is_ok_and(|s| s.is_finished()),
            NodeHandle::RegistrationV1(r) => self.registration_find(r).is_ok_and(|r| r.has_ended()),
            // Manual leaderboards publish once. Automatic ones follow their inputs.
            NodeHandle::LeaderboardV1(l) => {
                self.leaderboard_manual_finished(l).unwrap_or_else(|| {
                    self.leaderboard_find(l).is_ok_and(|l| l.is_configured())
                        && self.node_pending_origins(node).is_empty()
                })
            }
            NodeHandle::OutputV1(_) => self.node_pending_origins(node).is_empty(),
            NodeHandle::CompetitionV1(c) => self
                .outputs_in_parent(c)
                .next()
                .is_some_and(|output| self.node_is_finished(NodeHandle::OutputV1(output.id))),
            NodeHandle::InputV1(i) => self.input_find(i).is_ok_and(|input| {
                self.node_pending_origins(NodeHandle::CompetitionV1(input.get_comp_id()))
                    .is_empty()
            }),
            NodeHandle::ServerV1(_) => false,
            NodeHandle::MonitoringV1(id) => self.monitoring_find(id).is_ok_and(|m| m.is_finished()),
        }
    }

    fn node_is_template(&self, node: NodeHandle) -> bool {
        match node {
            NodeHandle::MatchV1(m) => {
                let node = self.match_find(m).unwrap();
                node.is_template()
            }
            NodeHandle::CompetitionV1(c) => {
                let node = self.competition_find(c).unwrap();
                node.is_template()
            }
            NodeHandle::ScheduleV1(s) => {
                let node = self.schedule_find(s).unwrap();
                node.is_template()
            }
            NodeHandle::ServerV1(n) => {
                let node = self.server_find(n).unwrap();
                node.is_template()
            }
            NodeHandle::RegistrationV1(reg) => {
                let node = self.registration_find(reg).unwrap();
                node.is_template()
            }
            NodeHandle::InputV1(n) => {
                let node = self.input_find(n).unwrap();
                node.is_template()
            }
            NodeHandle::OutputV1(n) => {
                let node = self.output_find(n).unwrap();
                node.is_template()
            }
            NodeHandle::MonitoringV1(id) => self.monitoring_find(id).is_ok_and(|m| m.is_template),
            NodeHandle::LeaderboardV1(n) => {
                let node = self.leaderboard_find(n).unwrap();
                node.is_template()
            }
        }
    }
}

fn node_check_dependents_inner(
    ctx: &impl spacetimedb::CtxDbRead,
    node: NodeHandle,
    checked: &mut HashSet<NodeHandle>,
) -> Result<(), LbError> {
    let output = ctx.node_output_shape(node)?;
    let connections: Vec<_> = ctx
        .connection_targets_of(node)
        .filter(|c| c.passes_data())
        .collect();
    for connection in connections {
        ctx.connection_shape(connection, output)?;
        node_check_target_inner(ctx, connection.target(), checked)?;
    }
    Ok(())
}

fn node_check_target_inner(
    ctx: &impl spacetimedb::CtxDbRead,
    node: NodeHandle,
    checked: &mut HashSet<NodeHandle>,
) -> Result<(), LbError> {
    // A node reached on several ways only needs to be checked once.
    if !checked.insert(node) {
        return Ok(());
    }
    match node {
        // A leaderboard still getting configured outputs nothing and is checked when it gets configured.
        NodeHandle::LeaderboardV1(n)
            if ctx.leaderboard_find(n).is_ok_and(|l| l.is_configured()) =>
        {
            // Its output shape checks its steps against what it gets now.
            node_check_dependents_inner(ctx, node, checked)
        }
        // These pass on what they get, so everything after them gets it as well.
        NodeHandle::OutputV1(n) => match ctx.output_find(n) {
            Ok(output) => node_check_dependents_inner(
                ctx,
                NodeHandle::CompetitionV1(output.get_comp_id()),
                checked,
            ),
            Err(_) => Ok(()),
        },
        NodeHandle::CompetitionV1(n) => {
            let inputs: Vec<_> = ctx.inputs_in_parent(n).collect();
            for input in inputs {
                node_check_dependents_inner(ctx, NodeHandle::InputV1(input.id), checked)?;
            }
            Ok(())
        }
        // The output of everything else does not depend on what it gets.
        _ => Ok(()),
    }
}

/// Like [`NodeRead::node_resolve_input_data`] during a call which already has a context.
pub(crate) fn resolve_input_data(
    cx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, LbError> {
    node_resolve_input_data_inner(cx, node)
}

/// The entries of every configured data connection into the node on their own, ordered by slot.
/// Inputs with slot 0 have no order, they come after the others.
pub(crate) fn resolve_inputs(
    cx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<Vec<LbEntry>>, LbError> {
    node_resolve_inputs_inner(cx, node)
}

/// Like [`NodeRead::node_resolve_output_data`] during a call which already has a context.
pub(crate) fn resolve_output_data(
    cx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, LbError> {
    node_resolve_output_data_inner(cx, node)
}

fn node_resolve_output_data_inner(
    ctx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, LbError> {
    match node {
        NodeHandle::ScheduleV1(n) => {
            log::warn!("Attempted to read node data output for a schedule node: {n}");
            Ok(Vec::new())
        }
        NodeHandle::ServerV1(n) => {
            log::warn!("Attempted to read node data output for a server node: {n}");
            Ok(Vec::new())
        }
        NodeHandle::MatchV1(n) => Ok(ctx.match_rounds(n)),
        NodeHandle::CompetitionV1(n) => {
            let Some(output) = ctx.outputs_in_parent(n).next() else {
                log::warn!("Requested lb for competition {n} but it has no output node!");
                return Ok(Vec::new());
            };

            node_resolve_input_data_inner(ctx, NodeHandle::OutputV1(output.id))
        }
        NodeHandle::OutputV1(n) => node_resolve_input_data_inner(ctx, NodeHandle::OutputV1(n)),
        NodeHandle::InputV1(n) => {
            let Ok(input) = ctx.input_find(n) else {
                return Ok(Vec::new());
            };
            let comp = input.get_comp_id();

            node_resolve_input_data_inner(ctx, NodeHandle::CompetitionV1(comp))
        }
        NodeHandle::RegistrationV1(n) => Ok(ctx.registration_output(n)),
        NodeHandle::MonitoringV1(id) => Ok(ctx.monitoring_output(id)),
        NodeHandle::LeaderboardV1(n) => leaderboard_evaluate(ctx, n),
    }
}

fn node_resolve_input_data_inner(
    ctx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, LbError> {
    Ok(node_resolve_inputs_inner(ctx, node)?
        .into_iter()
        .flatten()
        .collect())
}

fn node_resolve_inputs_inner(
    ctx: &LbContext,
    node: NodeHandle,
) -> Result<Vec<Vec<LbEntry>>, LbError> {
    let mut depending_connections: Vec<_> = ctx
        .connection_origins_of(node)
        .filter(|c| c.passes_data())
        .collect();
    depending_connections.sort_by_cached_key(|c| {
        let slot = ctx.connection_data_find(c.id).map_or(0, |data| data.slot());
        (slot == 0, slot, c.id)
    });

    depending_connections
        .into_iter()
        .map(|depending_connection| {
            // Preserve slot numbering without running a hidden input's transformation.
            if ctx.public_only && !standings_visible(ctx, depending_connection.origin()) {
                return Ok(Vec::new());
            }
            let lb_entries = node_resolve_output_data_inner(ctx, depending_connection.origin())?;
            connection_resolve_leaderboard(ctx, depending_connection, lb_entries)
        })
        .collect()
}

pub(crate) trait NodeWrite: NodeRead {
    fn node_create(&self, node: NodeHandle, position: Vec2) -> Result<(), String>;
    fn node_delete(&self, node: NodeHandle) -> Result<(), String>;
    fn node_name_edit(&self, node: NodeHandle, name: String) -> Result<(), String>;
}
impl<Db: spacetimedb::CtxDbWrite> NodeWrite for Db {
    fn node_create(&self, node: NodeHandle, position: Vec2) -> Result<(), String> {
        self.node_position_insert(node, position)?;

        Ok(())
    }

    fn node_delete(&self, node: NodeHandle) -> Result<(), String> {
        //TODO also delete the node itself with all component tables and checks for allowed
        /* match node {
            NodeHandle::MatchV1(n) => todo!(),
            NodeHandle::CompetitionV1(n) => todo!(),
            NodeHandle::ScheduleV1(_) => todo!(),
            NodeHandle::ServerV1(_) => todo!(),
            NodeHandle::InputV1(_) => todo!(),
            NodeHandle::OutputV1(_) => todo!(),
            NodeHandle::RegistrationV1(_) => todo!(),
            NodeHandle::LeaderboardV1(_) => todo!(),
        } */

        let dependents = self.node_dependents(node);
        if !dependents.is_empty() {
            return Err(format!(
                "The node cannot be deleted anymore because {dependents:?} already rely on it."
            ));
        }

        // Delete postition table entry.
        self.node_position_delete(node);

        if let NodeHandle::MatchV1(match_id) = node {
            self.match_entrants_delete(match_id);
        }

        if let NodeHandle::MonitoringV1(id) = node {
            self.monitoring_delete(id);
        }
        // Delete all associated connection tables involving the node.
        self.node_connections_delete(node);

        // A deleted node does not wait to be started anymore.
        node_start_failure_clear(self, node);

        Ok(())
    }

    fn node_name_edit(&self, node: NodeHandle, name: String) -> Result<(), String> {
        match node {
            NodeHandle::MatchV1(id) => self.match_name_edit(id, name)?,
            NodeHandle::CompetitionV1(id) => self.competition_name_edit(id, name)?,
            NodeHandle::ServerV1(id) => self.server_name_edit(id, name)?,
            NodeHandle::ScheduleV1(id) => self.schedule_name_edit(id, name)?,
            NodeHandle::RegistrationV1(id) => self.registration_name_edit(id, name)?,
            NodeHandle::InputV1(id) => self.input_name_edit(id, name)?,
            NodeHandle::OutputV1(id) => self.output_name_edit(id, name)?,
            NodeHandle::MonitoringV1(id) => self.monitoring_name_edit(id, name)?,
            NodeHandle::LeaderboardV1(id) => self.leaderboard_name_edit(id, name)?,
        }

        Ok(())
    }
}

#[reducer]
fn node_name_edit(ctx: &ReducerContext, node: NodeHandle, name: String) -> Result<(), String> {
    let parent = ctx.node_get_parent(node)?;
    ctx.auth_builder(parent)
        .permission(CompetitionPermissionsV1::NODE_NAME_EDIT)
        .authorize()?;

    ctx.node_name_edit(node, name)
}

/// Raw inputs, scripts and unrestricted node evaluation require membership.
pub(crate) fn member_of_node<Db: spacetimedb::CtxDbRead + spacetimedb::CtxWithSender>(
    ctx: &Db,
    node: NodeHandle,
) -> Result<(), String> {
    let parent = ctx.node_get_parent(node)?;
    ctx.auth_builder(parent).authorize()?;
    Ok(())
}

/// A configured leaderboard has no running state of its own. Follow data inputs
/// through nested boards and competition bridges, excluding templates and cycles.
pub(crate) fn standings_visible(db: &impl spacetimedb::CtxDbRead, node: NodeHandle) -> bool {
    started(db, node, &mut HashMap::new())
}

fn started(
    db: &impl spacetimedb::CtxDbRead,
    node: NodeHandle,
    seen: &mut HashMap<NodeHandle, bool>,
) -> bool {
    use NodeHandle::*;
    if let Some(value) = seen.get(&node) {
        return *value;
    }
    seen.insert(node, false);
    let Ok(parent) = db.node_get_parent(node) else {
        return false;
    };
    if db.node_is_template(node) || !db.competition_find(parent).is_ok_and(|c| !c.is_template()) {
        return false;
    }
    let has_input = |target, seen: &mut HashMap<NodeHandle, bool>| {
        db.connection_origins_of(target)
            .filter(|c| c.passes_data())
            .any(|c| started(db, c.origin(), seen))
    };
    let value = match node {
        MonitoringV1(id) => db.monitoring_find(id).is_ok_and(|m| m.started()),
        LeaderboardV1(id) => {
            db.leaderboard_find(id).is_ok_and(|l| l.is_configured())
                && (db.leaderboard_manual_finished(id) == Some(true) || has_input(node, seen))
        }
        MatchV1(id) => db.match_find(id).is_some_and(|m| {
            matches!(
                m.status(),
                MatchStatus::Live
                    | MatchStatus::LiveComitted
                    | MatchStatus::Ended
                    | MatchStatus::Recovery
                    | MatchStatus::RecoveryPreparation
            )
        }),
        RegistrationV1(id) => db.registration_find(id).is_ok_and(|r| r.started()),
        OutputV1(_) => has_input(node, seen),
        CompetitionV1(id) => db
            .outputs_in_parent(id)
            .next()
            .is_some_and(|o| started(db, OutputV1(o.id), seen)),
        InputV1(id) => db
            .input_find(id)
            .is_ok_and(|i| has_input(CompetitionV1(i.get_comp_id()), seen)),
        _ => false,
    };
    seen.insert(node, value);
    value
}

fn public_results(db: &impl spacetimedb::CtxDbRead, node: NodeHandle) -> bool {
    matches!(
        node,
        NodeHandle::LeaderboardV1(_) | NodeHandle::MonitoringV1(_)
    ) && standings_visible(db, node)
}

/// Keep internal origins and evaluation errors out of non-member results.
fn standings(cx: &LbContext, node: NodeHandle) -> Result<Vec<LbEntry>, LbError> {
    let rows = resolve_output_data(cx, node)?;
    let mut entries = match_standings(cx, rows)?;
    if cx.public_only {
        for entry in &mut entries {
            entry.set_origin(node);
        }
    }
    Ok(entries)
}

/// A single snapshot preserves pipeline order and repeated entries. The client
/// cache can contain subscriptions to several nodes and kinds simultaneously.
#[derive(SpacetimeType)]
pub(crate) struct NodeLeaderboardV1 {
    node: NodeHandle,
    kind: String,
    pub(crate) entries: Vec<LbEntry>,
    error: Option<String>,
}

#[spacetimedb::view(accessor=node_leaderboard,public)]
pub(crate) fn node_leaderboard(
    ctx: &spacetimedb::ViewContext,
    node_variant: u8,
    node_id: u32,
    kind: String,
) -> Option<NodeLeaderboardV1> {
    if !(1..=9).contains(&node_variant) {
        return None;
    }
    let node = NodeHandle::combine(node_variant, node_id);
    leaderboard_snapshot(ctx, node, kind, None)
}

/// Include the requested time in the result so multiple subscriptions can coexist.
#[derive(SpacetimeType)]
pub(crate) struct TimedLeaderboard {
    at: spacetimedb::Timestamp,
    pub(crate) standings: NodeLeaderboardV1,
}

#[spacetimedb::view(accessor=node_leaderboard_at,public)]
pub(crate) fn node_leaderboard_at(
    ctx: &spacetimedb::ViewContext,
    node_variant: u8,
    node_id: u32,
    at: spacetimedb::Timestamp,
) -> Option<TimedLeaderboard> {
    if !matches!(node_variant, 8 | 9) {
        return None;
    }
    let node = NodeHandle::combine(node_variant, node_id);
    let standings = leaderboard_snapshot(ctx, node, "standings".into(), Some(at))?;
    Some(TimedLeaderboard { at, standings })
}

fn leaderboard_snapshot(
    ctx: &spacetimedb::ViewContext,
    node: NodeHandle,
    kind: String,
    at: Option<spacetimedb::Timestamp>,
) -> Option<NodeLeaderboardV1> {
    let mut cx = LbContext::new(ctx, node);
    cx.public_only = at.is_some() || member_of_node(ctx, node).is_err();
    cx.cutoff = at;
    if cx.public_only && (kind != "standings" || !public_results(ctx, node)) {
        return None;
    }
    let result = match kind.as_str() {
        "input" => resolve_input_data(&cx, node),
        "raw" => resolve_output_data(&cx, node),
        "standings" => standings(&cx, node),
        _ => return None,
    };
    let (entries, error) = match result {
        Ok(rows) => (rows, None),
        Err(_) if cx.public_only => return None,
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    Some(NodeLeaderboardV1 {
        node,
        kind,
        entries,
        error,
    })
}

#[procedure]
pub(crate) fn node_leaderboard_output(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, String> {
    ctx.try_with_tx(|ctx| {
        member_of_node(ctx, node)?;
        let cx = LbContext::new(ctx, node);
        let output = resolve_output_data(&cx, node)?;
        Ok(match_standings(&cx, output)?)
    })
}

/// Restrict live map records before choosing PBs. Frozen inputs keep their published results.
#[procedure]
pub(crate) fn node_leaderboard_output_at(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
    timestamp: spacetimedb::Timestamp,
) -> Result<Vec<LbEntry>, String> {
    ctx.try_with_tx(|tx| {
        member_of_node(tx, node)?;
        let mut cx = LbContext::new(tx, node);
        cx.cutoff = Some(timestamp);
        let rows = resolve_output_data(&cx, node)?;
        Ok(match_standings(&cx, rows)?)
    })
}

#[procedure]
pub(crate) fn node_leaderboard_output_raw(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, String> {
    ctx.try_with_tx(|ctx| {
        member_of_node(ctx, node)?;
        Ok(ctx.node_resolve_output_data(node)?)
    })
}

#[procedure]
pub(crate) fn node_leaderboard_input(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, String> {
    ctx.try_with_tx(|ctx| {
        member_of_node(ctx, node)?;
        Ok(ctx.node_resolve_input_data(node)?)
    })
}

// To test the destination
#[procedure]
pub(crate) fn node_leaderboard_input_finalize(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
) -> Result<Vec<LbEntry>, String> {
    ctx.try_with_tx(|ctx| {
        member_of_node(ctx, node)?;
        let cx = LbContext::new(ctx, node);
        let input = resolve_input_data(&cx, node)?;
        Ok(match_standings(&cx, input)?)
    })
}

// To test the destination
#[procedure]
pub(crate) fn test_node_permitted_players_input(
    ctx: &mut ProcedureContext,
    node: NodeHandle,
) -> Result<Vec<PermittedPlayer>, String> {
    ctx.try_with_tx(|ctx| {
        member_of_node(ctx, node)?;
        Ok(ctx.node_permitted_players_input(node))
    })
}

#[cfg(test)]
mod procedure_tests {
    use spacetimedb::{ProcedureContext, test_utils::TestAuth};

    use super::*;
    use crate::test_world::*;

    type Procedure = fn(&mut ProcedureContext, NodeHandle) -> Result<(), String>;

    /// Every procedure which evaluates a node, without what it returns.
    const PROCEDURES: [(&str, Procedure); 5] = [
        ("output", |ctx, node| {
            node_leaderboard_output(ctx, node).map(drop)
        }),
        ("output raw", |ctx, node| {
            node_leaderboard_output_raw(ctx, node).map(drop)
        }),
        ("input", |ctx, node| {
            node_leaderboard_input(ctx, node).map(drop)
        }),
        ("input finalize", |ctx, node| {
            node_leaderboard_input_finalize(ctx, node).map(drop)
        }),
        ("permitted players", |ctx, node| {
            test_node_permitted_players_input(ctx, node).map(drop)
        }),
    ];

    fn call(
        world: &World,
        auth: TestAuth,
        procedure: Procedure,
        node: NodeHandle,
    ) -> Result<(), String> {
        procedure(&mut world.test.procedure_context(auth), node)
    }

    #[test]
    fn only_members_of_the_competition_evaluate_its_nodes() {
        let world = World::new();
        let node = NodeHandle::MatchV1(world.configured_match("Final"));
        let stranger = player(7);
        world
            .try_as_user(&stranger, |_| Ok(()))
            .expect("the stranger connects");

        let owner = world.test.view_context(World::owner_auth());
        let outsider = world.test.view_context(World::user_auth(&stranger));
        let (variant, id) = node.split();
        for kind in ["input", "raw", "standings"] {
            let result = node_leaderboard(&owner, variant, id, kind.into()).unwrap();
            assert_eq!(result.node, node);
            assert_eq!(result.kind, kind);
            assert!(result.error.is_none());
            assert!(node_leaderboard(&outsider, variant, id, kind.into()).is_none());
        }
        assert!(node_leaderboard(&owner, 0, id, "raw".into()).is_none());
        assert!(node_leaderboard(&owner, variant, id, "unknown".into()).is_none());

        for (name, procedure) in PROCEDURES {
            assert_eq!(
                call(&world, World::owner_auth(), procedure, node),
                Ok(()),
                "the owner evaluates the {name}"
            );
            assert_eq!(
                call(&world, World::user_auth(&stranger), procedure, node),
                Err("You are not a member of this competition.".into()),
                "a stranger does not get the {name}"
            );
        }
    }

    #[test]
    fn monitoring_views_follow_improved_records_without_replaying_history() {
        use crate::record::{MapRecordV1, MapRecordWrite};
        let world = World::new();
        let id = crate::monitoring::tests::setup(&world, 100, 60);
        let (variant, _) = NodeHandle::MonitoringV1(id).split();
        let read = |kind: &str| {
            let view = world.test.view_context(World::owner_auth());
            let row = node_leaderboard(&view, variant, id, kind.into()).unwrap();
            assert!(row.error.is_none());
            row.entries
        };
        let first = read("raw")[0];
        assert_eq!(first.time, 53145);
        world.as_owner(|ctx| {
            ctx.map_record_insert(MapRecordV1 {
                map_id: first.map_id,
                user_id: first.user_id,
                time: 51000,
                timestamp: first.timestamp.unwrap() + std::time::Duration::from_secs(1),
            });
            Ok(())
        });
        for kind in ["raw", "standings"] {
            let entries = read(kind);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].time, 51000);
        }
    }

    #[test]
    fn a_node_which_does_not_exist_is_an_error_and_no_panic() {
        let world = World::new();
        for (name, procedure) in PROCEDURES {
            assert!(
                call(
                    &world,
                    World::owner_auth(),
                    procedure,
                    NodeHandle::MatchV1(99)
                )
                .is_err_and(|e| !e.is_empty()),
                "{name}"
            );
        }
    }
}
