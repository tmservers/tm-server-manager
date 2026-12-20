use std::collections::HashMap;

use spacetimedb::{ReducerContext, Table};

use crate::leaderboard::completion::{LeaderboardCompletionRead, LeaderboardCompletionWrite};
use crate::{
    authorization::Authorization,
    competition::{
        CompetitionPermissionsV1,
        connection::{ConnectionRead, ConnectionWrite, action::ConnectionActionWrite},
        node::{CompetitionNodePosition, NodeHandle, NodePositionRead, NodeWrite, Vec2},
        tab_competition,
    },
    input::{InputRead, InputWrite},
    leaderboard::{LeadearboardRead, LeaderboardWrite},
    monitoring::{MonitoringRead, MonitoringWrite},
    output::{OutputRead, OutputWrite},
    raw_server::config::{RawServerContigRead, RawServerContigWrite},
    registration::{RegistrationRead, RegistrationWrite},
    schedule::{ScheduleRead, ScheduleWrite},
    tm_match::{MatchRead, MatchWrite},
    tm_server::{ServerRead, ServerWrite},
};

pub(super) fn competition_template_instantiate(
    ctx: &ReducerContext,
    target_id: u32,
    template_id: u32,
    name: String,
) -> Result<(), String> {
    // If parent is valid it is guaranteed that it has a valid project associated with it.
    let Some(competition_template) = ctx.db.tab_competition().id().find(template_id) else {
        return Err("Invalid parent_id".into());
    };

    if !competition_template.is_template() {
        return Err("Cannot instantiate a template from a non template competition.".into());
    }

    // If parent is valid it is guaranteed that it has a valid project associated with it.
    let Some(target_competition) = ctx.db.tab_competition().id().find(target_id) else {
        return Err("Invalid parent_id".into());
    };

    let stay_template = target_competition.is_template();
    /* if target_competition.is_template() {
        return Err("Cannot do that");
    } */

    //TODO this would make sense in another variation
    /* if ctx
        .db
        .tab_competition()
        .id()
        .find(competition_template.parent_id)
        .unwrap()
        .is_template()
    {
        return Err("Cannot instantiate a non root competition as a template. This restriction might get lifted in the future".into());
    } */

    //TODO evaluate if other permission would be better.
    ctx.auth_builder(competition_template.id)
        .permission(CompetitionPermissionsV1::COMPETITION_CREATE)
        .authorize()?;

    // Collect all node types which are inside the template.
    let connections = ctx.connections_in_competition(competition_template.id);

    let matches = ctx
        .matches_in_competition(competition_template.id)
        .filter(|row| !row.is_template());
    let competitions = ctx
        .db
        .tab_competition()
        .parent_id()
        .filter(competition_template.id)
        .filter(|row| !row.is_template());
    let registrations = ctx
        .registrations_with_competition(competition_template.id)
        .filter(|row| !row.is_template());
    let schedules = ctx
        .schedules_with_competition(competition_template.id)
        .filter(|row| !row.is_template());
    let servers = ctx
        .servers_with_competition(competition_template.id)
        .filter(|row| !row.is_template());
    let leaderboards = ctx
        .leaderboards_with_competition(competition_template.id)
        .filter(|row| !row.is_template());

    let inputs = ctx.inputs_in_parent(competition_template.id);

    // This is always maximnum 1 but keeping the pattern consistent
    let outputs = ctx.outputs_in_parent(competition_template.id);

    let positions: Vec<CompetitionNodePosition> =
        ctx.node_positions(competition_template.id).collect();

    // Instanatiate the top level node.
    let mut new_comp = competition_template.instantiate(target_id, stay_template);
    new_comp.name = name;
    let new_comp = ctx.db.tab_competition().try_insert(new_comp)?;

    let configs = ctx.raw_server_config_shared_competition(template_id);

    let mut config_map = HashMap::new();
    for old_config in configs {
        let old_id = old_config.id;
        old_config.config().check_instantiable().map_err(|error| {
            format!(
                "The config {} of the template cannot be used anymore: {error}",
                old_config.name()
            )
        })?;
        let new_config =
            ctx.raw_server_config_create(old_config.config(), new_comp.id, old_config.name())?;
        config_map.insert(old_id, new_config);
    }

    let mut match_map = HashMap::new();
    for mut old_match in matches {
        let old_id = old_match.id;

        //TODO: AUdit the config rewriting for edge cases
        if let Some(new_config) = config_map.get(&old_match.config()) {
            old_match.set_config(new_config.id);
        }
        if let Some(new_pre_config) = config_map.get(&old_match.pre_config()) {
            old_match.set_pre_config(new_pre_config.id);
        }

        let new_match = ctx.match_create(
            old_match.get_name().to_string(),
            new_comp.id,
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::MatchV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
            Some(old_match),
            false,
        )?;

        match_map.insert(old_id, new_match);
    }

    let mut competition_map = HashMap::new();
    for old_competition in competitions {
        let old_id = old_competition.id;
        let old_name = old_competition.name.clone();
        let new_competition = old_competition.instantiate(new_comp.id, stay_template);
        let new_competition = ctx.db.tab_competition().try_insert(new_competition)?;
        competition_template_instantiate(ctx, new_competition.id, old_id, old_name)?;
        ctx.node_create(
            NodeHandle::CompetitionV1(new_competition.id),
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::CompetitionV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
        )?;
        competition_map.insert(old_id, new_competition);
    }

    let mut registration_map = HashMap::new();
    for old_registration in registrations {
        let old_id = old_registration.id;
        let new_registration = ctx.registration_create(
            old_registration.name().to_string(),
            new_comp.id,
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::RegistrationV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
            Some(old_registration),
            false,
        )?;

        registration_map.insert(old_id, new_registration);
    }

    let mut schedule_map = HashMap::new();
    for old_schedule in schedules {
        let old_id = old_schedule.id;
        let new_schedule = ctx.schedule_create(
            old_schedule.name().to_string(),
            new_comp.id,
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::ScheduleV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
            Some(old_schedule),
            false,
        )?;

        schedule_map.insert(old_id, new_schedule);
    }

    let mut server_map = HashMap::new();
    for old_server in servers {
        let old_id = old_server.id;
        let new_server = ctx.server_create(
            old_server.name().to_string(),
            new_comp.id,
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::ServerV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
            Some(old_server),
            false,
        )?;
        server_map.insert(old_id, new_server);
    }

    let mut monitors = HashMap::new();
    for old in ctx
        .monitorings_with_competition(template_id)
        .filter(|m| !m.is_template)
    {
        let handle = NodeHandle::MonitoringV1(old.id);
        let pos = positions
            .iter()
            .find(|p| p.node == handle)
            .map_or(Vec2::ZERO, |p| p.position);
        monitors.insert(old.id, ctx.monitoring_instantiate(old, new_comp.id, pos)?);
    }
    let mut leadearboard_map = HashMap::new();
    for old_leaderboard in leaderboards {
        let old_id = old_leaderboard.id;
        let new_leaderboard = ctx.leaderboard_create(
            old_leaderboard.name().to_string(),
            new_comp.id,
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::LeaderboardV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
            Some(old_leaderboard),
            false,
        )?;
        if ctx.leaderboard_manual_finished(old_id).is_some() {
            ctx.leaderboard_set_manual(new_leaderboard.id, new_comp.id);
        }
        leadearboard_map.insert(old_id, new_leaderboard);
    }

    let mut input_map = HashMap::new();
    for old_input in inputs {
        let old_id = old_input.id;
        let new_input = old_input.instantiate(new_comp.id, stay_template);
        let new_input = ctx.input_insert(new_input)?;
        ctx.node_create(
            NodeHandle::InputV1(new_input.id),
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::InputV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
        )?;
        input_map.insert(old_id, new_input);
    }

    let mut output_map = HashMap::new();
    for old_output in outputs {
        let old_id = old_output.id;
        let new_output = old_output.instantiate(new_comp.id, stay_template);
        ctx.node_create(
            NodeHandle::OutputV1(new_output.id),
            if let Some(val) = positions
                .iter()
                .find(|n| n.node == NodeHandle::OutputV1(old_id))
            {
                val.position
            } else {
                Vec2::ZERO
            },
        )?;
        let new_output = ctx.output_insert(new_output)?;
        output_map.insert(old_id, new_output);
    }

    // Rewire all connections with the corresponding maps.
    for old_connection in connections {
        let old_origin = old_connection.origin();
        let new_origin = match old_origin {
            NodeHandle::CompetitionV1(i) => {
                if let Some(comp) = competition_map.get(&i) {
                    comp.id
                } else {
                    // The Connections origin is the currently new competition.
                    new_comp.id
                }
            }
            NodeHandle::MatchV1(m) => match_map.get(&m).unwrap().id,
            NodeHandle::ServerV1(n) => server_map.get(&n).unwrap().id,
            NodeHandle::ScheduleV1(i) => schedule_map.get(&i).unwrap().id,
            NodeHandle::RegistrationV1(i) => registration_map.get(&i).unwrap().id,
            NodeHandle::InputV1(n) => input_map.get(&n).unwrap().id,
            NodeHandle::OutputV1(n) => output_map.get(&n).unwrap().id,
            NodeHandle::MonitoringV1(n) => monitors[&n],
            NodeHandle::LeaderboardV1(n) => leadearboard_map.get(&n).unwrap().id,
        };

        let old_target = old_connection.target();
        let new_target = match old_target {
            NodeHandle::MatchV1(m) => match_map.get(&m).unwrap().id,
            NodeHandle::CompetitionV1(i) => competition_map.get(&i).unwrap().id,
            NodeHandle::ServerV1(n) => server_map.get(&n).unwrap().id,
            NodeHandle::ScheduleV1(i) => schedule_map.get(&i).unwrap().id,
            NodeHandle::RegistrationV1(i) => registration_map.get(&i).unwrap().id,
            NodeHandle::InputV1(n) => input_map.get(&n).unwrap().id,
            NodeHandle::OutputV1(n) => output_map.get(&n).unwrap().id,
            NodeHandle::MonitoringV1(n) => monitors[&n],
            NodeHandle::LeaderboardV1(n) => leadearboard_map.get(&n).unwrap().id,
        };

        let mut new_connection = old_connection.instantiate(new_comp.id);
        new_connection.update_origin(new_origin);
        new_connection.update_target(new_target);
        let new_connection = ctx.connection_insert(new_connection)?;

        if old_connection.is_data() {
            ctx.connection_data_instantiate(&old_connection, &new_connection)?;
        }
        if old_connection.is_action() {
            ctx.connection_action_insert_finish(
                new_comp.id,
                new_connection.id,
                new_connection.target(),
            )?;
        }
    }

    Ok(())
}
