# Monitoring

A Monitoring node supplies personal bests from the global Trackmania world leaderboard.
Several competitions can request the same map. They share the records and the cost of polling it.

## Set up a qualification

1. Set the competition server account with `competition_nadeo_account_set`. The module exchanges the password for Core and Live tokens. Only account managers can read the status. Reauthenticate if refresh fails.
2. Call `monitoring_create`. Add each map with `monitoring_target_add`, passing the node ID, map UID, limit and interval in seconds. Validation checks Core metadata and the world leaderboard. The minimum interval is 30 seconds. A limit of zero requests the full leaderboard.
3. Call `monitoring_configured` and `monitoring_start`. Check `map_scan_coverage` for successful pages and errors. Use `monitoring_scan_now` to queue a refresh. Pause and unconfigure before editing.
4. Connect Monitoring to a Leaderboard with a data connection. Use `AchievedSince` before merging to exclude PBs set before qualification. The boundary is inclusive. Select per map to restrict eligibility, then merge and rank the results.
5. To freeze the source for every downstream node, connect a Schedule to Monitoring with an Action connection before the Schedule fires, or call `monitoring_finish` directly. Automatic leaderboards finish once all their inputs resolve.
6. To freeze just one leaderboard while monitoring continues, enable `leaderboard_manual_completion` before configuring that leaderboard. Connect a Schedule to the leaderboard with an Action connection, or call `leaderboard_finish`.

The scan limit controls collection. A Top 100 request may still expose records contributed by a competition scanning the entire map. Use the pipeline to restrict the output. Pausing a monitor removes its demand. Other competitions can continue updating its maps.

## Rank a 25-map tournament by total time

Connect a Monitoring node containing all 25 maps directly to a Leaderboard with a data connection. Use a Script step on the Leaderboard with output `Standings`. Keep the per-map entries intact until this step. If qualification has a start date, apply `AchievedSince` on the Monitoring connection first.

The script starts each player at the sum of all 25 bronze times, then replaces each bronze time with the player's observed PB where available. A slower run counts in full. An unobserved PB counts as missing, so use full scans and check coverage before publishing. The lowest total wins.

By default, the script includes everyone in its inputs. To rank only tournament entrants, also connect a player Registration node directly and set `registered_only` to `true`. Registered players with no records receive the full bronze total.

- `cx.monitored_map_ids()` lists distinct map IDs in ascending order, including empty maps. On a Monitoring connection it uses that monitor. On a Leaderboard it uses the directly connected Monitoring data inputs.
- `cx.map_info(map_id)` returns `id`, `uid`, `name`, `author_user_id`, `author_time`, `gold_time`, `silver_time` and `bronze_time` from the local database. Times are milliseconds. Unknown IDs return `()`.

```rhai
{{#include bronze_fallback.rhai}}
```

## Subscriptions

| View | Result |
|---|---|
| `map_records(map_id)` | One current observed PB per player |
| `map_record_history(map_id)` | All observed achievements, intended for graphs |
| `map_player_records(map_id, user_id)` | One player's history |
| `map_leaderboard_at(map_id, timestamp)` | Best observed times achieved by the cutoff |
| `map_scan_coverage(map_id)` | Page offsets, intervals, successful scans and failures |
| `map_ghosts(map_id)` | Archived top three ghosts with the ID of their file, and the state of missing ones |

Map data is public. Subscribe to history only while displaying it. The current view reads an indexed table containing just the best record for each player and map. Each scan updates that table and history in one transaction. Sort rows client-side for display. Monitoring ranks by time, then achievement timestamp and user ID.

For large leaderboards use `FirstN32`, `Custom32` or `FirstOffsetN32` in a Select step. The original 16-bit variants remain available for saved pipelines.

## Ghost archive

The module saves the ghost of every record a scan sees in the world top three of a map, for all monitored race maps. A ghost stays when its record falls out of the top three or its monitor is deleted. Nadeo only serves the ghost of a player's current personal best, so records improved between two scans are missed.

The archive is off until the module environment holds an S3 compatible bucket, for example on Cloudflare R2:

| Variable | Value |
|---|---|
| `S3_ENDPOINT` | `https://<account>.r2.cloudflarestorage.com` |
| `S3_BUCKET` | Name of the bucket |
| `S3_ACCESS_KEY`, `S3_SECRET_KEY` | A token that may only write to this bucket |
| `S3_REGION` | Optional, `auto` by default |

Give every database its own bucket. The file names contain the map and player IDs of the database.

The file of an archived ghost is `ghosts/<id>.Ghost.Gbx` in the bucket. Clients put the public address of the bucket in front of it.

Match a ghost to its record by `user_id`, `time` and `timestamp`. A ghost is `Queued`, `Archived`, `Superseded` if the player improved before the download, `Secret` if the author of the map hides its fastest records, or `Failed` with a reason after eight attempts. `monitoring_scan_now` tries failed ghosts again. While a ghost is still queued, the owner of the database finds the reason of its last failed attempt in `tab_ghost_job` and in the module logs.

## Deadlines and limitations

The Nadeo achievement timestamp determines eligibility. Finalization requests fresh pages through the shared scheduler. A scan must start after the request or at the same instant to count. The module saves the evaluated output once and releases downstream nodes. Later discoveries cannot change that result.

Check `competition_monitorings` for the node status. Finishing a configured, running or paused monitor moves it to `Finalizing` with the cutoff timestamp. Configured and paused monitors start scanning for this last refresh even if they were never started manually. If a scan cannot complete, restore the account or call `monitoring_accept_available` to publish potentially incomplete standings. The terminal `Finished` status retains the cutoff. The node releases its scan requests and keeps its saved standings while global map views continue to update.

Check `competition_schedules` for `Failed`. Look up the schedule ID in `competition_schedule_failures(competition_id)` for the original cutoff and action error. Correct the failed input, then call `schedule_manual_run` to retry the remaining actions at that cutoff. This also works for absolute and relative deadlines. Successful actions stay resolved. A successful retry clears the failure row. A leaderboard cannot publish while a Monitoring input is still being configured.

If a live monitor freezes while a leaderboard is waiting, its finished result satisfies that input. If the leaderboard deadline came first, the module selects observed PBs at the earlier cutoff so later runs cannot count.

Inspect `competition_leaderboard_completions` for pending scans. A stopped monitor, missing credentials or an unavailable API can delay publication. Resume monitoring or restore credentials and retry with `leaderboard_finish` to retain the original cutoff. Use `leaderboard_accept_available` only if you intend to finalize with the data already collected.

`node_leaderboard_output_at` applies a cutoff to live map inputs. It does not rewind registrations, matches or already published results. Other inputs are evaluated at publication.

The scheduler dispatches one page or one ghost every five seconds globally. While a monitor or leaderboard is finishing, pages go before ghosts. It reserves an account for two seconds each time. Pages hold 100 entries. Overlapping requests share the shortest interval for each page. Requested intervals are best effort. Coverage can be incomplete when a map changes between page requests. The endpoint only returns personal bests, so an achievement superseded between scans can be missed. The append-only history does not remove invalidated Nadeo records or track official historical positions.
