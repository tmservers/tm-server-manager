use spacetimedb::SpacetimeType;

use crate::{
    competition::node::NodeHandle,
    pipeline::{
        LbEntry, LbKey, LbParams, LbScopeKey, LbStep,
        combinators::LbRows,
        context::LbContext,
        error::LbError,
        shape::{LbShape, check_scope},
    },
};

/// Superseded by [`LbFilterSettingsV2`].
#[derive(Debug, SpacetimeType, Clone, Copy)]
pub(crate) struct LbFilterSettings {
    kind: LbFilterKind,
    param: LbParams,
    filter: LbFilterIdent,
    fallback: LbFilterFallback,
}

#[derive(Debug, SpacetimeType, Clone, Copy)]
enum LbFilterKind {
    //Maps,
    Rounds,
    // Actions // TODO we should be able to inspect the actions of the player.
    Matches,
}

/// Keeps the best entries of every user.
#[derive(Debug, SpacetimeType, Clone)]
pub(crate) struct LbFilterSettingsV2 {
    /// The entries of every group are filtered on their own, e.g. the best rounds on every map.
    pub(crate) scope: Vec<LbKey>,
    pub(crate) param: LbParams,
    pub(crate) filter: LbFilterIdent,
    pub(crate) fallback: LbFilterFallback,
}

#[derive(Debug, SpacetimeType, Clone, Copy)]
pub(crate) enum LbFilterIdent {
    Best(u16),
}

#[derive(Debug, SpacetimeType, Clone, Copy)]
pub(crate) enum LbFilterFallback {
    /// Missing entries count as the worst ones, never better than an entry of the group:
    /// no points or the fewest anyone got, the last place or a worse one than anyone got and no time.
    Worst,
    /// How [`LbFilterFallback::Worst`] padded before it took the entries of the group into account:
    /// 0 points also where points can be lost and the number of participants as the place.
    /// Leaderboards which filtered before keep it, so what they show does not change.
    WorstV1,
}

impl LbStep for LbFilterSettingsV2 {
    fn apply(&self, _cx: &LbContext, entries: Vec<LbEntry>) -> Result<Vec<LbEntry>, LbError> {
        Ok(self.evaluate(entries))
    }

    fn check(&self, _origin: NodeHandle, input: LbShape) -> Result<LbShape, LbError> {
        check_scope(&self.scope, &input)?;
        Ok(input)
    }
}

impl LbFilterSettingsV2 {
    /// Keeps the best `n` entries of every participant in every group of the scope.
    #[cfg(test)]
    pub(in crate::pipeline) fn best(scope: Vec<LbKey>, param: LbParams, n: u16) -> Self {
        LbFilterSettingsV2 {
            scope,
            param,
            filter: LbFilterIdent::Best(n),
            fallback: LbFilterFallback::Worst,
        }
    }

    fn evaluate(&self, leaderboard: Vec<LbEntry>) -> Vec<LbEntry> {
        leaderboard
            .group_by(|e| LbScopeKey::of(&self.scope, e))
            .map(|_, entries| self.filter_group(entries))
            .flatten()
    }

