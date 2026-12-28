//! When to try a failed replay upload again. No Tauri and no network in here,
//! so the rules can be tested on any machine: `rustc --test src/retry.rs`.

use std::time::Duration;

/// How one upload attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The server took it: scored, or a normal "not a tournament match".
    Done,
    /// Offline, a timeout, a server hiccup or a locked file. Worth another go.
    Failed,
    /// The server read it and said no. Sending it again can't change that.
    Refused,
}

/// A replay that has gone unsent this long belongs to a finished event.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(24 * 3600);
/// Failures before the player is told. One or two are usually a short drop.
pub const TELL_PLAYER_AT: u32 = 3;
/// 422 is "could not parse", which a passing database error also produces, so
/// it gets a few goes and no more.
const MAX_UNREADABLE: u32 = 3;

/// The wait after the nth failure in a row.
pub fn delay_after(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 30,
        2 => 60,
        3 => 120,
        4 => 300,
        _ => 600,
    })
}

/// What an HTTP error status means for this file, given how often it has
/// already failed.
pub fn outcome_for_status(code: u16, failures: u32) -> Outcome {
    match code {
        408 | 425 | 429 | 500..=599 => Outcome::Failed,
        422 if failures + 1 < MAX_UNREADABLE => Outcome::Failed,
        _ => Outcome::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_but_never_more_than_ten_minutes() {
        let waits: Vec<u64> = (1..8).map(|n| delay_after(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 300, 600, 600, 600]);
    }

    #[test]
    fn retries_what_can_pass_and_drops_what_cannot() {
        for code in [408, 429, 500, 502, 503, 504] {
            assert_eq!(outcome_for_status(code, 50), Outcome::Failed);
        }
        for code in [400, 403, 404, 413] {
            assert_eq!(outcome_for_status(code, 0), Outcome::Refused);
        }
    }

    #[test]
    fn unreadable_file_gets_three_goes() {
        assert_eq!(outcome_for_status(422, 0), Outcome::Failed);
        assert_eq!(outcome_for_status(422, 1), Outcome::Failed);
        assert_eq!(outcome_for_status(422, 2), Outcome::Refused);
    }
}
