//! The unlock conversation: which method runs, what it asked, what was
//! typed, and what the view shows of it. One [`Unlock`] a lock: the lock
//! makes it afresh (see [`start`]).
//!
//! The typed method's [`Attempt`] goes through its [`Phase`]s: started,
//! asked, its answer checked, refused for a while after a wrong one, or,
//! the PIN only, held until its wait is over. The PIN's wait is timed here
//! from its status, which is read again when it ends; the view only counts
//! it down.

use std::time::{Duration, Instant};

use mecha_wayland::prelude::*;
use mechanix_pin::Status;
use services::PrepareForSleep;

use crate::auth::{self, AuthEvent, FromWorker, Method, Outcome};
use crate::lock;
use crate::pin_status::{self, PinStatusRead};
use crate::screen_power::ScreenPowered;
use crate::view::{Entry, Notice, State, Tone, ViewModel};

/// The most digits a PIN has.
const MAX_PIN: usize = 6;

/// What the user did on the lock screen.
pub(crate) enum UserInput {
    Text(String),
    Backspace,
    Submit,
    /// Use this method instead.
    Switch(Method),
    /// A field's answer, sent as it stands.
    Answer(Secret),
    /// Show the input (from the glance screen).
    Expand,
    /// Back to the glance screen, dropping what was typed.
    Collapse,
}
impl Signal for UserInput {}

/// A question PAM asked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Prompt {
    /// Hidden as typed.
    secret: bool,
    text: String,
}

/// Where the typed method's attempt is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    /// Started; nothing asked yet. What is typed meanwhile waits for it.
    #[default]
    Starting,
    /// A question waits for its answer.
    Asked,
    /// The answer is out, being checked.
    Checking,
    /// The answer was wrong, and a failure delay runs before the next
    /// question.
    Refused,
    /// The PIN, refused before it asked anything: a wait runs. No worker,
    /// until the status says the wait is over. `waited`: the status showed
    /// the wait; held without one, the PIN is broken, not waiting.
    Held { waited: bool },
}

/// One run of the typed method, from its start to its outcome.
#[derive(Default)]
struct Attempt {
    method: Option<Method>,
    phase: Phase,
    /// The last question asked.
    prompt: Option<Prompt>,
    /// How many questions were asked.
    prompts: u32,
    /// The last answer was wrong: a failure delay said so, or the attempt
    /// before this one failed.
    wrong: bool,
    /// What PAM said during the attempt.
    note: Option<Notice>,
    /// The PIN typed so far, ASCII digits; or a password answered before
    /// anything asked for it. (The view's field holds a password as it is
    /// typed.) Kept until a prompt takes it.
    typed: Secret,
    /// What was typed was submitted: it goes as soon as it is asked for.
    submitted: bool,
}

impl Attempt {
    /// Keys are taken: nothing is out, nor held.
    fn typing(&self) -> bool {
        matches!(self.phase, Phase::Starting | Phase::Asked)
    }

    fn held(&self) -> bool {
        matches!(self.phase, Phase::Held { .. })
    }

    /// The method's own secret is asked for: its first question, a hidden
    /// one, or none yet. It stays so while its answer is checked.
    fn first_secret(&self) -> bool {
        self.prompts <= 1 && self.prompt.as_ref().is_none_or(|p| p.secret)
    }

    /// The PIN is typed on the numpad: the PIN method's first secret.
    /// Anything it asks after that goes in the field.
    fn on_numpad(&self) -> bool {
        self.method == Some(Method::Pin) && self.first_secret()
    }
}

/// The conversation since the lock went up.
#[derive(Default)]
pub(crate) struct Unlock {
    /// The methods configured, in order: the first available is offered
    /// first.
    methods: Vec<Method>,
    /// Methods found unavailable since the lock went up.
    unavailable: Vec<Method>,
    /// Methods that have asked something since the lock went up. Only
    /// these show: a later attempt with one shows its input from the start,
    /// a first one only once it asks.
    asked: Vec<Method>,
    /// The method chosen with [`UserInput::Switch`].
    preferred: Option<Method>,
    attempt: Attempt,
    /// The input shows; otherwise the glance screen: the time, and a swipe
    /// up to expand.
    expanded: bool,
    /// A method succeeded without asking anything (an account with no
    /// password): the lock opens with a swipe up.
    nothing_asked: bool,
    /// The PIN's status, and when it was read: its wait counts from then.
    /// None while a fresh one is awaited.
    pin: Option<(Status, Instant)>,
    /// How many digits the PIN has, as its status last said.
    pin_digits: Option<usize>,
    /// The PIN's wait just ended: its tries are back.
    pin_back: bool,
    /// The timeout at the end of the held PIN's wait.
    wait_ends: Option<Token>,
}
impl Resource for Unlock {}

