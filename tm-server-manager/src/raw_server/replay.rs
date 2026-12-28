use spacetimedb::{ProcedureContext, procedure};

use crate::{
    raw_server::{occupation::TabRawServerOccupationRead, tab_raw_server_identity},
    tm_match::replay::MatchReplayWrite,
};

#[procedure]
pub fn post_round_replay(
    ctx: &mut ProcedureContext,
    ending_round_timestamp: u32,
    replay: Vec<u8>,
) -> Result<(), String> {
    let sender = ctx.sender();

    log::info!("Posted replay {sender}");

    ctx.try_with_tx(|ctx| {
        let server = match ctx.db.tab_raw_server_identity().identity().find(sender) {
            Some(server) => server,
            None => return Err("Identity not associated with a server account.".to_string()),
        };

        let Some(occupation) = ctx.raw_server_occupation(server.server_id) else {
            return Err("Server is not occupied.".into());
        };

        if occupation.is_match()
            && let Err(err) = ctx.insert_match_round_replay(
                occupation.id(),
                ending_round_timestamp,
                replay.clone(),
            )
        {
            log::error!(
                "Could not save round replay for round time {ending_round_timestamp} Reson: {err}"
            );
            return Err(err);
        };

        Ok(())
    })?;

    Ok(())
}

/* let object_id = ctx.new_uuid_v7().map_err(|e| e.to_string())?;

//TODO idk how to authenticate with this.
let request = Request::builder()
    .method("PUT")
    .uri(format!(
        "https://s3.eu-central-003.backblazeb2.com/tmservers/{}",
        object_id
    ))
    .body(replay)
    .map_err(|e| e.to_string())?;
let result = ctx.http.send(request).map_err(|e| e.to_string())?;

if result.status().is_success() {
    ctx.try_with_tx::<(), String>(|ctx| {
        ctx.db
            .tab_match_round_replay()
            .try_insert(MatchRoundReplay::new(todo!(), todo!(), todo!(), object_id))?;
        Ok(())
    })?;
} else {
    log::error!("Replay could no be posted.")
} */
