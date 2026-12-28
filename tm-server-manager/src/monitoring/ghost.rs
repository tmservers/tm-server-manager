//! Keeps the ghost of every record a scan saw in the top three of a map.
//! Nadeo only serves the ghost of a player's current personal best, so a ghost is
//! fetched soon after its record appears and never deleted. The files live in a bucket
//! named after the record, the module only stores what happened to each of them.
use super::*;
use crate::{
    env::EnvAccess,
    nadeo::{CompetitionNadeoCredentialsV1, Entry, Failure, NadeoAccountWrite, PlayerRecord},
    user::UserRead,
};
use scan::MapScanWrite;
use spacetimedb::{AnonymousViewContext, http::Request};
use std::time::Duration;

mod storage;
use storage::Bucket;

#[cfg(test)]
mod tests;

const TOP: usize = 3;
const MAX_ATTEMPTS: u32 = 8;
/// Longer than all requests of a job can take with their timeouts.
const LEASE: Duration = Duration::from_secs(240);

#[derive(Clone, Debug, PartialEq, Eq, SpacetimeType)]
pub(crate) struct ArchivedGhost {
    size: u32,
    fetched_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, SpacetimeType)]
pub(crate) enum GhostState {
    Queued,
    Archived(ArchivedGhost),
    /// The player improved before the download, Nadeo no longer has this ghost.
    Superseded,
    /// The author of the map hides its fastest records.
    Secret,
    Failed(String),
}

/// One row per record that was seen in the top three.
#[derive(Clone)]
#[table(accessor=tab_map_ghost,vis_private)]
struct MapGhostV1 {
    /// Made from the record by [`record_id`], also the name of the file.
    #[primary_key]
    id: Uuid,
    #[index(hash)]
    map_id: u32,
    user_id: u32,
    time: u32,
    state: GhostState,
}

/// Only the queued ghosts, so looking for work never reads the archive.
#[derive(Clone)]
#[table(accessor=tab_ghost_job,vis_private)]
struct GhostJobV1 {
    #[primary_key]
    ghost_id: Uuid,
    #[index(btree)]
    due: Timestamp,
    attempts: u32,
    /// Why the last attempt failed.
    #[default(None::<String>)]
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, SpacetimeType)]
enum GhostMode {
    TimeAttack,
    TimeAttackClone,
    /// Stunt and Platform maps rank by something other than time.
    Unsupported,
}

/// Record lookups need the ID Nadeo gave the map, everything else uses its UID.
#[derive(Clone)]
#[table(accessor=tab_map_nadeo,vis_private)]
struct MapNadeoV1 {
    #[primary_key]
    map_id: u32,
    nadeo_id: Uuid,
    mode: GhostMode,
}

/// A UUIDv7 of the achievement time, with the map and the player in place of the random bits.
/// The same record always has the same ID. Nadeo dates records in whole seconds, the UUID holds milliseconds.
fn record_id(map_id: u32, user_id: u32, at: Timestamp) -> Uuid {
    let ms = (at.to_micros_since_unix_epoch() / 1000) as u128;
    let key = (u128::from(map_id) << 32) | u128::from(user_id);
    Uuid::from_u128(
        (ms << 80) | (0x7 << 76) | ((key >> 62) << 64) | (0b10 << 62) | (key & ((1 << 62) - 1)),
    )
}

fn record_date(id: Uuid) -> Timestamp {
    Timestamp::from_micros_since_unix_epoch((id.as_u128() >> 80) as i64 * 1000)
}

/// Clients build the same path to download a ghost.
fn object_key(id: Uuid) -> String {
    format!("ghosts/{id}.Ghost.Gbx")
}

/// An archived ghost is the file `ghosts/<id>.Ghost.Gbx` in the bucket.
#[derive(SpacetimeType)]
struct MapGhost {
    id: Uuid,
    map_id: u32,
    user_id: u32,
    time: u32,
    /// Achievement time reported by Nadeo, as in the records.
    timestamp: Timestamp,
    state: GhostState,
}

