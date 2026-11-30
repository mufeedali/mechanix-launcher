//! The lock screen's PIN, kept where the user can't read it.
//!
//! A PIN is short: whoever can read its hash tries every PIN offline in
//! seconds, and whoever can write its attempt count resets it. So neither
//! lives with the user. `mechanix-pin-helper`, setuid to the system user
//! `mechanix-pin`, is the one thing that reads or writes them, in
//! `/var/lib/mechanix-pin` (0700): per user, `<uid>.pin`, the PIN's Argon2id
//! hash and its length, and `<uid>.attempts`, the failures and any wait.
//! This crate is the callers' side: the commands, their answers and where
//! the helper is. The helper is the `mechanix-pin-helper` package.
//!
//! - `status [user]`: one line on stdout, a [`Status`].
//! - `verify [user]`: the PIN on stdin; the answer is the exit code, an
//!   [`Exit`].
//! - `set <user>`, `unset <user>`: root only; `set` reads the PIN on stdin.
//!
//! A caller other than root names only itself, or no one. `pam_mechanix_pin`
//! runs `status` and `verify` for PAM; the lock screen runs `status` to show
//! the attempts left and the wait.
//!
//! # Attempts
//!
//! [`ATTEMPTS`] tries a round. A round used up starts a wait, longer each
//! round (`WAITS`, in the helper); a right PIN ends it all. A try counts
//! before the PIN is checked, so killing the helper or cutting the power
//! mid-check doesn't take it back. The waits run on `CLOCK_BOOTTIME`,
//! never the wall clock, and a reboot restarts one rather than ending it.
//!
//! # Installing
//!
//! `packaging/nfpm` is the recipe: `nfpm.yaml` for the files and
//! `postinstall.sh` for the user, the state directory and the setuid bit.
//! Without the setuid bit the helper refuses to run ([`Exit::NotSetUp`]): the
//! PIN is unavailable, and nothing unlocks with it.

use std::time::Duration;

/// Where the helper is installed: `MECHANIX_PIN_HELPER` at build time, or
/// the default.
pub const HELPER: &str = match option_env!("MECHANIX_PIN_HELPER") {
    Some(path) => path,
    None => "/usr/libexec/mechanix-pin-helper",
};

/// Tries a round.
pub const ATTEMPTS: u32 = 3;

/// The PIN's state, as `status` prints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// A PIN is set.
    pub set: bool,
    /// How many digits the PIN has, 4 or 6; 0 when none is set.
    pub digits: u8,
    /// Tries left this round: none while a wait runs.
    pub attempts_left: u32,
    /// What is left of the wait; zero when none runs.
    pub wait: Duration,
}

impl Status {
    /// One line, without its newline: `set=1 digits=4 left=2 wait_ms=0`.
    pub fn encode(&self) -> String {
        format!(
            "set={} digits={} left={} wait_ms={}",
            u8::from(self.set),
            self.digits,
            self.attempts_left,
            self.wait.as_millis()
        )
    }

    /// The line `encode` makes; `None` for anything else, a length that
    /// doesn't go with `set` included.
    pub fn parse(line: &str) -> Option<Status> {
        let mut fields = line.trim_end().split(' ');
        let mut field = |key: &str| {
            fields
                .next()?
                .strip_prefix(key)?
                .strip_prefix('=')
                .map(str::to_owned)
        };
        let set = match field("set")?.as_str() {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let digits = match (set, field("digits")?.as_str()) {
            (false, "0") => 0,
            (true, "4") => 4,
            (true, "6") => 6,
            _ => return None,
        };
        let attempts_left = field("left")?.parse().ok()?;
        let wait = Duration::from_millis(field("wait_ms")?.parse().ok()?);
        if fields.next().is_some() {
            return None;
        }
        Some(Status {
            set,
            digits,
            attempts_left,
            wait,
        })
    }

    /// A wait runs: no PIN is checked until it ends.
    pub fn waiting(&self) -> bool {
        !self.wait.is_zero()
    }
}

/// The helper's exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    /// The right PIN; or done, for the other commands.
    Ok = 0,
    /// The wrong PIN. It counted.
    Wrong = 1,
    /// A wait runs: nothing was checked, and nothing counted.
    Wait = 2,
    /// No PIN is set.
    NotSet = 3,
    /// The helper isn't installed setuid to `mechanix-pin`.
    NotSetUp = 4,
    /// Anything else: bad arguments, storage, a PIN `set` refused.
    Error = 5,
}

impl Exit {
    const ALL: [Exit; 6] = [
        Exit::Ok,
        Exit::Wrong,
        Exit::Wait,
        Exit::NotSet,
        Exit::NotSetUp,
        Exit::Error,
    ];

    /// The exit for a process's exit code.
    pub fn from_code(code: i32) -> Option<Exit> {
        usize::try_from(code)
            .ok()
            .and_then(|i| Exit::ALL.get(i))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_round_trips() {
        for s in [
            Status {
                set: true,
                digits: 4,
                attempts_left: 2,
                wait: Duration::ZERO,
            },
            Status {
                set: false,
                digits: 0,
                attempts_left: 3,
                wait: Duration::ZERO,
            },
            Status {
                set: true,
                digits: 6,
                attempts_left: 0,
                wait: Duration::from_millis(59_250),
            },
        ] {
            assert_eq!(Status::parse(&s.encode()), Some(s));
            assert_eq!(Status::parse(&format!("{}\n", s.encode())), Some(s));
        }
        assert_eq!(
            Status::parse("set=1 digits=6 left=3 wait_ms=0").map(|s| s.digits),
            Some(6)
        );
    }

    #[test]
    fn junk_is_no_status() {
        for line in [
            "",
            "set=2 digits=4 left=1 wait_ms=0",
            "set=1 digits=4 left=x wait_ms=0",
            "digits=4 set=1 left=1 wait_ms=0",
            "set=1 digits=4 left=1 wait_ms=0 more=1",
            "set=1 digits=4 left=1",
            "set=1 left=1 wait_ms=0",
            "set=1 digits=5 left=1 wait_ms=0",
            "set=1 digits=0 left=1 wait_ms=0",
            "set=0 digits=4 left=3 wait_ms=0",
        ] {
            assert_eq!(Status::parse(line), None, "{line:?}");
        }
    }

    #[test]
    fn exit_codes_map_back() {
        for e in Exit::ALL {
            assert_eq!(Exit::from_code(e as i32), Some(e));
        }
        assert_eq!(Exit::from_code(101), None);
        assert_eq!(Exit::from_code(-1), None);
    }
}
