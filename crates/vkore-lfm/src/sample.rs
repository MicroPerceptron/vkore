//! Choosing the next token.

use std::collections::HashSet;

/// How many of the newest tokens are held against being repeated.
const RECENT: usize = 64;
const PENALTY: f32 = 1.1;

/// The best-scoring token, after scoring down recent ones. Deterministic.
pub fn next(scores: &[f32], seen: &[u32]) -> u32 {
    let recent: HashSet<u32> = seen[seen.len().saturating_sub(RECENT)..]
        .iter()
        .copied()
        .collect();
    let mut best = (0, f32::NEG_INFINITY);
    for (id, score) in scores.iter().enumerate() {
        let mut score = *score;
        if recent.contains(&(id as u32)) {
            score = if score > 0.0 {
                score / PENALTY
            } else {
                score * PENALTY
            };
        }
        if score > best.1 {
            best = (id as u32, score);
        }
    }
    best.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recent_token_must_win_by_the_penalty() {
        assert_eq!(next(&[1.0, 2.0, 1.9], &[]), 1);
        assert_eq!(next(&[1.0, 2.0, 1.9], &[1]), 2);
        assert_eq!(next(&[-2.0, -1.0, -1.05], &[1]), 2);
        assert_eq!(next(&[f32::NAN, 0.0], &[]), 1);
    }
}