#[view(accessor=map_ghosts,public)]
fn map_ghosts(ctx: &AnonymousViewContext, map_id: u32) -> Vec<MapGhost> {
    ctx.db
        .tab_map_ghost()
        .map_id()
        .filter(map_id)
        .map(|g| MapGhost {
            id: g.id,
            map_id: g.map_id,
            user_id: g.user_id,
            time: g.time,
            timestamp: record_date(g.id),
            state: g.state,
        })
        .collect()
}

pub(super) fn has_jobs(db: &impl CtxDbRead) -> bool {
    db.db_read_only().tab_ghost_job().count() != 0
}

fn enqueue(ctx: &ReducerContext, ghost_id: Uuid) {
    ctx.db.tab_ghost_job().insert(GhostJobV1 {
        ghost_id,
        due: ctx.timestamp,
        attempts: 0,
        error: None,
    });
}

/// Queues the ghosts of the first page of a map which are not known yet.
pub(super) fn detect(ctx: &ReducerContext, map_id: u32, page: &[Entry]) -> Result<(), String> {
    let unsupported = |m: MapNadeoV1| m.mode == GhostMode::Unsupported;
    if Bucket::configured(ctx).is_none()
        || ctx
            .db
            .tab_map_nadeo()
            .map_id()
            .find(map_id)
            .is_some_and(unsupported)
    {
        return Ok(());
    }
    for entry in page.iter().take(TOP) {
        let user_id = ctx.user_id_or_insert(entry.player)?;
        let id = record_id(map_id, user_id, entry.timestamp);
        let ghosts = ctx.db.tab_map_ghost();
        if ghosts.id().find(id).is_none() {
            ghosts.insert(MapGhostV1 {
                id,
                map_id,
                user_id,
                time: entry.time,
                state: GhostState::Queued,
            });
            enqueue(ctx, id);
        }
    }
    Ok(())
}

/// Gives the failed ghosts of a map another round of attempts.
pub(super) fn retry_failed(ctx: &ReducerContext, map_id: u32) {
    let ghosts = ctx.db.tab_map_ghost();
    let failed: Vec<_> = ghosts
        .map_id()
        .filter(map_id)
        .filter(|g| matches!(g.state, GhostState::Failed(_)))
        .collect();
    for mut ghost in failed {
        ghost.state = GhostState::Queued;
        enqueue(ctx, ghost.id);
        ghosts.id().update(ghost);
    }
}

#[derive(Clone)]
pub(super) struct GhostClaim {
    job: GhostJobV1,
    ghost: MapGhostV1,
    account: CompetitionNadeoCredentialsV1,
    bucket: Bucket,
    uid: String,
    player: Uuid,
    map: Option<MapNadeoV1>,
    file_name: String,
    now: Timestamp,
    /// What the transfer is doing, to tell where it failed.
    step: &'static str,
}

/// Trackmania writes styles as `$` and one character or a color of three hex digits.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('$') => out.push('$'),
            Some(c) if c.is_ascii_hexdigit() => {
                for _ in 0..2 {
                    chars.next_if(char::is_ascii_hexdigit);
                }
            }
            _ => {}
        }
    }
    // Characters Windows refuses in file names.
    out.retain(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(c));
    out.trim().to_owned()
}

fn file_name(map: &str, player: &str, time: u32) -> String {
    let (minutes, seconds, ms) = (time / 60_000, time / 1000 % 60, time % 1000);
    format!(
        "{} - {} - {minutes}'{seconds:02}''{ms:03}.Ghost.Gbx",
        plain(map),
        plain(player)
    )
}

/// Header values are ASCII, so the name is percent encoded.
fn disposition(file_name: &str) -> String {
    let encoded: String = file_name
        .bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-._~".contains(&b) => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect();
    format!("attachment; filename*=UTF-8''{encoded}")
}