    fn filter_group(&self, leaderboard: Vec<LbEntry>) -> Vec<LbEntry> {
        //TODO valiidate that the sort does all edge cases.
        // Where points can be lost no points would be better than what was played.
        let worst_score = leaderboard
            .iter()
            .map(|e| e.score)
            .min()
            .unwrap_or(0)
            .min(0);
        // Places can come from a bigger leaderboard than the group.
        let worst_position = leaderboard.iter().map(|e| e.position).max().unwrap_or(0);
        let users = leaderboard.group_by(|e| e.participant());

        let Some(max) = users.max_len() else {
            // This case is only hit when nobody is even there so it is safe to just return nothing.
            return Vec::new();
        };
        let max = max as u16;
        let user_count = users.len();

        users
            .map(|_, rows| {
                let mut rows = rows.sorted_by_key(|e| self.param.key(e));

                match self.filter {
                    LbFilterIdent::Best(n) => {
                        rows.truncate(n as usize);
                        // Padding takes everything identifying the worst entry so it stays in the same leaderboard and group.
                        let Some(&worst) = rows.last() else {
                            return rows;
                        };
                        let padding_position = match self.fallback {
                            LbFilterFallback::Worst => worst_position.max(user_count as u32),
                            LbFilterFallback::WorstV1 => user_count as u32,
                        };
                        let padding = || {
                            let mut padding =
                                LbEntry::new(worst.user_id, worst.kind, 0, worst.get_node())
                                    .set_round(worst.round)
                                    .set_map(worst.map_id);
                            padding.position = padding_position;
                            padding.team_id = worst.team_id;
                            padding
                        };
                        if rows.len() < (n as usize) {
                            // if we have played less rounds than the best n we take the current row count.
                            let needed = if n > max { max } else { n };
                            let missing = needed - rows.len() as u16;
                            let padding_score = match self.fallback {
                                LbFilterFallback::Worst => worst_score,
                                LbFilterFallback::WorstV1 => 0,
                            };
                            match self.param {
                                LbParams::Score => {
                                    for _ in 0..missing {
                                        rows.push(padding().set_score(padding_score));
                                    }
                                }
                                // The padding has no time, so it counts as not driven.
                                LbParams::Time | LbParams::Position => {
                                    for _ in 0..missing {
                                        rows.push(padding());
                                    }
                                }
                            }
                        }
                    }
                };
                rows
            })
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        LbEntryKind,
        test_util::{MATCH, round, round_in},
    };

    #[test]
    fn keeps_the_best_rounds_and_pads_missing_ones_with_zero() {
        let filtered = LbFilterSettingsV2 {
            scope: Vec::new(),
            param: LbParams::Score,
            filter: LbFilterIdent::Best(2),
            fallback: LbFilterFallback::Worst,
        }
        .evaluate(vec![
            round(1, 1, 5, 0),
            round(2, 1, 4, 0),
            round(1, 2, 9, 0),
            round(1, 3, 7, 0),
        ]);

        let rows: Vec<(u32, i32)> = filtered.iter().map(|e| (e.user_id, e.score)).collect();
        assert_eq!(rows, vec![(1, 9), (1, 7), (2, 4), (2, 0)]);

        // The padding stays in the leaderboard of the user and is placed behind everyone.
        let padding = filtered[3];
        assert_eq!(padding.kind, LbEntryKind::Round);
        assert_eq!(padding.get_node(), MATCH);
        assert_eq!(padding.position, 2);
    }

    #[test]
    fn missing_times_are_padded_as_not_driven() {
        let filtered = LbFilterSettingsV2 {
            scope: Vec::new(),
            param: LbParams::Time,
            filter: LbFilterIdent::Best(2),
            fallback: LbFilterFallback::Worst,
        }
        .evaluate(vec![
            round(1, 1, 0, 5000),
            round(1, 2, 0, 4000),
            round(2, 1, 0, 4500),
        ]);

        let rows: Vec<(u32, i32)> = filtered.iter().map(|e| (e.user_id, e.time)).collect();
        assert_eq!(rows, vec![(1, 4000), (1, 5000), (2, 4500), (2, i32::MIN)]);
        assert_eq!(LbParams::time_key(filtered[3].time), i32::MAX);
    }

    #[test]
    fn pads_only_up_to_the_most_rounds_anyone_played() {
        let filtered = LbFilterSettingsV2 {
            scope: Vec::new(),
            param: LbParams::Score,
            filter: LbFilterIdent::Best(5),
            fallback: LbFilterFallback::Worst,
        }
        .evaluate(vec![
            round(1, 1, 5, 0),
            round(1, 2, 3, 0),
            round(2, 1, 4, 0),
        ]);

        let rows: Vec<(u32, i32)> = filtered.iter().map(|e| (e.user_id, e.score)).collect();
        assert_eq!(rows, vec![(1, 5), (1, 3), (2, 4), (2, 0)]);
    }

