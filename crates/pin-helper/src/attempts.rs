//! A user's failed tries and any wait: what `<uid>.attempts` holds.

use std::time::Duration;

use mechanix_pin::{ATTEMPTS, Status};

/// The wait after each round used up, in order; the last repeats.
pub const WAITS: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(10 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(60 * 60),
];

/// When it is: `CLOCK_BOOTTIME`, which the wall clock doesn't move, and
/// the boot it counts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Now {
    pub boot: String,
    pub ms: u64,
}

/// A wait running: until `until_ms` in boot `boot`. Its length follows
/// from the rounds used up, so it isn't kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    pub boot: String,
    pub until_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attempts {
    /// Wrong tries this round.
    pub fails: u32,
    /// Rounds used up since the last right PIN.
    pub rounds: u32,
    pub wait: Option<Wait>,
}

impl Attempts {
    /// How long the wait after `rounds` rounds used up lasts, in ms.
    fn wait_ms(rounds: u32) -> u64 {
        let i = (rounds as usize).clamp(1, WAITS.len()) - 1;
        u64::try_from(WAITS[i].as_millis()).unwrap_or(u64::MAX)
    }

    /// Bring the state up to `now`: a wait from another boot restarts in
    /// this one, whole, and a wait that has run out ends, with a new
    /// round. True if anything changed, to be saved.
    pub fn catch_up(&mut self, now: &Now) -> bool {
        let len_ms = Self::wait_ms(self.rounds);
        let Some(w) = &mut self.wait else {
            return false;
        };
        if w.boot != now.boot {
            w.boot.clone_from(&now.boot);
            w.until_ms = now.ms.saturating_add(len_ms);
            return true;
        }
        if now.ms >= w.until_ms {
            // The round's tries were zeroed when the wait started.
            self.wait = None;
            return true;
        }
        false
    }

    /// What is left of the wait at `now`.
    pub fn remaining(&self, now: &Now) -> Duration {
        self.wait
            .as_ref()
            .filter(|w| w.boot == now.boot)
            .map_or(Duration::ZERO, |w| {
                Duration::from_millis(w.until_ms.saturating_sub(now.ms))
            })
    }

    /// One more wrong try. The round's last starts its wait.
    pub fn fail(&mut self, now: &Now) {
        self.fails += 1;
        if self.fails < ATTEMPTS {
            return;
        }
        self.fails = 0;
        self.rounds = self.rounds.saturating_add(1);
        self.wait = Some(Wait {
            boot: now.boot.clone(),
            until_ms: now.ms.saturating_add(Self::wait_ms(self.rounds)),
        });
    }

    /// The status at `now`, caught up, for a PIN of `digits` digits: 0 for
    /// none set.
    pub fn status(&self, digits: u8, now: &Now) -> Status {
        let wait = self.remaining(now);
        Status {
            set: digits != 0,
            digits,
            attempts_left: if wait.is_zero() {
                ATTEMPTS.saturating_sub(self.fails)
            } else {
                0
            },
            wait,
        }
    }

    pub fn encode(&self) -> String {
        let mut out = format!("fails={}\nrounds={}\n", self.fails, self.rounds);
        if let Some(w) = &self.wait {
            out += &format!("boot={}\nuntil_ms={}\n", w.boot, w.until_ms);
        }
        out
    }