impl Unlock {
    /// The lock opens with a swipe up: no method is configured, or one
    /// needs nothing typed.
    fn swipe_unlocks(&self) -> bool {
        self.methods.is_empty() || self.nothing_asked
    }

    /// The methods still worth trying, preferred first.
    fn candidates(&self) -> Vec<Method> {
        let mut methods: Vec<Method> = self
            .methods
            .iter()
            .copied()
            .filter(|m| !self.unavailable.contains(m))
            .collect();
        if let Some(i) = methods.iter().position(|m| Some(*m) == self.preferred) {
            methods[..=i].rotate_right(1);
        }
        methods
    }

    /// What was typed is a whole answer: every digit of the PIN, or a
    /// password.
    fn typed_whole(&self) -> bool {
        let typed = self.attempt.typed.len();
        if self.attempt.on_numpad() {
            Some(typed) == self.pin_digits
        } else {
            typed > 0
        }
    }

    /// When the held PIN's wait ends, once the status says.
    fn pin_until(&self) -> Option<Instant> {
        let (s, at) = self.pin.filter(|_| self.attempt.held())?;
        s.waiting().then(|| at + s.wait)
    }

    /// The line under the entry. Held, the view says why, and how long.
    fn message(&self, entry: Entry, caps_lock: bool) -> Option<Notice> {
        let a = &self.attempt;
        let pin = a.method == Some(Method::Pin);
        let tries = |n: u32| format!("{n} attempt{}", if n == 1 { "" } else { "s" });
        let (text, tone) = if a.held() {
            return None;
        } else if a.phase == Phase::Checking {
            ("Unlocking…".into(), Tone::Plain)
        } else if matches!(entry, Entry::Password { .. }) && caps_lock {
            ("Caps Lock is on".into(), Tone::Accent)
        } else if let Some(n) = a.note.as_ref().filter(|n| !n.text.is_empty()) {
            return Some(n.clone());
        } else if a.wrong && pin {
            let left = self.pin.map_or(0, |(s, _)| s.attempts_left);
            let text = if left > 0 {
                format!("Incorrect PIN. {} left.", tries(left))
            } else {
                "Incorrect PIN.".into()
            };
            (text, Tone::Error)
        } else if a.wrong {
            ("Incorrect password.".into(), Tone::Error)
        } else if self.pin_back && pin {
            let left = self
                .pin
                .map_or(mechanix_pin::ATTEMPTS, |(s, _)| s.attempts_left);
            (
                format!("You can enter your PIN again. {}.", tries(left)),
                Tone::Plain,
            )
        } else {
            return None;
        };
        Some(Notice { text, tone })
    }

    /// What the view shows of the conversation.
    pub(crate) fn model(&self, caps_lock: bool, keyboard: bool, auto_submit: bool) -> ViewModel {
        let a = &self.attempt;
        // A method shows once it has asked something: one that fails
        // without asking (no PIN set) never shows at all. The PIN held for
        // its wait shows: it is set. One switched to shows at once: its
        // stack can take a while to ask (pam_unix's `nullok` hashes an
        // empty password first), and what is typed meanwhile waits for it.
        let shown = a
            .method
            .filter(|m| self.asked.contains(m) || a.held() || self.preferred == Some(*m));
        let entry = match (shown, self.swipe_unlocks()) {
            (_, true) => Entry::Unlock,
            (Some(_), _) if a.on_numpad() => Entry::Pin,
            (Some(_), _) => Entry::Password {
                secret: a.prompt.as_ref().is_none_or(|p| p.secret),
            },
            (None, false) => Entry::None,
        };
        // The method's own secret is asked for by name, whatever PAM calls
        // it. Anything after it, PAM's words.
        let title = match (shown, &a.prompt) {
            (None, _) => None,
            (Some(_), _) if a.held() => Some("PIN disabled".into()),
            (Some(Method::Pin), _) if a.first_secret() => Some("Enter PIN".into()),
            (Some(Method::Password), _) if a.first_secret() => Some("Enter password".into()),
            (_, p) => p.as_ref().map(|p| p.text.clone()),
        };
        let state = match a.phase {
            Phase::Starting | Phase::Asked => State::Open { wrong: a.wrong },
            Phase::Checking => State::Checking,
            Phase::Refused => State::Refused,
            Phase::Held { .. } => State::Held {
                until: self.pin_until(),
            },
        };
        ViewModel {
            expanded: self.expanded,
            entry,
            title,
            typed: a.typed.len(),
            pin_digits: self.pin_digits.unwrap_or(0),
            message: self.message(entry, caps_lock),
            state,
            auto_submit,
            keyboard,
            switch: a
                .method
                .filter(|_| !self.swipe_unlocks())
                .and_then(|current| self.candidates().into_iter().find(|m| *m != current)),
        }
    }
}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<Unlock>()
        .system(on_auth)
        .system(on_input)
        .system(on_pin_status)
        .system(on_timeout)
        // Back to the glance screen with the screen off, for when it is
        // next on.
        .system(|app, e: &ScreenPowered| {
            if !e.0 {
                collapse(app);
            }
        })
        // Back from sleep: the wait went on in the helper's clock.
        .system(|app, e: &PrepareForSleep| {
            if !e.0 && app.resource::<Unlock>().attempt.held() {
                pin_status::fetch(app);
            }
        });
}