    #[test]
    fn a_map_scope_filters_and_pads_the_rounds_of_every_map_on_its_own() {
        let filtered = LbFilterSettingsV2 {
            scope: vec![LbKey::Map],
            param: LbParams::Score,
            filter: LbFilterIdent::Best(2),
            fallback: LbFilterFallback::Worst,
        }
        .evaluate(vec![
            round(1, 1, 5, 0).set_map(7),
            round(1, 2, 3, 0).set_map(8),
            round(2, 3, 4, 0).set_map(7),
            round(1, 4, 9, 0).set_map(7),
        ]);

        // Only map 7 has a player with two rounds, so only there the missing round gets padded.
        let rows: Vec<(u32, u32, i32)> = filtered
            .iter()
            .map(|e| (e.map_id, e.user_id, e.score))
            .collect();
        assert_eq!(
            rows,
            vec![(7, 1, 9), (7, 1, 5), (7, 2, 4), (7, 2, 0), (8, 1, 3)]
        );
    }

    /// Keeps the best two entries of every participant, padding the missing ones with the fallback.
    fn best_two(
        scope: Vec<LbKey>,
        param: LbParams,
        fallback: LbFilterFallback,
    ) -> LbFilterSettingsV2 {
        LbFilterSettingsV2 {
            scope,
            param,
            filter: LbFilterIdent::Best(2),
            fallback,
        }
    }

    fn placed(user_id: u32, number: u16, position: u16) -> LbEntry {
        let mut entry = round(user_id, number, 0, 0);
        entry.position = position.into();
        entry
    }

    #[test]
    fn a_missing_entry_is_never_better_than_losing_points() {
        // Points can be lost, e.g. in a reverse cup, so no points would beat playing.
        let filtered =
            best_two(Vec::new(), LbParams::Score, LbFilterFallback::Worst).evaluate(vec![
                round(1, 1, -5, 0),
                round(2, 1, -1, 0),
                round(2, 2, -2, 0),
            ]);

        let rows: Vec<(u32, i32)> = filtered.iter().map(|e| (e.user_id, e.score)).collect();
        assert_eq!(rows, vec![(1, -5), (1, -5), (2, -1), (2, -2)]);
    }

    #[test]
    fn a_missing_entry_is_never_placed_better_than_a_place_somebody_got() {
        // The places come from the whole match, the group only has two participants.
        let filtered = best_two(Vec::new(), LbParams::Position, LbFilterFallback::Worst)
            .evaluate(vec![placed(1, 1, 5), placed(2, 1, 1), placed(2, 2, 3)]);

        let rows: Vec<(u32, u32)> = filtered.iter().map(|e| (e.user_id, e.position)).collect();
        assert_eq!(rows, vec![(1, 5), (1, 5), (2, 1), (2, 3)]);
    }

    #[test]
    fn a_missing_entry_stays_in_the_round_it_is_missing_from() {
        let other = NodeHandle::MatchV1(2);
        // Round 3 of two matches, player 2 played both of them.
        let filtered = best_two(vec![LbKey::Round], LbParams::Score, LbFilterFallback::Worst)
            .evaluate(vec![
                round(1, 3, 5, 0),
                round(2, 3, 4, 0),
                round_in(other, 2, 3, 2, 0),
            ]);

        let rows: Vec<(u32, u16)> = filtered.iter().map(|e| (e.user_id, e.round)).collect();
        assert_eq!(rows, vec![(1, 3), (1, 3), (2, 3), (2, 3)]);
    }
}

#[cfg(test)]
impl LbFilterSettingsV2 {
    /// Any filter, for property tests.
    pub(in crate::pipeline) fn strategy() -> impl proptest::strategy::Strategy<Value = Self> {
        use crate::pipeline::test_util::{params, scope};
        use proptest::prelude::*;
        (scope(), params(), 1..=4u16)
            .prop_map(|(scope, param, n)| LbFilterSettingsV2::best(scope, param, n))
    }
}
