use std::io::Write;
use std::os::fd::OwnedFd;

use dbus::fake::FakeBus;

use super::*;

/// Records what it was asked; answers Status with `digits`.
struct FakePins(std::rc::Rc<std::cell::RefCell<Vec<String>>>, u8);

impl Pins for FakePins {
    fn status(&mut self, user: &str) -> Result<Status, String> {
        self.0.borrow_mut().push(format!("status {user}"));
        Ok(Status {
            digits: self.1,
            attempts_left: 3,
            wait: Duration::ZERO,
        })
    }
    fn set(&mut self, user: &str, pin: &[u8]) -> Result<(), String> {
        let pin = String::from_utf8_lossy(pin);
        self.0.borrow_mut().push(format!("set {user} {pin}"));
        Ok(())
    }
    fn unset(&mut self, user: &str) -> Result<(), String> {
        self.0.borrow_mut().push(format!("unset {user}"));
        Ok(())
    }
    fn user(&mut self, uid: u32) -> Option<String> {
        (uid == 1000).then(|| "armada".to_string())
    }
}

type Calls = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

fn service(digits: u8) -> (FakeBus, Calls) {
    let mut bus = FakeBus::new();
    let calls = Calls::default();
    install(
        &mut bus.app,
        BusId::Session,
        FakePins(calls.clone(), digits),
    );
    bus.turn();
    bus.received();
    // The test answers the daemon's GetConnectionUnixUser itself.
    bus.auto_daemon = false;
    (bus, calls)
}

fn call(bus: &mut FakeBus, member: &'static str) -> u32 {
    let msg = Message::method_call(PATH, member)
        .with_interface(IFACE)
        .with_destination(BUS_NAME)
        .with_sender(":1.50");
    let serial = bus.send(msg);
    bus.turn();
    serial
}

fn call_set(bus: &mut FakeBus, pin: &[u8]) -> u32 {
    let (r, w) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut w = w;
    w.write_all(pin).unwrap();
    drop(w);
    let fd: OwnedFd = r.into();
    let msg = Message::method_call(PATH, "Set")
        .with_interface(IFACE)
        .with_destination(BUS_NAME)
        .with_sender(":1.50")
        .with_body(&(UnixFd::new(fd),));
    let serial = bus.send_with_fds(msg);
    bus.turn();
    serial
}

/// Answer the uid lookup with `uid`.
fn answer_uid(bus: &mut FakeBus, uid: u32) {
    let q = bus.expect_call("GetConnectionUnixUser");
    assert_eq!(q.body::<(String,)>().unwrap().0, ":1.50");
    bus.reply(&q, &(uid,));
    bus.turn();
}

fn answer_polkit(bus: &mut FakeBus, granted: bool) {
    let q = bus.expect_call("CheckAuthorization");
    let (_, action, _, flags, _) = q
        .body::<(
            (String, HashMap<String, Value>),
            String,
            HashMap<String, String>,
            u32,
            String,
        )>()
        .unwrap();
    assert_eq!((action.as_str(), flags), (ACTION, ALLOW_USER_INTERACTION));
    bus.reply(&q, &((granted, false, HashMap::<String, String>::new()),));
    bus.turn();
}

fn reply_to(bus: &mut FakeBus, serial: u32) -> Message {
    bus.received()
        .into_iter()
        .find(|m| m.reply_serial() == Some(serial))
        .expect("a reply")
}

#[test]
fn status_is_the_callers_own() {
    let (mut bus, calls) = service(4);
    let serial = call(&mut bus, "Status");
    answer_uid(&mut bus, 1000);
    let reply = reply_to(&mut bus, serial);
    assert_eq!(reply.error_name(), None, "{:?}", reply.body::<(String,)>());
    assert_eq!(reply.body::<(u8, u32, u64)>().unwrap(), (4, 3, 0));
    assert_eq!(*calls.borrow(), ["status armada"]);
}

#[test]
fn set_asks_polkit_then_sets_and_signals() {
    let (mut bus, calls) = service(0);
    let serial = call_set(&mut bus, b"123456\n");
    answer_uid(&mut bus, 1000);
    answer_polkit(&mut bus, true);
    let out = bus.received();
    assert!(
        out.iter()
            .any(|m| m.reply_serial() == Some(serial) && m.error_name().is_none())
    );
    assert!(
        out.iter()
            .any(|m| m.member().is_some_and(|n| n.as_str() == "Changed"))
    );
    assert_eq!(*calls.borrow(), ["set armada 123456"]);
}

#[test]
fn a_bad_pin_is_refused_before_anyone_is_asked() {
    let (mut bus, calls) = service(0);
    let serial = call_set(&mut bus, b"12345");
    let reply = reply_to(&mut bus, serial);
    assert_eq!(reply.error_name().unwrap().as_str(), INVALID_ARGS);
    assert!(calls.borrow().is_empty());
}

#[test]
fn refused_by_polkit_changes_nothing() {
    let (mut bus, calls) = service(4);
    let serial = call(&mut bus, "Unset");
    answer_uid(&mut bus, 1000);
    answer_polkit(&mut bus, false);
    let reply = reply_to(&mut bus, serial);
    assert_eq!(reply.error_name().unwrap().as_str(), ACCESS_DENIED);
    assert!(calls.borrow().is_empty());
}

#[test]
fn an_unknown_caller_gets_nothing() {
    let (mut bus, calls) = service(4);
    let serial = call(&mut bus, "Unset");
    answer_uid(&mut bus, 4242);
    let reply = reply_to(&mut bus, serial);
    assert_eq!(reply.error_name().unwrap().as_str(), FAILED);
    assert!(calls.borrow().is_empty());
}

#[test]
fn reads_only_well_formed_pins() {
    assert_eq!(
        read_pin(&b"1234"[..]).as_deref().map(|p| p.as_slice()),
        Some(&b"1234"[..])
    );
    assert!(read_pin(&b"123456\n"[..]).is_some());
    for bad in [
        &b"123"[..],
        b"12345",
        b"12a4",
        b"1234567",
        b"",
        &[b'1'; 100],
    ] {
        assert!(read_pin(bad).is_none());
    }
}
