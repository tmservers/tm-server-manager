# Mode Driver

Status: the host, the SDK, the Rounds, TimeAttack, ReverseCup, Knockout and Endurance modes, modes
written as scripts and the simulator are implemented. The bridge runs the driver of driver matches
and streams the records of its inputs to the manager, which replays them for the scores of the
match (see [Records](#records)). The runner in `tm-mode-driver/runner` drives a server with a mode
without the bridge and the manager.
Everything except the modescript, the manialinks and the bridge is covered by tests. Those still
need a real server. See [Next steps](#next-steps).

The `wasm-driver/*` branches hold the first version, which ran every mode as a WASM module. They
stay as an archive. The modes here are the same code and play its simulations move for move, see
[Engines](#engines) for why the WASM runtime went.

## Idea

Trackmania servers are driven by modescripts. Today we load a different premade script per mode
(Rounds, Cup, ReverseCup, TimeAttack, ...). The bridge swaps scripts on every config change, which is
convoluted and can crash when swapping between incompatible modes.

Instead, one **generic driver modescript** stays loaded on every server. It keeps no mode state:
no points, no elimination rules, no end conditions. The match flow reaches a **mode**,
executed by `tm-mode-driver` inside the bridge, through the standard callbacks of the base script.
The mode decides what happens and sends commands back.

## Decisions

| Topic | Decision |
|---|---|
| Where the logic runs | Inside the bridge (`tm-mode-driver`), every driver on one thread. Decisions are local and fast. |
| Durability | No snapshots. Drivers only act on their settings and their inputs, so replaying the inputs of a match rebuilds the same driver (see [Resuming](#resuming)). |
| Database | The bridge decides, the manager replays the same driver from the records the bridge streams and stores its standings, the rounds that counted and the laps of the races (see [Records](#records)). |
| Who writes modes | Built-in modes are Rust crates compiled into the driver. Competitions write their own as Rhai scripts, the language of the leaderboard scripts (see [Script modes](#script-modes)). |
| Engines | One trait, `ModeInstance`, and plain Rust types every engine shares. The host does not know whether a mode is built in or a script (see [Engines](#engines)). |
| Ties | Nobody ties, by one rule for every mode: the race time at the last checkpoint, then at the one before and so on, finally the account (see [No ties](#no-ties)). |
| Scoring | One `standings` structure every mode shares (see [Standings](#standings)). The host keeps it and hands it to the mode with every event, the mode applies its rules and returns it. Points never exist in the modescript and modes keep nothing but their settings. |
| What the modescript adds | Only what the standard XML-RPC protocol lacks. Everything else uses the standard callbacks and methods. |
| UI | The host publishes the standings, the round and the players it knows, which the modescript writes into typed netvars, players by an index. Manialinks the config selects render them, defaults or a tournament's own, so every manialink works with every mode. Modes bring none (see [UI](#ui)). |
| Live leaderboards | While a round runs, the host lets the mode place it as it stands once the races changed, at most once a second of server time, and publishes it like the rest (see [Live rounds](#live-rounds)). Which leaderboard shows is up to the manialinks. |
| Boundary typing | No `Event::Custom` and no hand-built JSON. Every callback and command is a Rust type in `tm-server-types`. |

## Architecture

```text
TM server ── TM_Driver.Script.txt (#Extends TrackmaniaRoundsBase, loaded once)
   │ standard callbacks + Driver.Hold        ▲ Driver.* methods + standard NextMap
   ▼                                         │
tm-server-controller   Event                 /  driver_commands(&[DriverCommand])
   ▼                                         │
tm-mode-driver         one mode per match, standings, hold dedup, Continue, replay
   ▼                                         ▲
tm-server-bridge ── post_event (the match flow) ─────────────────────────▶ tm-server-manager
       │          ── match_driver_record(session, seq, DriverRecord) ──▶   replays the driver,
       └── RecordingDriver: every input goes through its records           stores the scores
```

## What a mode gets told

| Mode event | Source | Waits |
|---|---|---|
| `match-start` | `Maniaplanet.StartMatch_Start` | no |
| `map-start` | `Driver.Hold` (`MapStart`) | yes |
| `round-start` | `Maniaplanet.StartRound_Start` | no |
| `race-start` | the first `Trackmania.Event.StartLine` of a player in a round (not in warmups) | no |
| `round-end` | `Driver.Hold` (`RoundEnd`) with every race of the round, from the start lines and waypoints | yes |
| `map-end` | `Driver.Hold` (`MapEnd`) | yes |
| `match-end` | `Maniaplanet.EndMatch_Start` | no |

`round-end` carries the races of the round as they happened. `racers` lists everyone who started a
race in the order of their first start, with every race they started, e.g. one per restart in
time attack rounds. A race holds the race times at the checkpoints passed (the finish included,
from the `curracecheckpoints` of the waypoints), whether it `finished` and the `laps` it completed
(counted from the checkpoints at every waypoint with `isendlap`, so a missed waypoint loses no
lap). How many checkpoints
there are tells how far a player got, the times tell players who got equally far apart.
`present` lists the players on the server when the round ended, racers or not. Players who left
stay in the races of the round they started in.

The host builds the races from the standard callbacks: `Trackmania.Event.StartLine` starts a race
and every `Trackmania.Event.WayPoint` passes a checkpoint, with `isendrace` the finish. It does not
interpret them, the modescript sends no scores either. Which race counts is up to the mode: with
the SDK's `CountedRace::Last` the last finished race (single attempt rounds), with
`CountedRace::Best` the fastest one (time attack rounds). The players on the server come from
`ManiaPlanet.PlayerConnect`, `PlayerDisconnect` and `PlayerInfoChanged`. The runner hands the
players that are on the server when a mode loads over as `DriverInput::Players`, which the host
learns like their `PlayerInfoChanged` callbacks but publishes once. The list is complete: players
the host thought on the server but missing from it left, e.g. while the bridge was down.

A round end whose round start the host did not see is `invalid`, so it does not count. That happens
when the driver restarted during the round and missed its races. A round the script forced to end
or skipped is invalid as well.

While a round runs, the host also asks the mode for the round as it stands, with the races so far
(`live-round`, see [Live rounds](#live-rounds)). That is no event: the mode changes nothing with it.

### `Driver.Hold`, the custom callback of the rules

Besides it the modescript only sends `Driver.UiEvent`, what players do in manialinks, see
[What players do](#what-players-do). The standard callbacks are fire and forget, so the modescript would run into the next round before
the mode decided to end the map. `Driver.Hold` makes the script wait:

```json
{ "session": 123, "seq": 4, "section": "RoundEnd", "forced": false }
```

- `section` is `MapStart`, `RoundEnd` or `MapEnd`.
- `forced` (round end only) says the round was forced to end or skipped, so the mode gets it as
  an `invalid` round end. The standard `EndRound_End.isvalid` would only arrive after the hold.
  The name stays `forced` while the manager stores the holds as they are.
- `session` is random per script start, so a restarted script resets the host's tracking.
- The script keeps yielding while it waits, so commands get applied. If `Driver.Continue` with the
  same `seq` doesn't arrive within `S_DriverDecisionTimeout`, it shows a waiting message and sends
  the hold again periodically. The host answers a repeated hold with the commands it already
  decided, so nothing is decided twice.
- Once the bridge tells the host that the reply reached the server (`DriverInput::Delivered`), a
  repeated hold only gets its `Continue`. Running the commands twice would do harm: `EndMap` is the
  `NextMap` of the server and would skip the next map, an `EndMatch` arriving after the next match
  started would end it, chat messages would show twice. Without it, e.g. when the reply was lost
  with the bridge, the hold gets every command again.

## Commands

`tm_server_types::method::DriverCommand` is what a mode can make happen. `DriverCommand::call()` is
the only place that knows how each command reaches the server.

| Command | Sent as | Why custom |
|---|---|---|
| `Continue` | `Driver.Continue [seq]` | Holds don't exist in the standard protocol. Only sent by the host. |
| `SetRoundFormat` | `Driver.SetRoundFormat [single_attempt, auto\|off\|ms]` or `[time_attack, ms]` | Round shape and finish timeout. |
| `SetRaceRules` | `Driver.SetRaceRules [map\|infinite\|laps, config\|1-5]` | Laps and respawn behaviour, which the script sets with Nadeo's race library (see [Race rules](#race-rules)). |
| `SetCanSpawn` | `Driver.SetCanSpawn [account_id, 1\|0]` | Eliminations without forcing spectators, which the allowlist sync manages. The host leaves out permissions it sent before in the match. |
| `EndMap` | standard `NextMap` | – |
| `SetNextMap` | standard `SetNextMapIdent [uid]` | – |
| `EndMatch` | `Driver.EndMatch` | NextMap only ends the map. |
| `SetLayer` / `RemoveLayer` | `Driver.SetLayer [name, manialink, normal\|scores_table]` / `Driver.RemoveLayer [name]` | Only layers created by the script can read its netvars. `scores_table` layers become the scores table, see [Scores table](#scores-table). Sent by the runner or the bridge for the manialinks of the config, not by modes. |
| `SetUiModuleVisible` | standard `Common.UIModules.SetProperties` | – |
| `SetStandings` | `Driver.SetStandings [json]` | Writes the netvars of the standings and bumps `Net_Driver_StandingsSerial` (see [UI](#ui)). Only sent by the host. |
| `SetRound` | `Driver.SetRound [json]` | Writes the netvars of the round and bumps `Net_Driver_RoundSerial`. Only sent by the host. |
| `SetUsers` | `Driver.SetUsers [json]` | Writes the netvars of the players and bumps `Net_Driver_UsersSerial`. Only sent by the host. |
| `SetNetState` | `Driver.SetNetState [json]` | Writes `Net_Driver_State` and bumps `Net_Driver_StateSerial`. For data of a mode the standings can not hold. |
| `ChatMessage` | standard `ChatSendServerMessage` | – |

Round format, finish timeout, race rules and spawn permissions reset to their defaults when a match
starts.
A config change does **not** start a new match: NextMap only ends the map, so the modescript keeps
its match and its state. Modes therefore set their round rules on `map-start`.

Planned later: team commands (`SetPlayerTeam`, team points through the standings).

## Standings

Every mode works on the same structure, `Standings` of the SDK. Its entries are the
same for the match and for a round:

| Entry field | Meaning |
|---|---|
| `position` | Rank in the match or place in the round. Nobody shares it (see [No ties](#no-ties)), 0 while a player has none, e.g. right after joining. Set by the mode with `Standings::rank()` and `Standings::place_round()`. |
| `score` | Points of the match or of the round. |
| `time` | E.g. the race that counted in the round. |
| `status` | Whether the player takes part and can still race: `playing`, `eliminated` (with a final position) or `spectator` (takes no part, no position). |
| `label` | Optional text shown in place of the points, e.g. `Last Chance` or `Winner`, with a tone (`neutral`, `positive`, `negative`). Display only. |

| Standings field | Meaning |
|---|---|
| `entries` | The match: one entry for every player taking part. |
| `round` | The round that ended with the event, filled by the mode at `round-end`. Output only: the host takes it out after every event, keeps it as the last round and reports it to the manager. The round that runs comes from `live-round` (see [Live rounds](#live-rounds)). |
| `rounds_on_map` | Rounds of the current map that counted, as the mode counts them. |
| `rounds_played` | Valid rounds of the match, counted by the host. |
| `maps_played` | Maps that ended in this match. |
| `info` | Progress as text, e.g. `2 / 5 rounds`. |

What the host knows itself is no mode state. A mode asks the `Host` it gets with every event:
`user` (name, club tag and zone of a player, e.g. for chat messages) and `map_count`. The
title and the current map only go into what the host publishes.

Who does what:

- **Host:** keeps the standings and hands them to `step` with every event. Before the mode gets an
  event the host clears what belongs to it, so every mode has the same lifecycle:

  | Event | Cleared before the mode gets it |
  |---|---|
  | `match-start` | everything, also the last round |
  | `map-start` | `rounds_on_map` |
  | every event | `round` |
  | `round-end` | `rounds_played` counts the ending round unless it is invalid |
  | `map-end` | `maps_played` counts the ending map |

  It publishes the standings, the round (live while it runs) and the players whenever they change,
  and everything again when a match starts. It reports every round that counted to the manager: the points and
  places of everyone the mode placed. Spawn permissions it sent before in the match are left out,
  so modes can simply repeat them. The host knows nothing about how a mode scores or ranks.
- **Mode:** applies its rules and returns the standings: points, statuses, labels, positions,
  the round, counted rounds, `info`, and when maps and matches end. `Standings::award` adds points
  to the match and the round, `Standings::place_round` places the round by the race.
  `Mode::step` only gets `&self`, so a mode keeps nothing besides its settings.

Who wins and loses is told by the positions, never by special point values like the original
ReverseCup's `-1000` for last chance. A state a mode needs beyond the status, e.g. last chance, has
to follow from the standings, and the mode shows it with a label.

### No ties

Nobody ties in any mode. `race_order` of the SDK orders the races of a round: finishers by the
time of the race that counts (`CountedRace::Last` in single attempt rounds, `CountedRace::Best` in
time attack rounds), then everyone else by the checkpoints they passed in their last race, and
players who did not start last. Equal races go to the better race time at the last checkpoint,
then at the one before and so on (of the race that counts for finishers, of the last race for
everyone else). Races that are equal all the way go by account rather than by name, which players
can change during a match.

- Points and losses of a round follow that order, so players with the same time get the points of
  different places.
- `Standings::place_round` places the round in that order.
- `Standings::rank` ranks the players in the match by points and players with the same points by
  that order, so nobody shares a position. Eliminated players keep the positions the mode gave
  them, which differ as well.
- The rule is the same for every mode, built in or a script. A mode cannot break ties another
  way: the SDK and the functions scripts get have no hook for it.
- An endurance race ranks by the checkpoints of all races of a player. Players who collected
  equally many go by the same rule: the time at their last checkpoint, then the ones before of
  their last race, finally the account.
- Players who joined since the last round have no position yet (0, shown as `-`). The host
  publishes them after the ranked players by name, spectators last, so modes need no names for
  that.
- No match is played on because of a tie: leaders with the same points at the points limit or
  after the last map are told apart by the race like everyone else.

Modes become small functions of their settings, the standings and an event, which makes them
easy to test. The manager and the manialinks read one format for every mode, and admin
corrections can later edit the standings without the mode knowing about it.

## Live rounds

Some modes are followed live: the best times of a time attack map change with every finish, an
endurance race with every checkpoint, without a round ending in between. While a round runs, the
host lets the mode place it as it stands and shows it like a round that ended.

- `live-round(standings, races)` is a call of its own, not an event. The mode gets the races so
  far as a round end that counts and returns the places, points, times and labels it would give if
  the round ended now, with the SDK e.g. `Standings::placed`, the round of `place_round` without
  changing the standings. The standings are read only, so a live round never changes the match and
  the round end still decides. Modes reuse the code of their round end for it.
- The host asks once the races changed, with a start line or a waypoint of a round (not in
  warmups), at most once per `DriverLimits::live_round_interval`, 1 second of the server time of
  the callbacks. A change within the interval shows with the next start or checkpoint after it, and
  the round end always shows the final round, so the live round is eventually consistent. No wall
  clock is involved, so a replay asks at the same inputs and rebuilds the same live round.
- The round that runs goes out in the netvars of the round with `Net_Driver_RoundLive` whenever it
  changed: the number it gets if it counts and the places so far, empty when the round starts.
  Once the round ended, they show the last round that counted again, also after a round that did
  not count.
- Live rounds only show players who take part (`RoundEnd::taking_part`). Everyone else who raced
  joins at the round end at the earliest, e.g. a racer whose start the host missed.

| Mode | Live round |
|---|---|
| Rounds | finishers so far with the points they would get, everyone else by how far they got |
| TimeAttack | the best times so far with the points of their rank |
| ReverseCup | finishers so far with the points they would lose. Who loses the dnf points and who is eliminated is only known at the end. |
| Knockout | the race so far, nobody loses a life before the end |
| Endurance | everyone by the checkpoints they collected, with their lap |

How it was decided:

| Option | Verdict |
|---|---|
| Only Nadeo's scores table, which shows best times live | Native, but only its own columns, not the standings every mode shares and invisible to the manager. |
| An event stream of changes the manialinks apply | Netvars hold state, not streams: a late joiner needs a snapshot and every change since, with sequence numbers in ManiaScript. |
| Every waypoint as an event for the mode | A call per checkpoint, and modes would need incremental logic. |
| The host ranks live without the mode | Cannot know how a mode scores, e.g. checkpoint sums or provisional points. |
| A `race-update` event the mode handles in `step` | The mode could change the match during a round, the host would throw away all but the round. |
| **`live-round` at most once per interval, published like the rest** | Chosen. The code of the round end, the inputs decide the cadence, the match cannot change. |

Changes are streamed where the transport streams anyway: the manager is going to get the live round
with the replies like the standings, and SpacetimeDB subscriptions push its rows to web UIs.

Which leaderboard shows is up to the manialinks. A `focus` in the standings telling manialinks
whether to show the match or the round was considered and dropped: it would put a decision of the
UI into the data every mode shares, and one leaderboard cannot fit every mode anyway, e.g. an
endurance race shows laps. The host publishes the whole state, the match and the round:

- The default manialinks always show the match, with the points of the round next to it, which now
  change while the round runs, like in Nadeo's modes.
- For a mode whose round players follow, the config selects `live-standings` in place of
  `standings` (see [UI](#ui)), which shows the round instead of the match.

A live round costs a call with every race so far and, when it changed, the netvars of the round,
mostly integers, at most once a second. On a full server that is a fraction of a millisecond, also
late in a long endurance race (see [Costs](#costs)).

## UI

| Approach | Verdict |
|---|---|
| Every mode writes its own json for its own manialinks | Each mode reinvents its UI and depends on it. |
| The modescript mirrors the points into Nadeo's scores table | Native look, but points would live in the script again. |
| The bridge renders manialinks and sends them with `SendDisplayManialinkPage` | No netvars, but every update resends whole pages and those manialinks cannot read the netvars of the script. |
| **The host publishes the shared standings, manialinks the config selects render them** | Chosen. Any manialink works with any mode, a tournament can bring its own. |

Modes produce data, the standings, the round and `set-net-state`, and bring no manialinks. Which
manialinks show and how they look is up to the config of a match, like the mode and its settings.

### Netvars

The netvars are the interface of every manialink, so they are typed and small rather than json:

- A client only gets what changed, mostly integers: a typical entry is five integers instead of
  about 140 bytes of json with the account in it. A live round of a full server is a few kilobytes
  instead of about 17 per update and player.
- A new netvar does not break manialinks that do not read it, unlike a new field of json that
  `fromjson` may refuse.
- Players are an index. The accounts, names, club tags and zones only go out when players change,
  the standings and the round only carry the index.

`tm_server_types::method::DRIVER_NETVARS` lists them by name and ManiaScript type, all
`for Teams[0]`. Every group has a serial that increases once all its netvars changed together:

| Group | Netvars |
|---|---|
| Players (`Net_Driver_UsersSerial`) | `Net_Driver_UserAccountIds`, `Net_Driver_UserNames`, `Net_Driver_UserClubTags`, `Net_Driver_UserZones`: `Text[Integer]` by index |
| Standings (`Net_Driver_StandingsSerial`) | `Net_Driver_Title`, `Net_Driver_Info`, `Net_Driver_MapName` (`Text`), `Net_Driver_MapCount`, `Net_Driver_MapsPlayed`, `Net_Driver_RoundsOnMap` (`Integer`), `Net_Driver_Paused` (`Boolean`) and the entries of the match |
| Round (`Net_Driver_RoundSerial`) | `Net_Driver_RoundNumber` (`Integer`), `Net_Driver_RoundLive` (`Boolean`) and the entries of the round as it stands while it runs, otherwise of the last round that counted |
| Teams (`Net_Driver_TeamsSerial`) | `Net_Driver_TeamNames`, `Net_Driver_TeamShortNames`, `Net_Driver_TeamLogoUrls`, `Net_Driver_TeamFlagUrls`: `Text[Integer]` by team id, `Net_Driver_UserTeams` (`Integer[Integer]`): the team of every player by index |
| State of the mode (`Net_Driver_StateSerial`) | `Net_Driver_State` (`Text`), whatever a mode sends with `set-net-state` |
| Values (`Net_Driver_DataSerial`) | `Net_Driver_Data` (`Text[Text]`): values for everyone by key, from the mode or the manager, see [What players do](#what-players-do) |

The entries are columns with one value per entry, standings ordered by position (unranked players
last), the round by place: `…Players` (the index), `…Positions`, `…Scores`, `…Times` (-1 without a
time) and `…Statuses` (0 playing, 1 eliminated, 2 spectator) are `Integer[]`, e.g.
`Net_Driver_StandingsScores`. `…Labels` (`Text[Integer]`) and `…LabelTones` (`Integer[Integer]`,
0 neutral, 1 positive, 2 negative) are maps by player, for the players with a label.

```maniascript
declare netread Integer[] Net_Driver_StandingsPlayers for Teams[0];
declare netread Integer[] Net_Driver_StandingsScores for Teams[0];
declare netread Text[Integer] Net_Driver_UserNames for Teams[0];
foreach (Entry => Player in Net_Driver_StandingsPlayers) {
	log(Net_Driver_UserNames[Player]^" "^Net_Driver_StandingsScores[Entry]);
}
```

A match of teams has the standings of its teams next to the ones of the players, written with the
standings and the round: `…Teams` (the team id), `…TeamPositions`, `…TeamScores` and
`…TeamMapScores` are `Integer[]` ordered by position, e.g. `Net_Driver_StandingsTeamScores`, and
`…TeamLabels` and `…TeamLabelTones` maps by team. A match of players sends no teams, its team
columns stay empty.

**Teams.** The manager knows the teams of a match from its entrants and gives them to the bridge
(`my_match_teams`), which starts the driver with a `Teams` input. It is a record like every input,
so the manager replays the same teams. A mode reads them through the host (`Host::teams`,
`Host::team_of`) and keeps the standings of the teams in `Standings::teams`, the ones of the round
that ended in `Standings::round_teams`, like the players. The host orders them by position,
publishes them and reports the teams of a round with its result. The manager stores the team
standings (`tab_match_team_standing`, view `match_driver_team_standings`), team leaderboards rank a
driver match by them. The players of the teams get an index when the teams arrive, so the
manialinks know them before they race. Ids are global but cost the same as small ones: a map only
holds the teams and players of the match, and an `Integer` key is 32 bits whatever its value.
Short names, logos and flags stay empty until the manager stores them for its teams.

- The host sends what changed as json (`DriverNetStandings`, `DriverNetRound`, `DriverNetUsers`,
  `DriverNetTeams`)
  over XML-RPC, the modescript parses it with `fromjson` and writes the netvars. That json stays
  between the host and the script, which change together, and never reaches a client. Tests check
  that the script writes every netvar with its type and parses every field.
- The netvars are global state, sent to every client once per change however many manialinks read
  them, which compute the view of the local player themselves, e.g. its row. Every manialink reads
  the columns directly, there is no json to parse on the client. A hidden manialink that prepares
  the data once for the others would add a dependency between manialinks and save next to nothing.
- A test checks that every default manialink only reads netvars of the list with their types and
  watches the serials of what it reads.

### Player indices

The host gives every player the manialinks show an index, a `u32`: the players it learns about and
everyone else in the standings or the round, in the order it first publishes them, from 0. An index
is never reused while the driver runs and the players go out before the standings, so an entry
always refers to a known player. Replays give the same indices.

The manager numbers its players with `u32` too, so it could dictate the indices later:

- The bridge would hand the host the manager's index of a player with an input, e.g.
  `DriverInput::PlayerIndex(account, index)`, before the player shows up, so replays stay exact.
  The host would only number players itself without one, from a range the manager does not use.
- The same index would then name a player in the netvars, in the tables of the manager and in its
  web UIs, across matches and servers, and external UIs could join them without accounts.
- Manialinks do not change: an index is an opaque key of the maps of the players. ManiaScript only
  has signed 32 bit integers, so indices from 2³¹ on would arrive negative but stay unique keys.

Until then the host numbers them, which is all the netvars of a server need.

### Manialinks

- `tm-mode-driver-manialinks` has the defaults, by name:
  - `standings`: the top 10 of the match with positions (ties included), names, points, points
    of the round (live while it runs) and statuses, spectators left out. It highlights the local
    player and always shows them, in the last row if needed.
  - `my-standing`: place, points or status and the round of the local player.
  - `scores-table`: replaces the scores table of the game, see below.
  - `live-standings`: the round instead of the match, the top 10 of the round as it stands while
    it runs and of the last round otherwise, with their labels (e.g. the lap of an endurance race),
    times and points, and `Live` while the round runs. Once a player has points in the match,
    e.g. from earlier maps of a time attack match, a column with the points of the match follows
    and the header widens for it. For modes whose round players follow, e.g. time attack and
    endurance, in place of `standings`.
  - `team-standings`: the teams of a match of teams with positions, points of the match, points
    on the map or their label, the team of the local player highlighted.
  - `team-score-header`: the score of the first two teams at the top of the screen, maps won
    outside and points on the map inside, e.g. for TMWT. The teams keep their sides.
  - `ready-check`: a button for the players to tell they are ready, with how many are, see
    [What players do](#what-players-do).
- The config selects them by an enum (`Driver.ui`, see [Layers](#layers)), so a typo does not
  reach a server. The runner still selects them by name, a name ending with `scores-table`
  makes a manialink the scores table there.
- The runner shows the ones of `TM_MANIALINKS` (the defaults of the config without it), from
  `TM_MANIALINKS_DIR` or the defaults, when it starts and whenever the modescript (re)starts.
  `manialinks <name> ...` switches them while it runs and reads them again from their files, e.g.
  after changing a style. Once the manager stores manialinks, the bridge does the same with the
  names of the config.
- Data of a mode the standings can not hold goes through `SetNetState` (`Net_Driver_State`) to
  manialinks that know the mode.

### Layers

`Driver.ui` is a `DriverUi`: the layers and the UI modules of the game to show or hide
(`UiModule`, e.g. `Chrono`, by their ids like `Race_Chrono`). The default shows `standings` and
`scores-table`. A layer is a manialink, where it goes and who sees it:

```rust
pub struct UiLayer { pub manialink: Manialink, pub placement: Placement, pub audience: Audience }
pub enum Manialink { BuiltIn(BuiltInManialink), Custom(u32) }   // Custom: a revision
pub enum Placement { Default, Normal, ScoresTable, Screen(ScreenTarget), Markers(Vec<MarkerBinding>),
                     AltMenu, CutScene, LoadingScreen }
pub enum Audience { Everyone, Players, Spectators, Teams(Vec<u32>), Accounts(Vec<String>) }
```

- `Default` is where the manialink belongs: the scores table for `ScoresTable`, over the race for
  the others. `Screen` puts it on a screen of the stadium, a `ScreenIn3d` layer with the
  `AttachId` of the screen (`155`, `155_StadiumSmall`, `64x10_Start`, `64x10_Finish`,
  `64x10_Checkpoint`, `2x3_Stadium`). `AltMenu`, `CutScene` and `LoadingScreen` are the layer
  types of the game of the same name. There is no custom in-game menu, the game keeps its own.
- A layer for everyone is a layer of `UIAll`. Any other audience gives the layer to the UI of
  every player in it. The modescript checks that at most once a second while players come, go,
  start spectating or play for a team, and when a layer changes. Teams come from
  `Net_Driver_UserTeams`.
- `Markers` shows frames of the manialink at what each `MarkerBinding` names: the cars of an
  audience of players, the landmarks of a kind (start, checkpoints, finish, the line of the laps)
  or a place of the map. A marker shows a label the modescript fills from the netvars (name,
  club tag, position, points, short name of the team), may hide on the own car, disappear beyond a
  distance and show `Always`, `WhenInFrustum`, `WhenVisible` or `WhenInMiddleOfScreen`. The
  markers are built again once the players, their standings or the teams changed. Whether a
  frame of a markers layer is drawn once per marker, and how its script would know which marker
  it is, is not documented, so the label is the way to show what belongs to a player.
- Every player learns which player and team they are, `Net_Driver_MyUser` and `Net_Driver_MyTeam`
  (`Integer`, `for UI`, -1 for none, `DRIVER_PLAYER_NETVARS`). A manialink reads them with
  `declare netread Integer Net_Driver_MyUser for UI;`. They cost nothing for the others, only the
  player gets them.
- **Manialinks of competitions.** `Manialink::Custom(revision)` shows a manialink a competition
  wrote. A manialink (`tab_manialink`: competition, name) has revisions (`tab_manialink_revision`)
  which never change, so a config shows exactly what it was configured with, however the manialink
  changes later. Writing them needs `MANIALINK_EDIT`, they run on the machines of the players:
  `manialink_create`, `manialink_revise` and `manialink_rename`, read with the views
  `competition_manialinks` and `manialink_revisions`. Every revision is checked before it is
  saved (`tm_mode_driver_manialinks::check`): at most 256 KB, one well formed `<manialink>` (scripts
  stay in comments as usual) and every `Net_Driver_*` netvar it reads is one the modescript
  writes, with its type and for `Teams[0]` or `UI`. A revision comes with its manifest, see
  [What players do](#what-players-do), which declares every event it sends. A config may only show manialinks of its
  competition and of the ones above it, checked whenever a config is set. The bridge reads the
  xml and the manifests of the revisions its config shows from `my_server_manialinks`. Manialinks may load images
  and open links of any host, the permission is the decision of trust. Templates copy configs
  without the manialinks of the template.
- The bridge sends the layers and the modules when the config loads and whenever the modescript
  restarts. Tests check that the script knows every kind of layer, every audience, anchor, label
  and visibility, writes the netvars of a player and that every built-in manialink exists.

### What players do

Manialinks only send text: `SendCustomEvent(Type, Data)` gives the modescript an
`OnLayerCustomEvent` with a name and a list of texts, clicks and input fields alike. So every
manialink comes with a manifest (`UiManifest`) of the events it sends, with typed arguments, and
the keys of the values it reads:

```rust
pub struct UiManifest { pub events: Vec<UiEventSpec>, pub data_keys: Vec<String> }
pub struct UiEventSpec { pub name: String, pub route: UiRoute, pub args: Vec<UiArg> }
pub enum UiRoute { Mode, Manager }
pub enum UiArg { Int(UiIntRange), Bool, Text(u32), Choice(Vec<String>), User, Team }
```

- The modescript forwards the events of the layers of the driver as `Driver.UiEvent`
  (`{"layer", "account_id", "name", "data"}`), at most 10 a second per player with at most 16
  arguments. Who sent it is the UI the event came from, never what the manialink tells.
- The bridge parses them with the manifest of the layer's manialink at the boundary: numbers within
  their bounds, `1`/`0`/`True`/`False`, text of a length, one of the choices (by index), an account
  the driver knows, a team of the match. What does not fit is dropped, nothing behind the bridge
  sees text where a number belongs.
- `Mode` events become an input of the driver (`DriverInput::UiAction`, recorded as
  `DriverRecord::UiAction` with the number of the player, so the manager replays them). The mode
  gets `Event::UiAction` with the account, the layer, the name and the parsed arguments, at any
  time, also while a round runs. The built-in modes ignore them, scripts read them with
  `event.kind == "ui_action"`, `event.layer`, `event.ui_event` and `event.args`.
- `Manager` events go to the reducer `match_ui_event` by the index of the event in the manifest,
  which checks them again against the manifest of the config the match shows. They never change
  the scores. They are kept in the public event table `tab_match_ui_event`, by user, manialink,
  index and arguments, for whoever subscribes, e.g. a website counting votes.
- Values go the other way: `Command::SetUiData` of a mode (`ui_data`, `team_ui_data`,
  `player_ui_data` in scripts) or values of the manager. A value is for everyone
  (`Net_Driver_Data`, `for Teams[0]`), the players of a team or one player (`Net_Driver_MyData`
  with `Net_Driver_MyDataSerial`, `Text[Text]`, `for UI`, the value of the player wins over the
  one of the team). An empty value removes its key. The host remembers the values of the mode and
  sends them again with `Resumed` and to a modescript that starts a new match.
- The manager keeps its values in the public table `tab_match_ui_data` (match, scope, key, value)
  with the keys by number in the public table `tab_ui_key`, players by user id. Clients with
  `MATCH_UI_WRITE` set them with `match_ui_data_set`. The bridge reads them by name from
  `my_match_ui_data` and sends what changed, everything again to a new modescript.
- **Ready check.** A config whose layers show `ready-check` makes a match in preparation wait for
  its players: they click, `ready` goes to the manager with `1` or `0`, which writes `ready` for
  the player and `ready-count` (`"3/4"`) for everyone. Once every player of the match is ready it
  starts the match like `match_try_start`. Starting removes both keys, also when the match is
  started by hand, so a config used for the preparation and the match hides the check.
  Only the players of the match count, and only a pre-match config with a driver mode shows the
  layers of the driver.
- A manifest is checked when a revision is saved: at most 64 events and data keys, names of at most
  64 bytes, every name once, at most 16 arguments, choices between 1 and 64, numbers with bounds and
  text of at most 1024 bytes, and every event the xml sends with a literal name
  (`SendCustomEvent("vote", ...)`) is declared. A test checks the same for the defaults.
- There is no custom in-game menu, the game keeps its own. A `Placement` for one can come later
  without changing the rest.

### Styling

Nadeo's TM2020 UI modules are not public, so the manialinks follow the conventions of Nadeo's
TM2020 manialinks and of community modes that copy them, e.g. the live ranking of the original
reverse cup: `GameFontBlack` and `GameFontSemiBold` with `$i` (and `$t` for titles), `OswaldMono`
for numbers, black backgrounds between 0.5 and 0.85 opacity, cells for ranks and points, a green
accent line under the header and colored cells instead of the points for special statuses.
Nadeo's slanted backgrounds are `.dds` images and not reproduced.

Every manialink starts with its style:

- A `<stylesheet>` with classes for fonts, text colors and backgrounds (`title`, `info`, `name`,
  `number`, `status`, `header`, `accent`, `row`, `cell`, ...).
- `C_Style_*` constants at the top of the script for what changes at runtime: the highlight of
  the local and the spectated player, gained and lost round points, the color of every label
  tone and the color and the text of the statuses. Colors are hex like in the stylesheet.

Highlights and status colors are drawn on extra quads above the rows, so the script never
overwrites a color of the stylesheet.

### Scores table

The game does not draw its scores table itself. It shows every UI layer of the type
`CUILayer::EUILayerType::ScoresTable` while a player holds the scores table key (whatever they
bound) and whenever the script forces it with `UIManager.UIAll.ScoreTableVisibility`. Nadeo's
scores table is the UI module `Race_ScoresTable`, a manialink in such a layer.

- A manialink whose name ends with `scores-table` becomes a layer of that type
  (`Driver.SetLayer [name, manialink, scores_table]`), so it opens with the same key.
- The modescript forces the scores table visible during the 3 seconds after every counted round,
  like the Nadeo modes, and back to normal afterwards. The podium of the base script shows it at
  the end of the match.
- While such a manialink is installed, the host hides Nadeo's module with the standard
  `Common.UIModules.SetProperties` (`{"uimodules": [{"id": "Race_ScoresTable", "visible": false,
  "visible_update": true}]}`) and shows it again otherwise. `DriverCommand::show_layers` adds that
  to the layers, the runner uses it whenever it installs layers.
- `scores-table.xml` lists up to 100 players with position, club tag, name, round points and points.
  Labels and statuses replace the points like in the original modes: labels by their tone
  (`Last Chance` in red, `Winner` in gold), `Eliminated` in dark red and `Spectator` in green.
  18 rows are visible and the mouse wheel scrolls
  through the rest (a frame with `scroll="1"`). The local player is highlighted and gets an extra
  row below the list while the visible rows do not show them, the spectated player is
  highlighted too.
- Names and club tags come from the netvars of the players, so they stay known after a player
  left.
  The bridge does not pass the club tags and zones of the manager on yet, so the table falls back to the club tags of the
  connected players from `Scores` on the client. Logins for spectating always come from there.
- While a player watches someone else (`InputPlayer != GUIPlayer`, as a spectator or after
  finishing), clicking a player who still races spectates them with
  `ClientUI.Spectator_SetForcedTarget_Clear()` and `SetSpectateTarget(login)`, like the live
  ranking of the original reverse cup.
- Race times, avatars and the ping are not shown.

The manager comes with the database integration. Until then the runner only logs the round
results the host derives. `Event::DriverRoundResult` already exists for the integration.

## Resuming

There are no snapshots. The host and the modes are deterministic: a mode knows nothing but its
settings, the standings, its events and what the host tells it. Built-in modes use no clock, no
randomness, no floats and no hash maps, scripts cannot reach any of them. Everything a driver gets
is a `DriverInput`, applied with `Driver::apply`:

- `Event`: a callback of the server. Only the ones `Driver::handles` matter: `StartMatch_Start`,
  `StartMap_Start`, the start and end of the warmup, `StartRound_Start`,
  `Trackmania.Event.StartLine`, `Trackmania.Event.WayPoint`, `PlayerConnect`, `PlayerDisconnect`,
  `PlayerInfoChanged`, `EndMatch_Start` and the holds. `Driver::handle` takes a callback directly.
- `Playlist`: the maps the match plays from now on, also when they change during the match.
- `Players`: the players on the server when a mode loads or resumes, since they do not connect
  again.
- `Delivered`: the reply to the last hold reached the server (see above).
- `Resumed`: the bridge resumed the driver after a restart. Replies to the last inputs before it
  went down may never have reached the server, and the modescript may have changed meanwhile. So
  the host sends everything it set again: the spawn permissions of the match and the standings,
  the round and the players for the manialinks.

A bridge that restarts replays the inputs it stored, then applies `Resumed` and `Players` with
who is on the server now. Callbacks sent while it was down are lost, e.g. the finish of a player
in the round that runs. A hold is sent again by the modescript, and a round end without its round
start does not count.

Replaying the inputs of a match in order therefore rebuilds exactly the same driver, including
its standings, the players it knows and the reply to the last hold.
`Driver::replay(mode, settings, limits, inputs)` does that. It needs the same mode, settings and
limits: a built-in mode of the same version of the driver, a script with the same source, which
the manager is going to store with the match.

`DriverInput` is serializable. The bridge does not store inputs but their records, see below.

## Records

The bridge runs the driver and decides without waiting for the database. Every input goes through
its records first (`RecordingDriver`): a `Recorder` turns the input into `DriverRecord`s and the
driver gets what a `Replayer` turns them back into. The manager replays the same records with a
`RecordedDriver`, so both drivers get exactly the same inputs, also where the records leave out what
a callback carried, and compute the same standings. The simulations run through the records as
well, and their snapshots, which `released.txt` freezes, did not change: what a mode reads is in
the records.

**Compact races.** Starts and checkpoints are most of a match. A player is a number from 0, given
by a `Player` record before its first use. A start carries the player and the server time. A
checkpoint carries the player, its race time and its index, 11 bytes in the encoding of the
database. A lap end and a finish add the length of a lap. The replay adds the checkpoints before
and takes the server time from the start, so a two hour endurance race of 120 players is about
1.6 MB of records. When that would not give the race the server sent, the recorder first sends what
the race is: a `Resync` with its checkpoints after a lost waypoint or a race whose start got lost,
a `Clock` with the start time when only that differs. Waypoints nothing compact tells, e.g. a race
of more than 65535 checkpoints, go as they came. Respawns and give ups are records for the laps of
the manager, they never reach the mode.

**Streaming.** Records go one by one, without batching: one connection keeps them in order and a
full server sends a few dozen a second. `match_driver_record(session, seq, record)` takes them
while the match runs, the session names the run of the driver of the bridge and `seq` counts its
records from 1. A record sent again changes nothing, one which skips records is refused. A new
session starts the scores of the match over, e.g. when the match goes live or restarts. After a
round counted, the bridge adds a `Digest` of its standings. When the manager computes other
standings the match is flagged `Diverged` with the number of rounds, the manager keeps its own
scores. A mode which fails flags the match `Faulted`.

**The manager.** `tab_match_driver` holds the mode, the settings, the session and the last `seq`,
`tab_match_driver_record` the log. The replay of every match stays in memory between records, keyed
by session and `seq`. When it is not the one after the last stored record, e.g. after the module
restarted or a transaction failed, the manager replays the log again. From the replay it stores:

| Table | Rows |
|---|---|
| `tab_match_standing` | The standings as the mode left them, one row per player, only rows which changed are written. |
| `tab_match_round_player` | Every round that counted as the mode placed it, with the map and the round of its races (`map_id`, `race_round`). |
| `tab_match_race_lap` | Every lap of every race of every round, with respawns and give ups. A checkpoint only changes a small row, also in a long endurance race. |

Leaderboards rank a driver match by its stored standings (`TmMode::Driver`). The events of the
races of driver matches are no longer scored or stored, the rest of the match flow still comes
through `post_event`. Preparing a driver match starts the mode once, so settings it rejects keep
the match from taking a server. The views `match_driver_standings` and `match_race_laps` show the
scores to the competition, `my_match_driver_progress` tells a bridge how far the log of its match is: after
it lost the connection, it sends the records after it again.

The host measures its calls with the clock of `std`, which panics in a module. There the clock
never moves and every time of the stats is zero.

## Pauses

The pause is the one of the base script, `TrackmaniaRoundsBase`. An admin starts and ends it with
`Maniaplanet.Pause.SetActive`, and the script answers with `Maniaplanet.Pause.Status`, as it does
`Maniaplanet.Pause.GetStatus`.

- The round a pause interrupts does not count. The base script skips it (`Round_SkipPauseRound`),
  and the driver script sends its end as a forced hold, so the mode gets an `invalid` round end
  like for a round an admin forced to end. Players drive during the pause outside of a round, so
  their races count nowhere.
- The host follows the status callback and publishes `paused` with the standings. The manialinks
  show "Paused" instead of the info of the mode. Modes do not see the pause, they get nothing but
  the invalid round. A restarted modescript is not paused.
- The status is a callback like every other one, so a replay knows whether the match was paused.
  The script only sends it as an answer, so whoever pauses asks for it: the runner does after
  `pause` and `resume` and when it loads a mode.
- `tm-server-controller` sent `"ture"` to pause, so pausing never worked through it, also not the
  pause of the bridge when it loses the database. It sends `true` now and has
  `pause_get_status`.

## Changing settings during a match

Modes keep nothing but their settings, the scores live in the standings the host keeps. So new
settings can replace the ones of a match while it runs, without losing anything:
`DriverInput::Settings(json)`, from the runner with `settings <settings>`.

- New settings apply from the next round on. When no round runs, the mode takes them right away.
  During a round the mode only checks them (`check-settings`), so the caller learns at once when
  it rejects them, and takes them with the first input after the round ended, e.g. the
  `Delivered` of its end hold. The round that runs ends with the settings it started with, and a
  round end and new settings never come with the same input. Later settings replace ones that
  still wait.
- The mode takes them with `change-settings` and gets `settings-changed`, e.g. to show them in its
  info and send the round format again. The standings stay as they are: the points
  of past rounds count as they were. Limits apply from the next round or map end on, e.g. a lower
  points limit ends the match after the next round.
- A mode lists the settings that can change during a match (`reloadable-settings`), with the SDK
  as `Mode::RELOADABLE`. The SDK compares new settings with the ones of the match, every default
  filled in, and rejects a change of anything else, e.g. `lives cannot change during a match`.
  Rejected settings change nothing, `DriverReply::rejected` tells why. The runner prints the list
  when it loads a mode, a manager can show which settings can be edited during a match.
- The settings are inputs like every other, so a replay takes them again at the same moment.
  `Driver::settings` and `Driver::pending_settings` tell what the mode plays with and what waits.

| Mode | Can change during a match | Cannot |
|---|---|---|
| Rounds | every setting | |
| TimeAttack | every setting, the time limit applies from the next map | |
| ReverseCup | everything but the points players start with | `starting_points` |
| Knockout | everything but the lives, which players already hold | `lives` |

More rounds without elimination take no lives for a while, but they do not open the registration
of a knockout again once lives were taken. More winners than players left end a reverse cup with
the next round.

## Playlist

The host plays the uids of the playlist it gets as `DriverInput::Playlist`. The runner starts with
the map list of the server and changes it with `maps`. Once the bridge integrates the driver, the
map pool of the server config (`MapPoolConfig`) becomes the playlist of a match.

- The host remembers the current map from `Maniaplanet.StartMap_Start` and publishes its name
  right away, and the size of the playlist, with the standings (`map_name`, `map_count`). Modes get
  the size from `Host::map_count`.
- When a map starts, the host sets the next map of the playlist with the standard
  `SetNextMapIdent`, wrapping around at its end. Whenever a mode ends the match, the next map is
  the first one, so every match plays the playlist from the start. A map outside the playlist
  continues with its first map.
- A mode picks the next map itself with `set-next-map(index)`, e.g. for map picks. The host then
  leaves the next map alone until the following map starts.
- Rounds and time attack play the playlist once unless `maps_per_match` says otherwise, the
  reverse cup and the knockout go on until only the winners are left.
- The maps have to be in the map list of the server, `SetNextMapIdent` only chooses among them.
  The host does not check that.

## Generic modescript

`tm-server-types/external_modes/TM_Driver.Script.txt`, installed as `Modes/Trackmania/TM_Driver`.

- Extends `TrackmaniaRoundsBase`, so Nadeo still handles spawning, checkpoints, finishes, replays,
  records, warmup and the standard callbacks.
- Waits with `Driver.Hold` at map start, round end and map end.
- Runs the built-in warmup of the config after the map start hold, see [Warmup](#warmup).
- Keeps race times in Nadeo's `Scores` library only for the scores table of the game. The host
  gets them from the waypoint callbacks.
- Implements the thirteen `Driver.*` methods and nothing else, and writes what the host
  publishes into the typed netvars.
- Applies the race rules when a map and a round start, see [Race rules](#race-rules).

## Warmup

The driver uses the built-in warmup instead of emulating one. The base script already runs
`MB_WarmUp` before the first round of every map, which brings the warmup UI of the game, the
`Trackmania.WarmUp.*` callbacks and its own rounds that never reach the round labels of the
script, so warmup races are never scored. Emulating it with rounds that do not count would
rebuild all of that for nothing.

- The warmup belongs to the config, not to the mode: the common settings `S_WarmUpNb`,
  `S_WarmUpDuration` and `S_WarmUpTimeout` that every config sends. The script hands them to
  `MB_WarmUp` right after the map start hold, in milliseconds like Nadeo's Rounds script, so every
  mode warms up the same way and a mode cannot forget it. Modes have no `warmup` setting and no
  command for it.
- The number of rounds is 0 for none. A duration of 0 lasts the author time of a lap, a sixth of
  it and 5 seconds, -1 gives every player one try. The timeout is the time to finish after the
  first player finished in those rounds of one try, -1 computes it from the author time.
- The warmup has its own spawn rules, so the script copies the spawn permissions into
  `WarmUp::CanPlay` before the warmup. Eliminated players and spectators of a reverse cup or a
  knockout do not warm up, like in the originals.
- The host follows `Trackmania.WarmUp.Start` and `End` and never sends `race-start` for warmup
  races, so a reverse cup or a knockout does not register players because they warmed up.

## Race rules

`SetRaceRules` sets the laps and the respawn behaviour of the races in the rounds that start,
like the round format. Every match starts with what the config says. The config is the default and
a mode has the last word, e.g. TMWT and endurance races where nobody gives up.

- `laps` is `map`, `count(n)` or `infinite`. `map` is what the config forces with
  `S_ForceLapsNb` and `S_InfiniteLaps`, otherwise the laps of the map. On maps without laps the
  finish still ends the race. The automatic finish timeout counts the laps of the race.
- `respawn` is `config` or one of the values of `S_RespawnBehaviour`: `normal` (respawning goes
  back to the last checkpoint, giving up ends the race), `do_nothing`,
  `give_up_before_first_checkpoint`, `always_give_up` and `never_give_up` (giving up respawns).
  `config` takes `S_RespawnBehaviour`, normal when the config leaves it to the mode (0).
- The script applies the rules after the map start hold, so the warmup follows them too, and
  when a round starts. It calls Nadeo's race library, `Race::SetLapsSettings` and
  `Race::SetRespawnBehaviour`, which set the members of the engine as Nadeo's modes do and keep
  the race progression of the library in step.
- The base script would give `S_RespawnBehaviour` the last word over the mode, so the script turns
  that off (`MB_Settings_UseDefaultRespawnBehaviour = False`) and decides itself: the mode, then
  the config, then normal.
- The other common settings of the config reach the script as they are and never the mode or the
  scores: `S_ChatTime`, `S_DelayBeforeNextMap`, the two synchronization settings,
  `S_TrustClientSimu`, `S_UseCrudeExtrapolation` and the images of the decoration.

## TimeAttack

There is no separate TimeAttack script. TimeAttack is a round format of the generic modescript,
the same trick `TM_RoundsThenTimeattack` from the community modes uses:

1. The mode replies to `map-start` with `SetRoundFormat(TimeAttack(time_limit_ms))`.
2. When the round starts, the script clears the scores (so best races start fresh), sets
   `EndTime = StartTime + time_limit` and shows the time limit and best times in the scores table.
3. Players who finished or gave up are started again with `Race::Start`. The round only ends with
   the time limit (or when an admin forces it).
4. At the end the round end carries every race of the round. The mode counts the best one of
   every player (`CountedRace::Best`), awards points by it and ends the map.

Points exist so the standings and round results rank players like the other modes do. By
default the best of N finishers gets N points, so the points keep the order of the times. Equal
best times go by the checkpoints of those races (see [No ties](#no-ties)).

While the round runs, the live round shows the best times so far with the points of their rank.
With `live-standings` in place of `standings`, players follow the times of the map rather than the
points of the match, which the scores table shows with the points of the map so far.

## ReverseCup

A port of the community `TM_ReverseCup` script with the same settings and rules:

- The players who start a race before the first round counts take part. They show up in the
  standings with their starting points from their first race on, so the scores table lists them
  during the first round already. Once a round counted, everyone else cannot spawn anymore. A
  round counts once it takes points from someone, a map ending before does not close the
  registration.
- A match needs more participants than `number_of_winners`, otherwise nobody could lose. Until
  then rounds do not count, players can still join, a map ending does not end the match and
  `info` shows `Waiting for players, 2 / 3`. A single participant plays alone until eliminated.
- Every participant starts with `starting_points` and loses points by finish position. The
  repartition depends on the players left (`complex_points_repartition`, otherwise
  `points_repartition`). While more players are left than it has values, every eliminated player
  removes its first value (`fast_forward_points_repartition`). Giving up costs `dnf_points_loss`.
- A player who runs out of points is in last chance (or eliminated with `disable_last_chance`).
  A player in last chance is eliminated by losing the most points of the round. Players eliminated
  in the same round get the last ranks of the players left in the order of the race. With
  `last_chance_dnf_mode: "only_least_checkpoints"` only the players in last chance with the fewest
  checkpoints lose points for giving up.
- Eliminated players get `SetCanSpawn(false)` and a chat message. The match ends once
  `number_of_winners` players are left (a single participant plays until eliminated).
- A round only counts for `rounds_per_map` if someone lost points. Maps change until the match
  is over.
- Lost points are the negative round points of the standings. Players in the match are
  `playing`: with points, or in last chance with 0 points and the label `Last Chance`. Eliminated
  players keep the rank they were eliminated with. The remaining players get the label `Winner`
  when the match ends.

Differences to the original:

- The participants are the players who start a race before the first round counts, not the
  players on the server when the first map starts. Everyone else in the scores cannot spawn anymore from then on
  and shows up as `Spectator` like in the original. Someone joining later can race the round
  they joined in, which does not count for them.
- The original skips a round that would put everyone in last chance anyway. The mode does that
  right after the previous round, so the round is not started at all.
- Participants who did not start in a round (for example because they left) always lose the dnf
  points. The checkpoints of `only_least_checkpoints` are counted over the race, not the lap.
- Players eliminated in the same round share a rank in the original. Here their race decides, like
  every other tie (see [No ties](#no-ties)).
- The original waits for `S_NbOfPlayers` players before it starts. Here a match starts with more
  participants than winners.
- Not ported: the live ranking, dossard colors, the podium and big messages. Warmup is the
  modescript's.

## Knockout

A port of the community `TM_MultiLivesKnockout` script, which gives the players of Nadeo's
`TM_Knockout_Online` lives. With one life, the default, it is the original Knockout with its
settings and rules:

- Rounds have one try. The last players of every round lose a life until one player is left, who
  wins. A player who loses their last life is eliminated. Everyone without a finish loses a life
  as well, even beyond the losses of the round. If that would eliminate everyone left, the player
  who got the furthest keeps their last life and wins.
- Every participant starts with `lives` lives. One player loses a life per round, plus one for
  every milestone of `extra_losses` still ahead, in any order. `above_players_left` counts the
  players left: the default `[4, 16, 16]` (the original's `S_EliminatedPlayersNbRanks`) takes a
  life from 4 players per round above 16 players, from 2 above 4 players and from 1 from there on.
  `above_lives_left` counts the lives the players left have together, `before_round` the rounds
  of the match: `[8, 16]` takes a life from 3 players per round before round 8, from 2 before
  round 16 and from 1 from there on. These are the `S_EliminationMode`s 0, 1 and 2 of the multi
  lives script. One player always stays.
- The first `rounds_without_elimination` rounds of the match take no lives. The players who start
  a race before the first round that takes lives ended take part. They show up in the standings
  from their first race on. Everyone else cannot spawn anymore from then on and shows up as
  `Spectator`.
- The race orders the players without ties (see [No ties](#no-ties)), which decides who loses a
  life.
- Eliminated players get `SetCanSpawn(false)`, a chat message and the last ranks of the players
  left, in the order of the race. Players eliminated in the same round get different ranks like in
  the originals.
- Maps change after `rounds_per_map` rounds (no limit by default) until the match is over.
- The points of a player are the lives they have left, a lost life is `-1` in the round. The round
  is placed in the order of the race. Players in the match are `playing`, ranked by their lives and
  then the order of their last race, so nobody shares a position. Players who joined since the last
  round have no position yet and the host lists them by name. With one life players in the match
  are labeled with the time of their last race like in the scores table of the original, with more
  lives with hearts for their lives (text above 5 lives) like in the multi lives script, the last
  life with a negative tone. Eliminated players are labeled `K.O.`, the last player `Winner`.
- `info` shows the round that runs or comes next, the players left and how many lose a life in
  it. With one life it also estimates the rounds of the match like the original, e.g.
  `Round 2 / 22, 64 left, 4 K.O.`. Lives make the match too unpredictable for that:
  `Round 2, 64 left, 4 lose a life`.
- The rounds of the match are `rounds_played` of the standings, which the host counts.

Differences to the originals:

- The participants are the players who start a race before the first round that takes lives
  ended, not every player on the server. As long as nobody takes part, players can join.
- Invalid rounds, e.g. forced to end, do not count, like in the multi lives script. The original
  Knockout counts them, so such a round can use up a round without elimination.
- If everyone left would be eliminated, the originals eliminate everyone and rank the player who
  got the furthest first. The mode keeps that player in the match as the winner, the ranks are the
  same.
- The milestones count in any order, the originals expect them sorted.
- Not ported: the live ranking, the display of the eliminated players, dossard colors, the
  podium, big messages, the `Trackmania.Knockout.Elimination` and `Trackmania.Knockout.LostLife`
  callbacks, `S_MatchName` and `S_AlternativeMatchInfosPosition` of the multi lives script and
  `S_MatchPosition` of the Cup of the Day. Warmup is the modescript's.

## Endurance

A long race on a map with laps, the player who collects the most checkpoints wins. The race is the
match.

- With infinite laps (without `laps`), the race is a time attack round of `time_limit_ms` with
  infinite laps: nobody finishes, so nobody starts again, and the time limit ends it. Players who
  join during the race start at the start line.
- With `laps`, it is a round of one try over that many laps. It ends once everyone finished or the
  `finish_timeout` after the first finish ran out.
- Nobody can give up, respawning at a checkpoint stays possible.
- Players count the checkpoints of every race of the round, e.g. also of the race before they left
  and came back. Equal ones go to whoever got there first: the race times at their last checkpoints
  added up, then the checkpoints before of their last race from the latest backwards, then the
  account, like every other tie (see [No ties](#no-ties)).
- The round shows live: places, the checkpoints as points, the time and the lap as a label
  (`Lap 3 / 50`, `Lap 12` with infinite laps, `Finished` after the last lap). A config for an
  endurance race selects `live-standings` in place of `standings`.
- Once the race ended, its order is the result of the match: positions, the checkpoints as points
  and `Winner` for the first. A race that does not count, e.g. after a pause, is driven again.

Limits:

- A number of laps needs a map with laps, on other maps the finish ends the race after one lap. With
  infinite laps on a map without laps, players start again after every finish, which counts as a
  lap, so the time limit still decides.
- A number of laps with a time limit on top would need a time limit for rounds of one try, which
  the modescript does not have yet.
- The default `standings` and `scores-table` show the checkpoints as the points of the match and of
  the round and no laps. A scores table for endurance would show the race like `live-standings`.

## TMWT 2v2

`tmwt-2v2-v1` follows the rules of Nadeo's script of the Trackmania World Tour (version 1.1.0 of
March 2025): two teams of two race rounds, and the order in which the teams finish gives the
points of the round. `A` is the team of the first finisher:

| Finishers by team | Result | Points |
|---|---|---|
| A A B B, A A B, A A, A | Ace | 3 – 0 |
| A B A B, A B A, A B | Victory | 2 – 1 |
| A B B A, A B B | Draw | 1 – 1 |
| nobody | | 0 – 0 |

- Places come from the races like in every mode, so nobody ties. A player who does not finish is
  simply not in the order.
- A team wins the map once it has at least `map_points_limit` points (10) and more than the other
  team. Level at the limit, the map goes on in overtime, the teams show the label `Overtime`.
- The team which won the map gets a match point, the first team with `match_points_limit` (4,
  best of seven) wins the match, also when the limit got lowered during the match.
- Rounds which do not count, e.g. forced ones, give no points. Nobody gives up, players respawn at
  their last checkpoint. `finish_timeout` is the one of the other modes. Pick and ban is not part
  of the first version, the playlist plays in order.
- The chat tells every round: `Ace for Red`, `Victory for Blue`, `Draw`.
- Players get the points of their team in the rounds they finished, so the standings of the
  players show who scored. The teams rank by match points, then by the points on the map,
  finally by team.

The teams come from the entrants of the match (see [Netvars](#netvars)). The simulation plays two
teams of two (`Simulator::teams`) and checks every round against the table above.

## Costs

The host measures every call into a mode (`Driver::stats()`, by kind: `init`, every event,
`live-round`, `check-settings`, `change-settings`):

- what the call cost, for engines which count it: the operations a script ran, the same on every
  machine, so it shows how far a call stays below its budget (`tm_mode_driver_script::BUDGET`, 2
  million operations). Built-in modes run without a budget and cost nothing an engine counts;
- the wall clock time of building the arguments (e.g. the races of a round), of the call itself
  and of publishing afterwards;
- the most racers and checkpoints a call got.

The stats are no part of what a replay rebuilds. The simulation reports of scripts show the most
every kind of call cost, and every simulation of a script fails when a call costs more than a tenth
of its budget.

`cargo run --release -p tm-mode-driver-runner --bin bench [scenario ...]` simulates a full server
of 120 players for every mode with its default settings and prints the stats, and how long
replaying the match takes. The endurance race lasts `BENCH_ENDURANCE_MINUTES` (120 by default) with
infinite laps on a map with laps of 40 seconds. `rounds-script` plays the match of `rounds` with
the mode as a script. On a cloud machine:

| Scenario | Most expensive call | Host time of it | Cost (of the budget) | Replay of the match |
|---|---|---|---|---|
| Rounds, 5 rounds | `round-end` | 0.4 ms | | 0.07 s |
| Rounds as a script, the same match | `round-end` | 0.8 ms | 5.1k (0.26 %) | 0.12 s |
| TimeAttack, a map of 5 minutes | `live-round`, 3048 checkpoints | 2.2 ms | | 0.08 s |
| ReverseCup, 34 rounds | `round-end` | 0.3 ms | | 0.17 s |
| Knockout, 15 rounds | `round-end` | 0.3 ms | | 0.08 s |
| Endurance, 2 hours | `live-round`, 82445 checkpoints | 1.9 ms | | 2.5 s |

- A script costs two to three times a built-in mode and stays below a millisecond for a round end
  of a full server, with a quarter of a percent of its budget. Most of it is not the script: the
  ranking and the order of the race are functions of the driver the script calls.
- A race start of a script costs about 40 µs instead of 4 µs: the host hands it what it knows about
  every player of the standings, whether the script asks or not.
- A live round of a full server late in a two hour endurance race takes about 0.15 ms on average.
  The 6618 live rounds of the race took less than a second of calls and 1.1 s of publishing,
  together far less than the time between two of them.
- Replaying the whole race, like a bridge that resumes, takes 2.5 s with every live round.

## Engines

A mode is a `ModeInstance` of the SDK, whatever runs its rules:

```rust
trait ModeInstance {
    fn name(&self) -> String;  // shown above the standings
    fn reloadable_settings(&self) -> Vec<String>;
    fn step(&mut self, host: &dyn Host, standings: &Standings, event: Event) -> Result<Decision, ModeFault>;
    fn live_round(&mut self, host: &dyn Host, standings: &Standings, races: &RoundEnd) -> Result<Vec<Entry>, ModeFault>;
    fn check_settings(&mut self, settings: &str) -> Result<Result<(), String>, ModeFault>;
    fn change_settings(&mut self, settings: &str) -> Result<Result<(), String>, ModeFault>;
    fn last_cost(&self) -> Option<u64>;  // for engines with a budget
    fn budget(&self) -> Option<u64>;
}
```

A `ModeSource` starts one for a match with its json settings. There are two:

| Source | Modes | Limits |
|---|---|---|
| `Native<M>` | A `Mode` of the SDK compiled into the driver, the built-in ones (`tm_mode_driver_builtin::builtin(name)`). | None, they are our code. A panic becomes a fault instead of taking the driver down. |
| `ScriptMode` | A Rhai script, see [Script modes](#script-modes). | A budget of operations per call, limits on the sizes of its values and no way to reach anything outside of the match. |

- A `ModeFault` is a mode failing in a way it cannot recover from: a script out of its budget or
  with an error, a built-in mode panicking. The driver is poisoned, nothing reaches the mode
  anymore, and the modescript shows that it waits. Rejected settings are no fault.
- The types of the SDK (`Standings`, `Event`, `Command`, ...) are plain Rust, the same for every
  engine. The host converts commands of a mode into the ones of `tm-server-types` with exhaustive
  matches, so both sides have to stay in sync.
- A driver is not `Send`: it stays on the thread that started it, e.g. a task of a current thread
  runtime, like in the runner. One owner per match also keeps the order of its inputs.

How it was decided:

| Option | Verdict |
|---|---|
| Every mode a WASM module in `wasmtime` (the first version) | Sandboxed and fast, but a toolchain for every mode (a wasm target, an own profile, `wasm-opt`), a registry of modules pinned by hash, and the runtime cannot run inside of a SpacetimeDB module. Nobody could write a mode without a Rust toolchain. |
| Every mode a script | One language, but the built-in modes and their tests are Rust already, and scripts only fail when they run. |
| **Built-in modes compiled in, modes of competitions as scripts, behind one trait** | Chosen. The built-in modes stay typed and tested Rust, a competition writes a mode in the editor of the web UI in the language of its leaderboard scripts, and the source is stored as text. |

Both kinds are held to the same simulations: the rounds mode exists as a script too
(`tm-mode-driver/modes/rounds/rounds.rhai`) and has to play the matches of the built-in mode move
for move (see [Simulation Testing](./dev_driver_simulation.md)).

## Host

- `Driver::start(mode, settings, limits)` starts a mode for a match. `Driver::handles(&Event)`
  tells the runner (later the bridge) which callbacks matter. `Driver::apply(&DriverInput)` (or
  `Driver::handle(&Event)` for a callback) returns a `DriverReply` with the commands for the
  server and the round result for the manager. Replies to holds end with `Continue(seq)`.
  `Driver::standings()`, `Driver::round()` and `Driver::users()` return what the host publishes,
  with accounts and the index of every player.
- `Driver::replay` rebuilds a driver from the inputs it got before.
- Time only comes from events, so a mode replays identically from its recorded inputs.

## SDK and built-in modes

- `tm-mode-driver-sdk`: the types every engine shares, the `Mode` trait for built-in modes (a mode
  names its `Settings` type and the SDK parses the json of the config into it, empty settings are
  `{}`, lists the settings that can change during a match in `RELOADABLE` and places the live
  round in `live_round`), helpers on the standings (`join`, `award`, `round_entry`, `rank`,
  `place_round`, `placed`, `crown_leaders`, `in_match`, `block_others`), `RoundEnd::racer`,
  `RoundEnd::taking_part` and `CountedRace` for the race that counts, `race_order` for the order
  of a round without ties, the `Host` a mode asks (`user`, `name`, `map_count`), `ordinal` for
  chat messages and shared `settings`. `testing::Harness` runs a mode with the lifecycle of the
  host for unit tests, with the teams of `Harness::teams`, `Harness::change_settings` and `Harness::live_round` included.
  `testing::assert_reloadable_settings_exist` makes sure `RELOADABLE` only names settings.
- `tm-mode-driver/modes/rounds`: Rounds (points repartition, rounds per map, maps per match, points
  limit, finish timeout).
- `tm-mode-driver/modes/time-attack`: TimeAttack (time limit, maps per match, points by rank).
- `tm-mode-driver/modes/reverse-cup`: ReverseCup (see [ReverseCup](#reversecup)).
- `tm-mode-driver/modes/knockout`: Knockout with lives (see [Knockout](#knockout)).
- `tm-mode-driver/modes/endurance`: Endurance (see [Endurance](#endurance)).
- `tm-mode-driver/modes/tmwt-2v2`: TMWT 2v2 (see [TMWT 2v2](#tmwt-2v2)).
- `tm-mode-driver-builtin`: the built-in modes by the version a config selects them with
  (`builtin(BuiltInMode)`), and `supported()`, the names a bridge reports to the manager.
- `tm-mode-driver-sim`: simulates whole matches of a mode against a fake server and runs logs of
  inputs with the same checks. Every version of a mode tests its rules with it in
  `tests/simulation_v<version>` (see
  [Simulation Testing](./dev_driver_simulation.md)). The integration tests of `tm-mode-driver` test
  the host, with the rounds mode as the mode and the callbacks of `tm_mode_driver_sim::events`.

## Versions

A built-in mode never changes how it plays once it is released. A change of rules is a new
version, which is a mode of its own: `BuiltInMode::RoundsV2` next to `RoundsV1`, in
`tm_mode_rounds::v2` next to `v1`, with its own simulations in `tests/simulation_v2`. Both stay
compiled into the driver, the bridge and the manager.

- **Matches keep their version.** A config names the version it plays, so a match plays the rules
  it was configured with across any number of deployments.
- **Only new configs need the latest.** A config which names a superseded version is refused when
  it is created, changed, attached to a match or copied from a template. Matches which have it
  already keep playing it.
- **Released versions are frozen.** `tm-mode-driver-builtin/released.txt` lists a hash of the
  report of every snapshot of every version. A test fails when one changes, also when the change
  comes from the host or the SDK, which every version shares. New snapshots are listed with
  `RELEASE_SNAPSHOTS=1 cargo test -p tm-mode-driver-builtin released`, which never changes a
  listed hash.
- **A bridge plays what it reports.** After it logged in, a bridge reports the versions it plays
  by name (`rounds-v1`). The pool only gives a driver match to a server whose bridge plays its
  version, a server assigned by hand has to play it as well. Without such a server the match
  waits in the start failures of its competition with the reason and starts once an updated
  bridge reports the version. A bridge which logs in again reports again, it may be another
  version. Names the manager does not know, e.g. from a newer bridge, are ignored.

## Script modes

A competition writes a mode of its own as a Rhai script (`tm-mode-driver-script`), with the
language and the limits of its leaderboard scripts: whole numbers only, no clock, no randomness,
no modules. A script defines functions the driver calls, everything else of it is ignored:

```rhai
fn name() { "Sprint" }
// The settings with their defaults. Settings not listed here are rejected.
fn defaults() { #{ points: [3, 2, 1], rounds: 5 } }
// The settings which can change during a match, none without it.
fn reloadable() { ["points"] }
// Throws to reject settings the defaults cannot tell apart from valid ones.
fn validate(settings) { if settings.rounds < 1 { throw "rounds has to be 1 at least"; } }

// Changes the standings and returns the commands for the server.
fn step(cx, standings, event) {
    if event.kind == "round_end" && !event.round.invalid {
        let points = cx.settings.points;
        for (account, place) in race_order(event.round.finishers("last"), event.round, "last") {
            standings.award(account, if place < points.len() { points[place] } else { 0 });
        }
        standings.rounds_on_map += 1;
        standings.rank(event.round, "last");
        standings.place_round(event.round, "last");
        if standings.rounds_on_map >= cx.settings.rounds { return [end_match()]; }
    }
    []
}
```

Only `step` is required. `live_round(cx, standings, round)` returns the round as it stands while
it runs.

- **Settings:** the json of a match on top of `defaults()`. A setting the script does not declare
  is rejected, and a given value has to be of the kind of its default (a default of `()` takes
  anything, `validate` checks those). New settings during a match may only change what
  `reloadable()` lists.
- **`standings`** are the ones of the match, changed in place: `join`, `award`, `set_score`,
  `set_status`, `set_position`, `set_label`, `clear_label`, `rank`, `place_round`, `placed`,
  `crown_leaders`, `block_others`, the lists `entries`, `round`, `participants()`, `in_match()`,
  and `info`, `rounds_on_map`, `rounds_played`, `maps_played`. In `live_round` they are a copy.
- **`event`** has its `kind` (`match_start`, `map_start`, `round_start`, `race_start`,
  `round_end`, `map_end`, `match_end`, `settings_changed`, `ui_action`), the `account_id` of a
  race start or a UI action, the `layer`, `ui_event` and `args` of a UI action and the `round` of
  a round end: `invalid`, `racers` (with their `races`: `checkpoints`, `finished`,
  `laps`, `time`), `present`, `racer(account)`, `finishers(race)`, `taking_part(standings)`.
- **`cx`** has the `settings`, `map_count`, `name(account)`, `user(account)`,
  `maps_per_match(setting)` and `log(text)`.
- **Commands** are made with `single_attempt(timeout)`, `time_attack(ms)`,
  `race_rules(laps, respawn)`, `can_spawn(account, bool)`, `end_map()`, `end_match()`,
  `next_map(index)`, `net_state(text)`, `chat(text)` and the values for the manialinks
  `ui_data(key, value)`, `team_ui_data(team, key, value)` and `player_ui_data(account, key, value)`.
- **Ties** are broken by the driver: `rank`, `place_round`, `placed` and `race_order` use the one
  rule of [No ties](#no-ties). The race that counts is `"last"` or `"best"`.
- A script keeps nothing between calls. Every call gets its budget, and what a script gets wrong,
  a typo in a setting, a status that does not exist, a value that is no command, is a fault.
- What scripts can use is part of competitions like the steps of leaderboards: it must never
  change its meaning, new functions are added next to the old ones.

`ScriptMode::new(source)` tells why a script cannot be a mode, e.g. for whoever saves it. Before a
competition relies on a script, the simulator can play it: `Simulator::new(name, script)` runs the
same matches, faults and checks as for the built-in modes.

## Configuration

Without the bridge, the runner loads a mode by its name, a built-in one like
`rounds-v1` or `rounds` for its latest version, or by the path of a `.rhai` script, with settings as inline json or a json file (see
[Next steps](#next-steps)).

For the integration the config of a match already has
`ModeSettingsV2::Driver(Driver { mode, settings, decision_timeout, ui })`, which selects
the driver script. `mode` is the version of the mode (`DriverMode::BuiltIn(BuiltInMode::RoundsV1)`,
see [Versions](#versions)), `settings` is the json it starts with and
`ui` is what players see (see [Layers](#layers)), e.g. `live-standings`, `my-standing` and
`scores-table` for an endurance race or `team-score-header` and `team-standings` for TMWT. The manager is
going to store the scripts of a competition next to its leaderboard scripts, and a match keeps the
source it started with.

Settings of the rounds mode (every field is optional):

```json
{
  "points_repartition": [10, 6, 4, 3, 2, 1],
  "rounds_per_map": 5,
  "maps_per_match": null,
  "points_limit": 0,
  "finish_timeout": "automatic"
}
```

`finish_timeout` is `"automatic"`, `"disabled"` or `{ "milliseconds": 5000 }`. Without
`maps_per_match` (or with `null`) the match plays the playlist once, `0` means no limit.

Settings of the time attack mode (every field is optional):

```json
{
  "time_limit_ms": 300000,
  "maps_per_match": null,
  "points_repartition": []
}
```

Settings of the reverse cup mode (every field is optional, these are the defaults of the original):

```json
{
  "starting_points": 100,
  "points_repartition": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
  "complex_points_repartition": {"2": [4, 8], "3": [2, 6, 9], "4": [0, 4, 7, 10], "5": [0, 4, 7, 10, 13]},
  "fast_forward_points_repartition": true,
  "dnf_points_loss": 20,
  "disable_last_chance": false,
  "last_chance_dnf_mode": "all_players",
  "allow_fast_forward_rounds": true,
  "number_of_winners": 1,
  "rounds_per_map": 5,
  "finish_timeout": "automatic"
}
```

A key of `complex_points_repartition` can list several player counts, e.g. `"4,5"`.
`last_chance_dnf_mode` is `"all_players"` or `"only_least_checkpoints"`.

Settings of the knockout mode (every field is optional, these are the defaults of the original
Knockout):

```json
{
  "lives": 1,
  "rounds_without_elimination": 1,
  "extra_losses": {"above_players_left": [4, 16, 16]},
  "rounds_per_map": 0,
  "finish_timeout": {"milliseconds": 5000}
}
```

Settings of the endurance mode (every field is optional):

```json
{
  "laps": null,
  "time_limit_ms": 3600000,
  "finish_timeout": "automatic"
}
```

Without `laps` (or with `null`) the race has infinite laps and ends with `time_limit_ms`, with a
number of laps it ends once everyone finished or the `finish_timeout` ran out.

`extra_losses` is `{"above_players_left": [...]}`, `{"above_lives_left": [...]}` or
`{"before_round": [...]}`. `rounds_per_map` 0 means no limit. The Cup of the Day eliminates with
`"extra_losses": {"above_players_left": [8, 16, 16]}` (4 players per round above 16 players, 2
above 8 and 1 from there on), the Cup of the Week on Black tracks with `[16]`. The multi lives
script starts with `"lives": 3`.

## Phases

0. ✅ Typed boundary in `tm-server-types` and the controller.
1. ✅ Generic modescript (not run on a server yet).
2. ✅ `tm-mode-driver` host, SDK and the Rounds mode with tests.
3. ✅ Bridge integration behind `ModeSettingsV2::Driver`. Not run on a server yet.
4. ✅ Database integration: the records of the driver, the replay for the scores, round results
   and laps, a `TmMode` for driver matches. Later: a bridge which restarts replays the log of its
   match, the scripts of competitions and the source a match started with, team commands.
5. Port the remaining modes: ✅ TimeAttack, ✅ ReverseCup, ✅ Knockout, Cup. Check parity with
   recorded matches. New ones: ✅ Endurance.
6. More manialinks on top of the standings (✅ live rounds, manialinks of the modes); remove the
   legacy script swapping.
7. ✅ Modes of competitions as scripts. Later: an editor with a dry run in the web UI, which plays
   a script in the simulator before a match relies on it.

## Next steps

1. **Run the modescript and the manialink on a real server.** The runner in
   `tm-mode-driver/runner` does that without the bridge and the manager: it installs the
   modescript, shows the manialinks and drives the server with a built-in mode or a script
   (`load <mode> [settings]`, `reload`, `settings <settings>`, `maps [map ...]`,
   `manialinks [name ...]`, `script`, `next`, `pause`, `resume`).

   ```sh
   TM_SERVER_URL=127.0.0.1:5000 cargo run -p tm-mode-driver-runner -- reverse-cup '{"starting_points": 10}'
   TM_SERVER_URL=127.0.0.1:5000 cargo run -p tm-mode-driver-runner -- tm-mode-driver/modes/rounds/rounds.rhai
   ```

   The runner compiles and its parts are tested, but it has not driven a server since it moved off
   the WASM runtime.

   Check:
   - The script compiles. `ServerShutdownRequested` and the raw `UIManager.UILayerCreate` API
     are not used by any script we checked.
   - Holds block and continue as expected, and a missing driver shows the waiting message.
   - Every waypoint carries the race times of all checkpoints so far (`curracecheckpoints`), the
     finish included, because their count is how far a player got and the last one of a finish
     is its race time. Players already on the server when the mode loads show up with their
     names.
   - `NextMap` sent during the round end hold ends the map once the hold continues.
   - Time attack rounds start players again after a finish or give up and stop at the time limit.
   - The warmup of the config runs before the first round of every map with the warmup UI of
     the game, a duration of -1 gives every player one try, and eliminated players can not warm
     up.
   - The script parses what the host publishes with `fromjson` and writes the typed netvars,
     including the maps by index (`Text[Integer]`, `Integer[Integer]`), the manialinks read them,
     `LocalUser.WebServicesUserId` matches the account ids and their positions do not cover
     Nadeo's UI. How much a live round of a full server costs on the network.
   - The scores table key opens `scores-table` instead of Nadeo's table, also for spectators, it
     opens by itself for 3 seconds after every round and on the podium, and Nadeo's table comes
     back with a config without it.
   - The mouse wheel scrolls the scores table (`ScrollMax` of `Frame_Rows`), club tags show up
     and clicking a player as a spectator switches the camera to them.
   - A config change between driver modes applies the new round format on the next map.
   - The playlist runs in order: `SetNextMapIdent` sent while a map runs picks the map after it,
     and a new match starts with the first map of the playlist.
   - The `StartLine` and `WayPoint` callbacks arrive, so round ends know every race and how far
     it got.
   - `SetCanSpawn(false)` keeps eliminated players and spectators from spawning, also on the
     next map, and chat messages of the mode show up.
   - The standings manialink shows the labels of players in last chance and of the winners, and
     the status of eliminated players.
   - The race times and hearts a knockout shows as labels fit into the status cells of the
     manialinks, and the hearts (icons of the game font) render in `GameFontBlack`.
   - The race rules on a map with laps: `Race::SetLapsSettings` sets the laps of the race, also
     after the map loaded and between rounds, infinite laps never finish it, `S_ForceLapsNb` of
     the config applies when the mode leaves the laps to it, `Race::SetRespawnBehaviour` with
     never give up stops give ups but keeps respawns, a mode wins over `S_RespawnBehaviour`, and
     the base script does not set them back during the round. The waypoints
     carry `isendlap` and `checkpointinlap`, so the laps count.
   - The live round reaches the manialinks about once a second, e.g. of an endurance race
     (`load endurance {"time_limit_ms": 600000}` on a map with laps, then
     `manialinks live-standings scores-table`): `live-standings` shows it with the laps, the times
     and `Live`, and the round points of `standings` change while it runs. On the second map of a
     time attack match `live-standings` shows the column of the match points with a wider header.
   - What players do in manialinks: `OnLayerCustomEvent` of a layer of the driver arrives in
     `UIManager.PendingEvents` with `CustomEventLayer`, the ready check counts and starts the match,
     `Net_Driver_MyData` reaches only its player and `Net_Driver_Data` everyone.
2. **A bridge which restarts during a driver match** replays the log of the match from the manager
   and goes on with `Resumed` and `Players`. Until then it starts the driver over with the next
   config, which starts a new session and the scores of the match over.

## Risks

- `TrackmaniaRoundsBase` ships in the game's title pack and can change with game updates. Keep the
  script small.
- Netvars cost bandwidth. They are typed, the players only go out when they change, the standings
  and the round when they change, the live round at most once a second, and the round history
  stays with the host and the manager. Whether the game sends a whole array or only what changed in
  it is unknown, a full server needs a check.
- Replaying a match asks for every live round again. Two hours of an endurance race with 120
  players replay in about 2.5 seconds (see [Costs](#costs)). Longer races or slower machines could
  ask only for the last live round while replaying.
- A script only fails when it runs. Compiling it catches syntax, the settings are checked against
  its defaults, everything else shows in a simulation or in a match, where a fault stops the mode.
  Scripts should not go into a match before the simulator played them.
- What scripts can use is a promise to every competition which has one. It is small on purpose
  and only grows.
- Built-in modes have no budget. A bug which loops forever blocks the thread of its driver, the
  simulations are what keeps that from shipping.
