// The migration from the database schema with hash
// afa391a1bb427087b7f3e30ef50c9cd9bf8b67183af5324ee2b6c315cb0c49d9.
//
// This is the schema of release 97eb50c.
// `spacetime migrate generate` wrote this file once, and won't overwrite it.
// The tables it reads from are declared in `mod dropped` of the parent module,
// which is generated anew whenever the migration is.

use spacetimedb::MigrationContext;

use super::Dropped;
use crate::{
    competition::connection::data::connection_data_copy_to_v2, leaderboard::leaderboards_copy_to_v3,
};

/// Fills the new tables from the ones they supersede, which are kept with all their rows.
/// Only the empty `env` table is dropped.
pub(super) fn migrate(ctx: &MigrationContext<Dropped>) -> Result<(), String> {
    if ctx.dropped.env().count() != 0 {
        return Err("the `env` table is not empty, dropping it would lose its rows".into());
    }
    leaderboards_copy_to_v3(&ctx.db)?;
    connection_data_copy_to_v2(&ctx.db)
}
