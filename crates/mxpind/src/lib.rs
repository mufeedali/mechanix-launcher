//! `org.mechanix.Pin1`: a user sets, changes or removes their own lock
//! screen PIN.
//!
//! Only root may `set` or `unset` with the mxpin tool, which is right: the
//! tool keeps no policy of its own. This service is that root caller, on
//! the system bus, D-Bus activated and gone once idle:
//!
//! - The account is always the caller's, from the bus (its uid), never a
//!   name it sends.
//! - `Set` and `Unset` need the polkit action [`ACTION`], `auth_self` for
//!   the active session: the user's password, through the session's agent,
//!   so someone who only watched a PIN typed can't change or remove it.
//! - The new PIN comes through a file descriptor (a pipe), so it never
//!   travels in a message or shows in `dbus-monitor`.
//! - `Status` is the caller's `mxpin status`, unauthorized; `Changed`
//!   follows every `Set` and `Unset`.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::time::Duration;

use app::prelude::*;
use dbus::prelude::*;
use ring::prelude::*;
use zeroize::Zeroizing;

pub use mxpin::Status;

pub const BUS_NAME: &str = "org.mechanix.Pin1";
pub const PATH: &str = "/org/mechanix/Pin1";
pub const IFACE: &str = "org.mechanix.Pin1";
pub const ACTION: &str = "org.mechanix.mxpin.manage-own";

/// How long the service stays after its last call.
pub const IDLE: Duration = Duration::from_secs(30);
/// How long polkit may take: the user is typing a password.
const AUTH_TIMEOUT: Duration = Duration::from_secs(300);

const DAEMON: &str = "org.freedesktop.DBus";
const DAEMON_PATH: &str = "/org/freedesktop/DBus";
const POLKIT: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const AUTHORITY: &str = "org.freedesktop.PolicyKit1.Authority";
/// polkit's `AllowUserInteraction`.
const ALLOW_USER_INTERACTION: u32 = 1;

const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const FAILED: &str = "org.freedesktop.DBus.Error.Failed";

/// What does the work: the mxpin tool, or a stand-in in tests.
pub trait Pins: 'static {
    fn status(&mut self, user: &str) -> Result<Status, String>;
    fn set(&mut self, user: &str, pin: &[u8]) -> Result<(), String>;
    fn unset(&mut self, user: &str) -> Result<(), String>;
    /// The account name for `uid`.
    fn user(&mut self, uid: u32) -> Option<String>;
}

/// The longest read from the caller's pipe: a PIN is at most 6 digits.
const MAX_READ: u64 = 64;

/// Reads the new PIN from the caller's pipe; `None` unless it is 4 or 6
/// digits (a final newline aside).
pub fn read_pin(source: impl Read) -> Option<Zeroizing<Vec<u8>>> {
    let mut pin = Zeroizing::new(Vec::new());
    source.take(MAX_READ + 1).read_to_end(&mut pin).ok()?;
    if pin.last() == Some(&b'\n') {
        pin.pop();
    }
    let ok = mxpin::LENGTHS.contains(&pin.len()) && pin.iter().all(u8::is_ascii_digit);
    ok.then_some(pin)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Status,
    Set,
    Unset,
}

/// A call on its way: first the caller's uid, then (for a change) polkit.
struct Pending {
    call: IncomingCall,
    op: Op,
    pin: Option<Zeroizing<Vec<u8>>>,
    user: Option<String>,
}

struct Service {
    bus: BusId,
    export: Option<ExportId>,
    pins: Box<dyn Pins>,
    /// Keyed by the call this service sent for it.
    pending: HashMap<CallId, Pending>,
    idle: Option<Token>,
}
impl Resource for Service {}

/// Serve [`BUS_NAME`] on `bus`. Installs after `RingModule` and a
/// `DBusModule` with that bus.
pub fn install(app: &mut App, bus: BusId, pins: impl Pins) {
    let export = {
        let mut dbus = app.resource_mut::<DBus>();
        dbus.bus(bus).and_then(|mut b| {
            let spec = InterfaceSpec::new(IFACE)
                .method("Status", "", "yut")
                .method("Set", "h", "")
                .method("Unset", "", "")
                .signal("Changed", "");
            let export = b.export(PATH, spec).ok();
            b.request_name(BUS_NAME, NameFlags::DO_NOT_QUEUE);
            export
        })
    };
    if export.is_none() {
        eprintln!("mxpind: could not serve {IFACE} at {PATH}");
    }
    app.insert_resource(Service {
        bus,
        export,
        pins: Box::new(pins),
        pending: HashMap::new(),
        idle: None,
    });
    app.system(on_call).system(on_reply).system(on_io);
    arm_idle(app);
}