/// A fresh conversation with `methods`, for a lock just up: the PIN's
/// status asked for, and the first method started.
pub(crate) fn start(app: &mut App, methods: Vec<Method>) {
    let pin = methods.contains(&Method::Pin);
    replace(
        app,
        Unlock {
            methods,
            ..Unlock::default()
        },
    );
    if pin {
        pin_status::fetch(app);
    }
    next_attempt(app);
}

/// The lock came down: forget the conversation.
pub(crate) fn end(app: &mut App) {
    replace(app, Unlock::default());
}

/// Replace the conversation, calling off its wait's timeout.
fn replace(app: &mut App, new: Unlock) {
    let (mut u, mut ring) = app.query::<(ResMut<Unlock>, ResMut<Ring>)>();
    if let Some(t) = u.wait_ends {
        ring.abandon(t);
    }
    *u = new;
}

/// Start the best method left, ending the one before, or settle on a swipe
/// up to unlock or on nothing to type.
fn next_attempt(app: &mut App) {
    let (candidates, none_configured, before) = {
        let u = app.resource::<Unlock>();
        (u.candidates(), u.methods.is_empty(), u.attempt.method)
    };
    if let Some(m) = before {
        auth::cancel(app, m);
    }
    let mut started = None;
    for m in candidates {
        if auth::start(app, m) {
            started = Some(m);
            break;
        }
        app.resource_mut::<Unlock>().unavailable.push(m);
    }
    {
        let mut u = app.resource_mut::<Unlock>();
        // What was said about the last attempt stays until this one says
        // something; with nothing left to start, say so.
        let note = if started.is_none() && !none_configured {
            Some(Notice {
                text: "No way to unlock is set up".into(),
                tone: Tone::Error,
            })
        } else {
            u.attempt.note.take()
        };
        // A wrong answer is still news to the method that got it.
        let wrong = u.attempt.wrong && u.attempt.method == started;
        u.attempt = Attempt {
            method: started,
            note,
            wrong,
            typed: Secret::with_capacity(MAX_PIN),
            ..Attempt::default()
        };
    }
    lock::refresh(app);
}

/// The method, if a question of its waits for an answer; if so, the
/// answer is out from now on.
fn take_turn(app: &mut App) -> Option<Method> {
    let mut u = app.resource_mut::<Unlock>();
    if u.attempt.phase != Phase::Asked {
        return None;
    }
    let a = &mut u.attempt;
    a.phase = Phase::Checking;
    a.submitted = false;
    a.wrong = false;
    a.note = None;
    let method = a.method;
    u.pin_back = false;
    if method == Some(Method::Pin) {
        // Read again once this answer is checked.
        u.pin = None;
    }
    method
}

/// Answer the question with `answer`. Nothing while one is out or with
/// nothing asked.
fn send(app: &mut App, answer: &Secret) {
    if let Some(m) = take_turn(app) {
        auth::answer(app, m, answer.as_bytes());
    }
    lock::refresh(app);
}

/// Send what was typed. Kept while nothing asks for it.
fn send_typed(app: &mut App) {
    if let Some(m) = take_turn(app) {
        let typed = std::mem::replace(
            &mut app.resource_mut::<Unlock>().attempt.typed,
            Secret::with_capacity(MAX_PIN),
        );
        auth::answer(app, m, typed.as_bytes());
    }
    lock::refresh(app);
}

