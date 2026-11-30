//! The line under the entry: the model's message, or while the PIN waits,
//! how long it has left, counted down a second at a time. The count runs
//! to the wait's own seconds, each step at the next whole second left;
//! the wait's end is [`unlock`](crate::unlock)'s to act on.

use std::time::{Duration, Instant};

use mecha_wayland::mechanix_widgets::prelude::TextContextExt;
use mecha_wayland::prelude::*;

use super::{LockView, State, Tone};

/// The countdown's timer, stopped until a wait shows.
pub(super) fn add_countdown(s: &mut Spawner<'_, LockView>) -> TimerId {
    s.add_timeout(Duration::from_secs(1), |ctx, _| sync(ctx))
}

/// The line as the model has it, and the countdown's next step.
pub(super) fn sync(ctx: &mut Context<'_, LockView>) {
    let (note, countdown, m) = {
        let v = ctx.me();
        (v.parts.note, v.countdown, v.shown.clone())
    };
    let now = Instant::now();
    let until = match m.state {
        State::Held { until } => until,
        _ => None,
    };
    let (text, tone) = match (m.state, &m.message) {
        (State::Held { .. }, _) => (
            match until {
                Some(until) => {
                    format!("Too many attempts. Try again in {}.", time_left(until, now))
                }
                None => "Too many attempts.".into(),
            },
            Tone::Plain,
        ),
        (_, Some(n)) => (n.text.clone(), n.tone),
        (_, None) => (String::new(), Tone::Plain),
    };
    let mut t = ctx.at(note).unwrap();
    t.set_text(text);
    t.set_color(match tone {
        Tone::Plain => ColorRole::OnSurfaceVariant,
        Tone::Error => ColorRole::Error,
        Tone::Accent => ColorRole::Primary,
    });
    match until.map(|u| u.saturating_duration_since(now)) {
        Some(left) if !left.is_zero() => {
            ctx.start_timer_for(countdown, to_whole_second(left));
        }
        _ => {
            ctx.cancel_timer(countdown);
        }
    }
}

/// How long until `left` is a whole number of seconds: a second, when it
/// is one already.
fn to_whole_second(left: Duration) -> Duration {
    match left.subsec_nanos() {
        0 => Duration::from_secs(1),
        n => Duration::from_nanos(n.into()),
    }
}

/// What is left until `until`: `45 seconds` up to a minute, then whole
/// minutes; rounded up.
fn time_left(until: Instant, now: Instant) -> String {
    let d = until.saturating_duration_since(now);
    let s = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    let (n, unit) = if s <= 60 {
        (s, "second")
    } else {
        (s.div_ceil(60), "minute")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_read_in_seconds_then_minutes() {
        let now = Instant::now();
        let at = |ms| time_left(now + Duration::from_millis(ms), now);
        assert_eq!(at(60_000), "60 seconds");
        assert_eq!(at(1), "1 second");
        assert_eq!(at(60_001), "2 minutes");
        assert_eq!(at(582_000), "10 minutes");
        assert_eq!(at(0), "0 seconds");
    }

    #[test]
    fn the_count_steps_on_the_waits_own_seconds() {
        assert_eq!(
            to_whole_second(Duration::from_millis(59_250)),
            Duration::from_millis(250)
        );
        assert_eq!(
            to_whole_second(Duration::from_secs(59)),
            Duration::from_secs(1)
        );
    }
}