/// Leases the next due job, with an account of any competition that has the map as a target.
/// Finished monitors count too, their last ghosts are often still queued.
pub(super) fn claim(ctx: &ReducerContext) -> Option<GhostClaim> {
    let now = ctx.timestamp;
    let jobs = ctx.db.tab_ghost_job();
    let due: Vec<_> = jobs.due().filter(..=now).collect();
    if due.is_empty() {
        return None;
    }
    let bucket = Bucket::configured(ctx)?;
    for mut job in due {
        let Some(ghost) = ctx.db.tab_map_ghost().id().find(job.ghost_id) else {
            jobs.ghost_id().delete(job.ghost_id);
            continue;
        };
        let mut accounts: Vec<_> = ctx
            .db
            .tab_monitoring_target()
            .map_id()
            .filter(ghost.map_id)
            .filter_map(|t| ctx.nadeo_account(ctx.monitoring_find(t.monitoring_id).ok()?.parent_id))
            .collect();
        job.attempts += 1;
        let Some(map) = ctx.tm_map_find(ghost.map_id) else {
            fail(ctx, job, ghost, "Unknown map", 0);
            continue;
        };
        if accounts.is_empty() {
            fail(ctx, job, ghost, "No Nadeo account monitors this map", 0);
            continue;
        }
        accounts.retain(|a| a.retry_at <= now);
        let Some(mut account) = accounts.into_iter().min_by_key(|a| a.retry_at) else {
            continue;
        };
        let credentials = ctx.nadeo_credentials(account.competition_id)?;
        account.retry_at = now + Duration::from_secs(2);
        ctx.nadeo_account_update(account);
        job.due = now + LEASE;
        let player = ctx.user_account_from_id(ghost.user_id);
        let name = ctx.user_name(ghost.user_id);
        let name = if name.trim().is_empty() {
            player.to_string()
        } else {
            name
        };
        return Some(GhostClaim {
            job: jobs.ghost_id().update(job),
            account: credentials,
            bucket,
            uid: map.uid,
            player,
            map: ctx.db.tab_map_nadeo().map_id().find(ghost.map_id),
            file_name: file_name(&map.name, &name, ghost.time),
            ghost,
            now,
            step: "",
        });
    }
    None
}

/// Retries later, or gives up after the last attempt.
fn fail(ctx: &ReducerContext, mut job: GhostJobV1, mut ghost: MapGhostV1, error: &str, min: u64) {
    if job.attempts >= MAX_ATTEMPTS {
        log::warn!("Giving up on ghost {}: {error}", ghost.id);
        ghost.state = GhostState::Failed(error.into());
        ctx.db.tab_ghost_job().ghost_id().delete(job.ghost_id);
        ctx.db.tab_map_ghost().id().update(ghost);
        ctx.map_scan_tick_sync();
    } else {
        log::warn!("Attempt {} of ghost {}: {error}", job.attempts, ghost.id);
        job.error = Some(error.into());
        let delay = (30u64 << job.attempts).max(min);
        job.due = ctx.timestamp + Duration::from_secs(delay);
        ctx.db.tab_ghost_job().ghost_id().update(job);
    }
}