    /// What `encode` wrote. Anything else is `None`: the caller treats a
    /// file it can't read as broken, never as no failures.
    pub fn decode(text: &str) -> Option<Attempts> {
        let mut a = Attempts::default();
        let (mut boot, mut until_ms) = (None, None);
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key {
                "fails" => a.fails = value.parse().ok()?,
                "rounds" => a.rounds = value.parse().ok()?,
                "boot" => boot = Some(value.to_owned()),
                "until_ms" => until_ms = Some(value.parse().ok()?),
                _ => return None,
            }
        }
        a.wait = match (boot, until_ms) {
            (Some(boot), Some(until_ms)) => Some(Wait { boot, until_ms }),
            (None, None) => None,
            _ => return None,
        };
        Some(a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(boot: &str, s: u64) -> Now {
        Now {
            boot: boot.into(),
            ms: s * 1000,
        }
    }

    #[test]
    fn a_round_ends_in_a_wait() {
        let mut a = Attempts::default();
        let now = at("a", 100);
        assert_eq!(a.status(4, &now).attempts_left, 3);
        a.fail(&now);
        assert_eq!(a.status(4, &now).attempts_left, 2);
        a.fail(&now);
        assert_eq!(a.status(4, &now).attempts_left, 1);
        a.fail(&now);
        let s = a.status(4, &now);
        assert_eq!((s.attempts_left, s.wait), (0, Duration::from_secs(60)));
        assert!(s.waiting());
    }

    #[test]
    fn the_status_carries_the_length() {
        let a = Attempts::default();
        let now = at("a", 0);
        assert_eq!((a.status(6, &now).set, a.status(6, &now).digits), (true, 6));
        assert_eq!(
            (a.status(0, &now).set, a.status(0, &now).digits),
            (false, 0)
        );
    }

    #[test]
    fn a_wait_ends_with_a_new_round() {
        let mut a = Attempts::default();
        for _ in 0..3 {
            a.fail(&at("a", 0));
        }
        assert!(!a.catch_up(&at("a", 59)));
        assert_eq!(a.remaining(&at("a", 59)), Duration::from_secs(1));
        assert!(a.catch_up(&at("a", 60)));
        let s = a.status(4, &at("a", 60));
        assert_eq!((s.attempts_left, s.wait), (3, Duration::ZERO));
        assert_eq!(a.rounds, 1);
    }

    #[test]
    fn waits_grow_then_repeat() {
        let mut a = Attempts::default();
        let mut t = 0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            for _ in 0..3 {
                a.fail(&at("a", t));
            }
            let w = a.remaining(&at("a", t));
            waits.push(w);
            t += w.as_secs();
            a.catch_up(&at("a", t));
        }
        let mins = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(
            waits,
            [mins(1), mins(10), mins(30), mins(60), mins(60), mins(60)]
        );
    }

    #[test]
    fn a_reboot_restarts_the_wait() {
        let mut a = Attempts::default();
        for _ in 0..3 {
            a.fail(&at("a", 500));
        }
        // Rebooted 50 s in: a new boot's clock starts low.
        let after = at("b", 5);
        assert_eq!(a.remaining(&after), Duration::ZERO, "not yet caught up");
        assert!(a.catch_up(&after));
        assert_eq!(a.remaining(&after), Duration::from_secs(60));
        assert_eq!(a.status(4, &after).attempts_left, 0);
    }

    #[test]
    fn a_reboot_restarts_a_later_wait_at_its_length() {
        let mut a = Attempts::default();
        for _ in 0..6 {
            a.fail(&at("a", 0));
        }
        assert!(a.catch_up(&at("b", 5)));
        assert_eq!(a.remaining(&at("b", 5)), Duration::from_secs(10 * 60));
    }

    #[test]
    fn the_count_survives_a_reboot() {
        let mut a = Attempts::default();
        a.fail(&at("a", 1));
        a.fail(&at("a", 2));
        let saved = Attempts::decode(&a.encode()).unwrap();
        assert!(!a.clone().catch_up(&at("b", 1)));
        assert_eq!(saved.status(4, &at("b", 1)).attempts_left, 1);
    }

    #[test]
    fn encoding_round_trips() {
        let mut a = Attempts::default();
        assert_eq!(Attempts::decode(&a.encode()), Some(a.clone()));
        for _ in 0..4 {
            a.fail(&at("4f1c", 7));
        }
        assert_eq!(Attempts::decode(&a.encode()), Some(a));
    }

    #[test]
    fn a_damaged_file_does_not_decode() {
        for text in [
            "fails=x\n",
            "fails=1\nrounds=0\nboot=a\n",
            "fails=1\nwhat=2\n",
            "fails\n",
        ] {
            assert_eq!(Attempts::decode(text), None, "{text:?}");
        }
    }
}
