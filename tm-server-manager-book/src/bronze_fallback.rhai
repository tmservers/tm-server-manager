fn step(cx, entries) {
    // Set true when a Player Registration node also feeds this leaderboard.
    let registered_only = false;
    let maps = cx.monitored_map_ids();
    if maps.len() != 25 { throw "Expected 25 monitored maps"; }

    let bronze = #{};
    let baseline = 0;
    for map_id in maps {
        let medal = cx.map_info(map_id).bronze_time;
        if medal <= 0 { throw "Missing bronze time"; }
        bronze[map_id.to_string()] = medal;
        baseline += medal;
    }

    let standings = [];
    for group in entries.group_by(|e| e.participant) {
        let row = cx.standing(group.key);
        row.time = baseline;
        let registered = false;
        let seen = #{};
        for e in group.entries {
            if e.node.kind == "Registration" {
                registered = true;
                continue;
            }
            let key = e.map_id.to_string();
            if key in seen { throw "Duplicate player/map"; }
            seen[key] = true;
            row.time += e.time - bronze[key];
        }
        if !registered_only || registered { standings.push(row); }
    }
    standings.sort_by_key(|s| s.time).renumbered()
}
