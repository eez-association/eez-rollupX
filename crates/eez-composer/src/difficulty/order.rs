//! Difficult cross-chain transactions sort after easier ones without crossing
//! a sender's nonce order: each transaction inherits the highest score of its
//! own chain's lower nonces, then a stable sort keeps equal keys in place.

use std::collections::HashMap;

use alloy_primitives::Address;

use crate::Direction;

/// Reorder `items` so larger effective scores come last. `chain` returns the
/// `(sender, direction, nonce)` identity and `score` the recorded difficulty.
pub fn order_by_difficulty<T>(
    items: &mut Vec<T>,
    chain: impl Fn(&T) -> (Address, Direction, u64),
    score: impl Fn(&T) -> u32,
) -> bool {
    let scores: Vec<u32> = items.iter().map(&score).collect();
    if scores.iter().all(|score| *score == 0) {
        return false;
    }
    let mut chains: HashMap<(Address, Direction), Vec<(u64, usize)>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let (sender, direction, nonce) = chain(item);
        chains
            .entry((sender, direction))
            .or_default()
            .push((nonce, index));
    }
    let mut keys = scores.clone();
    for members in chains.values_mut() {
        members.sort_unstable();
        let mut running = 0;
        let mut position = 0;
        while position < members.len() {
            // Replacements share a nonce; give them the same inherited key.
            let nonce = members[position].0;
            let end = members[position..]
                .iter()
                .position(|(other, _)| *other != nonce)
                .map_or(members.len(), |offset| position + offset);
            for (_, index) in &members[position..end] {
                running = running.max(scores[*index]);
            }
            for (_, index) in &members[position..end] {
                keys[*index] = running;
            }
            position = end;
        }
    }
    let before: Vec<usize> = (0..items.len()).collect();
    let mut keyed: Vec<(u32, usize, T)> = keys
        .into_iter()
        .zip(before.iter().copied())
        .zip(items.drain(..))
        .map(|((key, index), item)| (key, index, item))
        .collect();
    keyed.sort_by_key(|(key, _, _)| *key);
    let changed = keyed
        .iter()
        .zip(&before)
        .any(|((_, index, _), original)| index != original);
    items.extend(keyed.into_iter().map(|(_, _, item)| item));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    type Item = (&'static str, u8, u64, u32);

    fn order(items: &[Item]) -> Vec<&'static str> {
        let mut items = items.to_vec();
        order_by_difficulty(
            &mut items,
            |(_, sender, nonce, _)| (Address::repeat_byte(*sender), Direction::Inbound, *nonce),
            |(_, _, _, score)| *score,
        );
        items.into_iter().map(|(name, ..)| name).collect()
    }

    #[test]
    fn difficult_last_and_stable_for_equal_scores() {
        assert_eq!(
            order(&[
                ("a", 1, 0, 2),
                ("b", 2, 0, 0),
                ("c", 3, 0, 1),
                ("d", 4, 0, 0)
            ]),
            vec!["b", "d", "c", "a"]
        );
        let unchanged = [("a", 1, 0, 0), ("b", 2, 0, 0), ("c", 3, 0, 0)];
        assert_eq!(order(&unchanged), vec!["a", "b", "c"]);
        let mut items = unchanged.to_vec();
        assert!(!order_by_difficulty(
            &mut items,
            |(_, sender, nonce, _)| (Address::repeat_byte(*sender), Direction::Inbound, *nonce),
            |(_, _, _, score)| *score,
        ));
    }

    #[test]
    fn nonce_order_is_preserved_within_a_sender_chain() {
        // Sender 1's easy nonce 1 must stay after its difficult nonce 0.
        assert_eq!(
            order(&[
                ("1/0", 1, 0, 3),
                ("1/1", 1, 1, 0),
                ("2/0", 2, 0, 1),
                ("3/0", 3, 0, 0)
            ]),
            vec!["3/0", "2/0", "1/0", "1/1"]
        );
        // A difficult later nonce moves only itself and its successors.
        assert_eq!(
            order(&[
                ("1/0", 1, 0, 0),
                ("1/1", 1, 1, 2),
                ("1/2", 1, 2, 0),
                ("2/0", 2, 0, 0)
            ]),
            vec!["1/0", "2/0", "1/1", "1/2"]
        );
    }

    #[test]
    fn directions_are_independent_chains() {
        let mut items = vec![
            (Direction::Inbound, 0u64, 5u32),
            (Direction::Outbound, 0, 0),
            (Direction::Outbound, 1, 0),
        ];
        order_by_difficulty(
            &mut items,
            |(direction, nonce, _)| (Address::ZERO, *direction, *nonce),
            |(_, _, score)| *score,
        );
        assert_eq!(items[2].0, Direction::Inbound);
        assert_eq!(items[0].1, 0);
        assert_eq!(items[1].1, 1);
    }
}
