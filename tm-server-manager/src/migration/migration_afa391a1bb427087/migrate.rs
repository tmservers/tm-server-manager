// The migration from the database schema with hash
// afa391a1bb427087b7f3e30ef50c9cd9bf8b67183af5324ee2b6c315cb0c49d9.
//
// This is the schema of release 97eb50c.
// `spacetime migrate generate` wrote this file once, and won't overwrite it.
// The tables it reads from are declared in `mod dropped` of the parent module,
// which is generated anew whenever the migration is.

use spacetimedb::{MigrationContext, Table};

use super::{Dropped, dropped};
use crate::{
    competition::connection::data::{ConnectionDataV2, connection_data_insert_migrated},
    leaderboard::{LeaderboardStatus, LeaderboardV3, leaderboard_insert_migrated},
    pipeline::{
        LbParams, LbSettingsV3,
        steps::{
            filter::{LbFilterFallback, LbFilterIdent, LbFilterSettingsV2},
            merge::{LbMergeAction, LbMergeSettingsV2},
            remap::{LbManipulationKind, LbRemapSettings},
            select::{LbSelectFirstOffsetN, LbSelectPlaces, LbSelectSettings},
        },
    },
};

#[cfg(test)]
mod tests;

/// Copies the rows the new schema should keep out of the tables in [`super::dropped`].
///
/// Anything not copied is lost once this returns.
pub(super) fn migrate(ctx: &MigrationContext<Dropped>) -> Result<(), String> {
    for row in ctx.dropped.tab_leaderboard_v2().iter() {
        leaderboard_insert_migrated(&ctx.db, row.into())?;
    }
    for row in ctx.dropped.tab_connection_data().iter() {
        connection_data_insert_migrated(&ctx.db, row.try_into()?)?;
    }
    // The rows of `env` are discarded, nothing read them. The environment of the module replaces it.

    Ok(())
}

impl From<dropped::LeaderboardV2> for LeaderboardV3 {
    fn from(leaderboard: dropped::LeaderboardV2) -> Self {
        LeaderboardV3 {
            name: leaderboard.name,
            settings: leaderboard
                .settings
                .into_iter()
                .flat_map(upgrade_step)
                .collect(),
            id: leaderboard.id,
            parent_id: leaderboard.parent_id,
            template: leaderboard.template,
            status: match leaderboard.status {
                dropped::LeaderboardStatus::Configuring => LeaderboardStatus::Configuring,
                dropped::LeaderboardStatus::Configured => LeaderboardStatus::Configured,
            },
        }
    }
}

fn upgrade_step(step: dropped::LbSettingsV2) -> Vec<LbSettingsV3> {
    match step {
        dropped::LbSettingsV2::Merge(settings) => vec![LbSettingsV3::Merge(settings.into())],
        dropped::LbSettingsV2::Filter(settings) => upgrade_filter(settings),
        dropped::LbSettingsV2::Remap(settings) => vec![LbSettingsV3::Remap(settings.into())],
        dropped::LbSettingsV2::Finalize => vec![LbSettingsV3::Match],
    }
}

/// Filtering matches was filtering the standings of the matches.
fn upgrade_filter(settings: dropped::LbFilterSettings) -> Vec<LbSettingsV3> {
    let filter = LbSettingsV3::Filter(LbFilterSettingsV2 {
        scope: Vec::new(),
        param: settings.param.into(),
        filter: match settings.filter {
            dropped::LbFilterIdent::Best(n) => LbFilterIdent::Best(n),
        },
        // What these leaderboards show must not change.
        fallback: match settings.fallback {
            dropped::LbFilterFallback::Worst => LbFilterFallback::WorstV1,
        },
    });
    match settings.kind {
        dropped::LbFilterKind::Rounds => vec![filter],
        dropped::LbFilterKind::Matches => vec![LbSettingsV3::Match, filter],
    }
}

impl From<dropped::LbMergeSettings> for LbMergeSettingsV2 {
    fn from(settings: dropped::LbMergeSettings) -> Self {
        LbMergeSettingsV2 {
            action: match settings.action {
                dropped::LbMergeAction::Average => LbMergeAction::Average,
                dropped::LbMergeAction::Summate => LbMergeAction::Summate,
            },
            param: settings.param.into(),
        }
    }
}

impl From<dropped::LbRemapSettings> for LbRemapSettings {
    fn from(settings: dropped::LbRemapSettings) -> Self {
        LbRemapSettings {
            origin: settings.origin.into(),
            target: settings.target.into(),
            manipulation: match settings.manipulation {
                dropped::LbManipulationKind::Add => LbManipulationKind::Add,
                dropped::LbManipulationKind::Multiply => LbManipulationKind::Multiply,
                dropped::LbManipulationKind::SubtractLhs => LbManipulationKind::SubtractLhs,
                dropped::LbManipulationKind::SubtractRhs => LbManipulationKind::SubtractRhs,
                dropped::LbManipulationKind::DivideLhs => LbManipulationKind::DivideLhs,
                dropped::LbManipulationKind::DivideRhs => LbManipulationKind::DivideRhs,
            },
            manipulation_value: settings.manipulation_value,
        }
    }
}

impl From<dropped::LbParams> for LbParams {
    fn from(param: dropped::LbParams) -> Self {
        match param {
            dropped::LbParams::Score => LbParams::Score,
            dropped::LbParams::Time => LbParams::Time,
            dropped::LbParams::Position => LbParams::Position,
        }
    }
}

impl TryFrom<dropped::ConnectionData> for ConnectionDataV2 {
    type Error = String;

    fn try_from(data: dropped::ConnectionData) -> Result<Self, Self::Error> {
        // Every option except `All` took the match standings before selecting from them.
        let places = match data.options {
            dropped::ConnectionDataOption::All => None,
            dropped::ConnectionDataOption::FirstN(n) => Some(LbSelectPlaces::FirstN(n.into())),
            // Selecting the last places got removed, so the publish has to stop instead of guessing.
            dropped::ConnectionDataOption::LastN(_) => {
                return Err(format!(
                    "Connection {} selects the last places, which cannot be migrated.",
                    data.connection_id
                ));
            }
            dropped::ConnectionDataOption::Custom(places) => Some(LbSelectPlaces::Custom(
                places.into_iter().map(u16::from).collect(),
            )),
            dropped::ConnectionDataOption::FirstOffsetN(opt) => {
                Some(LbSelectPlaces::FirstOffsetN(LbSelectFirstOffsetN {
                    offset: opt.offset.into(),
                    take: opt.take.into(),
                }))
            }
        };
        let settings = match places {
            Some(places) => vec![
                LbSettingsV3::Match,
                LbSettingsV3::Select(LbSelectSettings {
                    scope: Vec::new(),
                    places,
                }),
            ],
            None => Vec::new(),
        };

        Ok(ConnectionDataV2 {
            competition_id: data.competition_id,
            connection_id: data.connection_id,
            settings,
            slot: 0,
        })
    }
}