/// Back to the glance screen: what was typed goes.
fn collapse(app: &mut App) {
    {
        let mut u = app.resource_mut::<Unlock>();
        if !u.expanded {
            return;
        }
        u.expanded = false;
        u.attempt.typed = Secret::with_capacity(MAX_PIN);
        u.attempt.submitted = false;
    }
    lock::refresh(app);
}

/// The PIN's status came: its length, the tries left, and what becomes of
/// a PIN held for its wait. A wait shown is timed to its end; over, the
/// PIN starts again, its tries back. Held with no wait ever shown, it's
/// broken, and skipped until the next lock.
fn on_pin_status(app: &mut App, e: &PinStatusRead) {
    if !lock::is_locked(app) {
        return;
    }
    let (restart, wait) = {
        let mut guard = app.resource_mut::<Unlock>();
        let u = &mut *guard;
        u.pin = e.0.map(|s| (s, Instant::now()));
        if let Some(s) = e.0.filter(|s| s.set) {
            u.pin_digits = Some(s.digits.into());
        }
        let a = &mut u.attempt;
        match (a.phase, e.0) {
            (Phase::Held { .. }, Some(s)) if s.waiting() => {
                a.phase = Phase::Held { waited: true };
                (false, Some(s.wait))
            }
            (Phase::Held { waited: true }, Some(s)) if s.set => {
                u.pin_back = true;
                a.wrong = false;
                a.note = None;
                (true, None)
            }
            (Phase::Held { .. }, _) => {
                u.unavailable.push(Method::Pin);
                (true, None)
            }
            _ => (false, None),
        }
    };
    if let Some(wait) = wait {
        time_wait(app, wait);
    }
    if restart {
        next_attempt(app);
    } else {
        lock::refresh(app);
    }
}

/// Read the status again when the held PIN's wait, `wait` from now, ends.
fn time_wait(app: &mut App, wait: Duration) {
    let (mut u, mut ring) = app.query::<(ResMut<Unlock>, ResMut<Ring>)>();
    if let Some(t) = u.wait_ends.replace(ring.timeout(wait)) {
        ring.abandon(t);
    }
}

fn on_timeout(app: &mut App, e: &IoEvent) {
    {
        let (mut u, mut ring) = app.query::<(ResMut<Unlock>, ResMut<Ring>)>();
        if u.wait_ends != Some(e.token) {
            return;
        }
        u.wait_ends = None;
        ring.finish(e.token);
    }
    if app.resource::<Unlock>().attempt.held() {
        pin_status::fetch(app);
    }
}

/// Add what PAM said to `note`. faillock says two things in a row
/// (locked, and for how long): keep both.
fn add_note(note: &mut Option<Notice>, text: &str, error: bool) {
    let text = text.trim();
    let tone = |error| if error { Tone::Error } else { Tone::Plain };
    *note = Some(match note.take() {
        Some(n) if !n.text.is_empty() => Notice {
            text: format!("{} {text}", n.text),
            tone: tone(error || n.tone == Tone::Error),
        },
        _ => Notice {
            text: text.to_string(),
            tone: tone(error),
        },
    });
}

fn on_auth(app: &mut App, e: &AuthEvent) {
    if app.resource::<Unlock>().attempt.method != Some(e.method) {
        return;
    }
    if let FromWorker::Done(outcome) = e.message {
        finished(app, e.method, outcome);
        return;
    }
    let send_now = {
        let mut guard = app.resource_mut::<Unlock>();
        let u = &mut *guard;
        let a = &mut u.attempt;
        match &e.message {
            FromWorker::Prompt { secret, text } => {
                if !u.asked.contains(&e.method) {
                    u.asked.push(e.method);
                }
                a.prompt = Some(Prompt {
                    secret: *secret,
                    text: text.trim_end_matches([':', ' ']).to_string(),
                });
                a.prompts += 1;
                a.phase = Phase::Asked;
            }
            FromWorker::Info(text) => add_note(&mut a.note, text, false),
            FromWorker::Error(text) => add_note(&mut a.note, text, true),
            FromWorker::Delay => {
                a.phase = Phase::Refused;
                a.wrong = true;
            }
            FromWorker::Done(_) => unreachable!("handled above"),
        }
        // An answer submitted before it was asked for goes now.
        a.phase == Phase::Asked && a.submitted && u.typed_whole()
    };
    if send_now {
        send_typed(app);
    } else {
        lock::refresh(app);
    }
}