/// Fetches the ghost and stores it. Runs its requests back to back, so the player
/// has next to no time to replace the ghost between the lookup and the download.
pub(super) fn transfer(
    ctx: &mut ProcedureContext,
    claim: &mut GhostClaim,
) -> Result<GhostState, Failure> {
    let map = match &claim.map {
        Some(map) => map.clone(),
        None => {
            claim.step = "Map lookup";
            let info = claim.account.metadata(ctx, &claim.uid)?;
            let map = MapNadeoV1 {
                map_id: claim.ghost.map_id,
                nadeo_id: Uuid::parse_str(&info.map_id)
                    .map_err(|_| Failure::Other("Invalid Nadeo map ID".into()))?,
                mode: match (info.map_type.to_ascii_lowercase().as_str(), info.has_clones) {
                    (r"trackmania\tm_race", false) => GhostMode::TimeAttack,
                    (r"trackmania\tm_race", true) => GhostMode::TimeAttackClone,
                    _ => GhostMode::Unsupported,
                },
            };
            ctx.with_tx(|tx| {
                let maps = tx.db.tab_map_nadeo();
                if maps.map_id().find(map.map_id).is_none() {
                    maps.insert(map.clone());
                }
            });
            map
        }
    };
    let mode = match map.mode {
        GhostMode::TimeAttack => "TimeAttack",
        GhostMode::TimeAttackClone => "TimeAttackClone",
        GhostMode::Unsupported => {
            return Ok(GhostState::Failed("Only race maps are archived".into()));
        }
    };
    claim.step = "Record lookup";
    let PlayerRecord { time, url } =
        claim
            .account
            .player_record(ctx, map.nadeo_id, claim.player, mode)?;
    if time == u32::MAX {
        return Ok(GhostState::Secret);
    }
    if time < claim.ghost.time {
        return Ok(GhostState::Superseded);
    }
    if time > claim.ghost.time {
        return Err(Failure::Other("Nadeo reports a slower record".into()));
    }
    claim.step = "Download";
    let bytes = download(ctx, &url)?;
    let size = bytes.len() as u32;
    claim.step = "Upload";
    claim.bucket.put(
        ctx,
        claim.now,
        &object_key(claim.ghost.id),
        &disposition(&claim.file_name),
        bytes,
    )?;
    Ok(GhostState::Archived(ArchivedGhost {
        size,
        fetched_at: claim.now,
    }))
}

/// Sends no token. Nadeo answers 403 to rate limits as well, which says nothing about the account.
fn download(ctx: &mut ProcedureContext, url: &str) -> Result<Vec<u8>, Failure> {
    let request = Request::builder()
        .uri(url)
        .header("User-Agent", crate::nadeo::USER_AGENT)
        .body(())
        .map_err(|_| Failure::Other("Invalid ghost URL".into()))?;
    let response = ctx
        .http
        .send(request)
        .map_err(|e| Failure::Other(e.to_string()))?;
    match response.status().as_u16() {
        200 => {}
        code => return Err(Failure::Other(format!("HTTP {code}"))),
    }
    let bytes = response.into_body().into_bytes();
    if !bytes.starts_with(b"GBX") {
        return Err(Failure::Other("The download is not a ghost".into()));
    }
    Ok(bytes.into())
}

pub(super) fn complete(
    ctx: &ReducerContext,
    claim: &GhostClaim,
    result: &Result<GhostState, Failure>,
) {
    let jobs = ctx.db.tab_ghost_job();
    let ghosts = ctx.db.tab_map_ghost();
    // Another attempt took over if this one outlived its lease.
    let Some(job) = jobs
        .ghost_id()
        .find(claim.job.ghost_id)
        .filter(|j| j.due == claim.job.due)
    else {
        return;
    };
    let Some(mut ghost) = ghosts.id().find(job.ghost_id) else {
        jobs.ghost_id().delete(job.ghost_id);
        return;
    };
    match result {
        Ok(state) => {
            ghost.state = state.clone();
            ghosts.id().update(ghost);
            jobs.ghost_id().delete(job.ghost_id);
            ctx.map_scan_tick_sync();
        }
        Err(error) => {
            // A login that stopped working is left to the pages, which do not need the same token.
            let wait = match error {
                Failure::Rate(s) => (*s).clamp(1, 86400),
                _ => 0,
            };
            // Only requests with the token of the account report a rate limit.
            if wait != 0
                && let Some(mut account) = ctx.nadeo_account(claim.account.competition_id)
                && ctx.nadeo_credentials_current(&claim.account)
            {
                account.retry_at = ctx.timestamp + Duration::from_secs(wait);
                account.error = Some(error.to_string());
                ctx.nadeo_account_update(account);
            }
            fail(ctx, job, ghost, &format!("{}: {error}", claim.step), wait);
        }
    }
}