fn on_call(app: &mut App, e: &MethodCallReceived) {
    if Some(e.export) != app.resource::<Service>().export {
        return;
    }
    let op = match e.call.member().as_str() {
        "Status" => Op::Status,
        "Set" => Op::Set,
        "Unset" => Op::Unset,
        _ => return,
    };
    // The PIN is checked before anything else, so a bad one asks no one
    // for a password.
    let pin = if op == Op::Set {
        let pin = e
            .call
            .args::<(UnixFd,)>()
            .ok()
            .and_then(|(fd,)| fd.try_clone_owned().ok())
            .and_then(|fd| read_pin(File::from(fd)));
        if pin.is_none() {
            let mut dbus = app.resource_mut::<DBus>();
            dbus.reply_error(&e.call, INVALID_ARGS, "a PIN is 4 or 6 digits");
            return;
        }
        pin
    } else {
        None
    };
    let Some(sender) = e.call.sender().cloned() else {
        let mut dbus = app.resource_mut::<DBus>();
        dbus.reply_error(&e.call, ACCESS_DENIED, "no sender");
        return;
    };
    let pending = Pending {
        call: e.call.clone(),
        op,
        pin,
        user: None,
    };
    send(
        app,
        MethodCall::new(DAEMON, DAEMON_PATH, DAEMON, "GetConnectionUnixUser")
            .body(&(sender.as_str(),)),
        pending,
    );
}

fn send(app: &mut App, call: MethodCall, pending: Pending) {
    let bus = app.resource::<Service>().bus;
    let id = app
        .resource_mut::<DBus>()
        .bus(bus)
        .map(|mut b| b.send(call));
    match id {
        Some(id) => {
            app.resource_mut::<Service>().pending.insert(id, pending);
        }
        None => finish(app, &pending.call, Err((FAILED, "the bus is gone".into()))),
    }
}

fn on_reply(app: &mut App, e: &MethodReply) {
    let Some(mut pending) = app.resource_mut::<Service>().pending.remove(&e.call) else {
        return;
    };
    let msg = match &e.result {
        Ok(msg) => msg,
        Err(error) => {
            let text = format!("{error:?}");
            return finish(app, &pending.call, Err((FAILED, text)));
        }
    };
    if pending.user.is_none() {
        // GetConnectionUnixUser's answer.
        let uid = msg.body::<(u32,)>().ok().map(|(uid,)| uid);
        let user = uid.and_then(|uid| app.resource_mut::<Service>().pins.user(uid));
        let Some(user) = user else {
            return finish(app, &pending.call, Err((FAILED, "unknown user".into())));
        };
        if pending.op == Op::Status {
            let status = app.resource_mut::<Service>().pins.status(&user);
            let body = status.map(|s| {
                let wait_ms = u64::try_from(s.wait.as_millis()).unwrap_or(u64::MAX);
                (s.digits, s.attempts_left, wait_ms)
            });
            return match body {
                Ok(body) => {
                    app.resource_mut::<DBus>().reply(&pending.call, &body);
                    arm_idle(app);
                }
                Err(text) => finish(app, &pending.call, Err((FAILED, text))),
            };
        }
        pending.user = Some(user);
        let sender = pending.call.sender().map(|s| s.as_str().to_string());
        let subject = (
            "system-bus-name",
            HashMap::from([("name", Value::Str(sender.unwrap_or_default()))]),
        );
        let details: HashMap<&str, &str> = HashMap::new();
        let check = MethodCall::new(POLKIT, AUTHORITY_PATH, AUTHORITY, "CheckAuthorization")
            .body(&(subject, ACTION, details, ALLOW_USER_INTERACTION, ""))
            .timeout(AUTH_TIMEOUT);
        return send(app, check, pending);
    }
    // CheckAuthorization's answer: (is_authorized, is_challenge, details).
    let authorized = matches!(
        msg.body::<((bool, bool, HashMap<String, String>),)>(),
        Ok(((true, _, _),))
    );
    if !authorized {
        let text = format!("{ACTION} not granted");
        return finish(app, &pending.call, Err((ACCESS_DENIED, text)));
    }
    let user = pending.user.take().unwrap_or_default();
    let result = {
        let mut svc = app.resource_mut::<Service>();
        match (pending.op, pending.pin.as_deref()) {
            (Op::Set, Some(pin)) => svc.pins.set(&user, pin),
            _ => svc.pins.unset(&user),
        }
    };
    if result.is_ok() {
        let bus = app.resource::<Service>().bus;
        if let Some(mut b) = app.resource_mut::<DBus>().bus(bus) {
            b.emit_signal(PATH, IFACE, "Changed", &());
        }
    }
    finish(app, &pending.call, result.map_err(|text| (FAILED, text)));
}

/// Answer `call`, then count the idle time from now.
fn finish(app: &mut App, call: &IncomingCall, result: Result<(), (&'static str, String)>) {
    {
        let mut dbus = app.resource_mut::<DBus>();
        match result {
            Ok(()) => dbus.reply(call, &()),
            Err((name, text)) => dbus.reply_error(call, name, &text),
        }
    }
    arm_idle(app);
}

fn arm_idle(app: &mut App) {
    let old = app.resource_mut::<Service>().idle.take();
    let token = {
        let mut ring = app.resource_mut::<Ring>();
        if let Some(old) = old {
            ring.abandon(old);
        }
        ring.timeout(IDLE)
    };
    app.resource_mut::<Service>().idle = Some(token);
}

/// The idle timeout came: stop, unless a call is on its way.
fn on_io(app: &mut App, e: &IoEvent) {
    let (ours, busy) = {
        let svc = app.resource::<Service>();
        (svc.idle == Some(e.token), !svc.pending.is_empty())
    };
    if !ours {
        return;
    }
    let _ = app.resource_mut::<Ring>().finish(e.token);
    if busy {
        arm_idle(app);
    } else {
        app.signal(Stop::Success);
    }
}

#[cfg(test)]
mod tests;