fn finished(app: &mut App, method: Method, outcome: Outcome) {
    let prompts = app.resource::<Unlock>().attempt.prompts;
    match outcome {
        Outcome::Success if prompts == 0 => {
            // Nothing was asked: there is no secret to wait for, but the
            // user still swipes, rather than the lock opening by itself.
            app.resource_mut::<Unlock>().nothing_asked = true;
            lock::refresh(app);
            return;
        }
        Outcome::Success => {
            lock::unlock(app);
            return;
        }
        Outcome::Wait if method == Method::Pin => {
            // It stays, held, until the status says the wait is over.
            app.resource_mut::<Unlock>().attempt.phase = Phase::Held { waited: false };
            pin_status::fetch(app);
            lock::refresh(app);
            return;
        }
        _ => {}
    }
    // A failure after a question answered it wrong: its conversation
    // waited on the answer.
    let answered = prompts > 0;
    {
        let mut guard = app.resource_mut::<Unlock>();
        let u = &mut *guard;
        if outcome == Outcome::Failed && answered {
            // Wrong: try again, keeping what PAM said, if anything.
            u.attempt.wrong = true;
        } else {
            // Failed without asking anything (a stack that only denies),
            // unavailable, or broken: skip it until the next lock.
            if outcome != Outcome::Error {
                u.attempt.note = None;
            }
            u.unavailable.push(method);
        }
    }
    if method == Method::Pin && answered {
        pin_status::fetch(app);
    }
    next_attempt(app);
}

/// Send the PIN if all its digits are in: now, or as soon as it is asked
/// for.
fn submit_pin(app: &mut App) {
    let whole = {
        let mut guard = app.resource_mut::<Unlock>();
        let u = &mut *guard;
        let whole = u.attempt.on_numpad() && u.attempt.typing() && u.typed_whole();
        u.attempt.submitted |= whole;
        whole
    };
    if whole {
        send_typed(app);
    } else {
        lock::refresh(app);
    }
}

fn on_input(app: &mut App, e: &UserInput) {
    if !lock::is_locked(app) {
        return;
    }
    match e {
        UserInput::Switch(m) => {
            {
                let mut u = app.resource_mut::<Unlock>();
                u.preferred = Some(*m);
                u.attempt.note = None;
                u.attempt.wrong = false;
                u.pin_back = false;
            }
            next_attempt(app);
        }
        UserInput::Expand => {
            app.resource_mut::<Unlock>().expanded = true;
            lock::refresh(app);
        }
        UserInput::Collapse => collapse(app),
        UserInput::Answer(answer) => {
            let early = {
                let a = &mut app.resource_mut::<Unlock>().attempt;
                let early = a.phase == Phase::Starting && a.method.is_some();
                if early {
                    a.typed = Secret::from(answer.as_bytes().to_vec());
                    a.submitted = true;
                }
                early
            };
            if early {
                lock::refresh(app);
            } else {
                send(app, answer);
            }
        }
        UserInput::Submit if app.resource::<Unlock>().swipe_unlocks() => lock::unlock(app),
        UserInput::Submit => {
            app.resource_mut::<Unlock>().expanded = true;
            submit_pin(app);
        }
        // PIN digits, as many as the PIN has; with auto-submit, the last
        // sends it. Typing on the glance screen opens the input, and counts.
        UserInput::Text(t) => {
            {
                let mut guard = app.resource_mut::<Unlock>();
                let u = &mut *guard;
                u.expanded = true;
                let digits = u.pin_digits.unwrap_or(MAX_PIN);
                let a = &mut u.attempt;
                if a.typing() && !a.submitted && a.on_numpad() {
                    for digit in t.bytes().filter(u8::is_ascii_digit) {
                        if a.typed.len() < digits {
                            a.typed.push(digit);
                        }
                    }
                }
            }
            if app
                .resource::<crate::settings::LookAndFeel>()
                .pin_auto_submit
            {
                submit_pin(app);
            } else {
                lock::refresh(app);
            }
        }
        UserInput::Backspace => {
            {
                let mut u = app.resource_mut::<Unlock>();
                u.expanded = true;
                if u.attempt.typing() && !u.attempt.submitted {
                    u.attempt.typed.pop();
                }
            }
            lock::refresh(app);
        }
    }
}
