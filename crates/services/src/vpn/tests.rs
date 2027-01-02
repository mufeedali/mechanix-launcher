use super::*;
use mecha_wayland::dbus::Body;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;

#[derive(Default)]
struct Updates(Vec<VpnUpdate>);
impl Resource for Updates {}

fn record_update(app: &mut App, event: &Emitted<VpnUpdate>) {
    app.resource_mut::<Updates>().0.push(event.event.clone());
}

/// The app after install, with NetworkManager replies and signals raised
/// on it directly; `requests` reads what it really sent.
struct Harness {
    app: App,
    peer: UnixStream,
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Drain the ring while DBus still owns its socket; see network_manager's tests.
        drop(self.app.insert_resource(Ring::new(8)));
    }
}

fn path(s: &'static str) -> ObjectPath {
    ObjectPath::from(s)
}

const WG1: &str = "/org/freedesktop/NetworkManager/Settings/1";
const WG2: &str = "/org/freedesktop/NetworkManager/Settings/2";
const WIFI: &str = "/org/freedesktop/NetworkManager/Settings/3";
const ACTIVE1: &str = "/org/freedesktop/NetworkManager/ActiveConnection/1";
const ACTIVE2: &str = "/org/freedesktop/NetworkManager/ActiveConnection/2";

fn settings(kind: &str, id: &str, timestamp: Option<u64>) -> HashMap<String, PropMap> {
    let mut connection = PropMap::from([
        ("type".into(), Value::Str(kind.into())),
        ("id".into(), Value::Str(id.into())),
    ]);
    if let Some(timestamp) = timestamp {
        connection.insert("timestamp".into(), Value::U64(timestamp));
    }
    HashMap::from([
        ("connection".into(), connection),
        ("ipv4".into(), PropMap::new()),
    ])
}

fn active(kind: &str, id: &str, state: u32, profile: &'static str) -> PropMap {
    PropMap::from([
        ("Type".into(), Value::Str(kind.into())),
        ("Id".into(), Value::Str(id.into())),
        ("State".into(), Value::U32(state)),
        ("Connection".into(), Value::ObjectPath(path(profile))),
    ])
}

fn paths(paths: &[&'static str]) -> Value {
    Value::Array {
        elem: "o".into(),
        items: paths.iter().map(|p| Value::ObjectPath(path(p))).collect(),
    }
}

impl Harness {
    fn new() -> Self {
        let (mut app, peer) = crate::test_bus::system_bus();
        app.init_resource::<Updates>().system(record_update);
        peer.set_nonblocking(true).unwrap();
        app.add_module(VpnModule);
        Self { app, peer }
    }

    fn pending(&self, matches: impl Fn(&Call) -> bool) -> CallId {
        let calls: Vec<_> = self
            .app
            .resource::<Vpn>()
            .pending
            .iter()
            .filter(|(_, call)| matches(call))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(calls.len(), 1, "expected exactly one matching pending call");
        calls[0]
    }

    fn reply<B: Body>(&mut self, call: CallId, body: &B) {
        self.app.signal(MethodReply {
            call,
            result: Ok(Message::method_return(call.serial).with_body(body)),
        });
        self.app.flush();
    }

    fn list(&mut self, connections: &[&'static str]) {
        let call = self.pending(|c| matches!(c, Call::ListConnections));
        let connections: Vec<ObjectPath> = connections.iter().map(|p| path(p)).collect();
        self.reply(call, &(connections,));
    }

    fn settings(&mut self, at: &'static str, settings: HashMap<String, PropMap>) {
        let call = self.pending(|c| matches!(c, Call::Settings(p) if p.as_str() == at));
        self.reply(call, &(settings,));
    }

    fn active_list(&mut self, listed: &[&'static str]) {
        let call = self.pending(|c| matches!(c, Call::ActiveConnections));
        self.reply(call, &(Value::Variant(Box::new(paths(listed))),));
    }

    fn active(&mut self, at: &'static str, properties: PropMap) {
        let call = self.pending(|c| matches!(c, Call::Active(p) if p.as_str() == at));
        self.reply(call, &(properties,));
    }

    fn raise(&mut self, matched: impl Fn(&Matches) -> MatchId, msg: Message) {
        let id = matched(&self.app.resource::<Vpn>().matches);
        self.app.signal(SignalReceived {
            bus: BusId::System,
            matches: [id].into_iter().collect(),
            msg: msg.with_sender(NM),
        });
        self.app.flush();
    }

    fn listed_changed(&mut self, listed: &[&'static str]) {
        let changed = PropMap::from([("ActiveConnections".into(), paths(listed))]);
        self.raise(
            |m| m.manager,
            Message::signal(
                NM_OBJ,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
            )
            .with_body(&(NM, changed, Vec::<String>::new())),
        );
    }

    fn state_changed(&mut self, at: &'static str, state: u32) {
        self.raise(
            |m| m.active_state,
            Message::signal(at, ACTIVE, "StateChanged").with_body(&(state, 0u32)),
        );
    }

    fn updates(&mut self) -> Vec<VpnUpdate> {
        std::mem::take(&mut self.app.resource_mut::<Updates>().0)
    }

    fn last(&self) -> VpnUpdate {
        self.app.resource::<Vpn>().published.clone().unwrap()
    }

    /// Two WireGuard profiles (wg-home used more recently), a Wi-Fi one,
    /// and nothing active.
    fn with_profiles() -> Self {
        let mut h = Self::new();
        h.list(&[WG1, WG2, WIFI]);
        h.settings(WG1, settings(WIREGUARD, "wg-work", Some(100)));
        h.settings(WG2, settings(WIREGUARD, "wg-home", Some(200)));
        h.settings(WIFI, settings("802-11-wireless", "Office", Some(300)));
        h.active_list(&[]);
        h.updates();
        h
    }

    /// Manager calls sent since the last look: member and object-path arguments.
    fn manager_calls(&mut self) -> Vec<(String, Vec<String>)> {
        let barrier = self
            .app
            .resource_mut::<DBus>()
            .system()
            .send(MethodCall::new(
                "org.example.Test",
                "/org/example/Test",
                "org.example.Test",
                "Barrier",
            ));
        let mut bytes = Vec::new();
        let mut calls = Vec::new();
        let mut chunk = [0; 4096];
        for turn in 0..64 {
            let (wake, _) = Message::signal("/org/example/Test", "org.example.Test", "Wake")
                .with_sender(":1.2")
                .encode(turn + 2);
            self.peer.write_all(&wake).unwrap();
            Ring::turn(&mut self.app);
            loop {
                match self.peer.read(&mut chunk) {
                    Ok(0) => panic!("test bus unexpectedly closed"),
                    Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("reading test bus: {e}"),
                }
            }
            while let Some(len) = Message::frame_len(&bytes).unwrap() {
                let message = Message::parse(&bytes[..len], &mut VecDeque::new()).unwrap();
                bytes.drain(..len);
                if message.serial() == barrier.serial {
                    return calls;
                }
                let member = message.member().map(|m| m.as_str().to_owned());
                if message.interface().map(|i| i.as_str()) == Some(NM)
                    && message.path().map(|p| p.as_str()) == Some(NM_OBJ)
                    && let Some(member) = member
                {
                    let args = match member.as_str() {
                        "ActivateConnection" => {
                            let (a, b, c) = message
                                .body::<(ObjectPath, ObjectPath, ObjectPath)>()
                                .unwrap();
                            vec![a, b, c]
                        }
                        "DeactivateConnection" => vec![message.body::<(ObjectPath,)>().unwrap().0],
                        _ => Vec::new(),
                    };
                    calls.push((member, args.iter().map(|p| p.to_string()).collect()));
                }
            }
        }
        panic!("D-Bus output failed to drain");
    }
}

fn update(status: VpnStatus, name: Option<&str>) -> VpnUpdate {
    VpnUpdate {
        status,
        name: name.map(String::from),
    }
}

#[test]
fn no_profiles_is_unavailable() {
    let mut h = Harness::new();
    h.list(&[WIFI]);
    h.settings(WIFI, settings("802-11-wireless", "Office", Some(1)));
    h.active_list(&[]);
    assert_eq!(h.updates(), [update(VpnStatus::Unavailable, None)]);
    h.app.signal(ToggleVpn);
    h.app.flush();
    assert!(h.manager_calls().is_empty());
}

#[test]
fn off_names_the_most_recently_used_profile() {
    let h = Harness::with_profiles();
    assert_eq!(h.last(), update(VpnStatus::Off, Some("wg-home")));
    assert_eq!(h.app.resource::<Vpn>().profiles.len(), 2);
}

#[test]
fn equal_timestamps_keep_the_first_profile_found() {
    let mut h = Harness::new();
    h.list(&[WG1, WG2]);
    h.settings(WG2, settings(WIREGUARD, "second", None));
    h.settings(WG1, settings(WIREGUARD, "first", None));
    h.active_list(&[]);
    // WG2's reply came first, so it was found first.
    assert_eq!(h.last(), update(VpnStatus::Off, Some("second")));
}

#[test]
fn toggle_turns_the_latest_profile_on() {
    let mut h = Harness::with_profiles();
    h.manager_calls();
    h.app.signal(ToggleVpn);
    h.app.flush();
    assert_eq!(
        h.manager_calls(),
        [(
            "ActivateConnection".to_owned(),
            vec![WG2.to_owned(), "/".to_owned(), "/".to_owned()]
        )]
    );
}

#[test]
fn active_states_map_to_the_tile() {
    let mut h = Harness::with_profiles();
    h.listed_changed(&[ACTIVE1]);
    h.active(ACTIVE1, active(WIREGUARD, "wg-work", 1, WG1));
    h.state_changed(ACTIVE1, 2);
    h.state_changed(ACTIVE1, 3);
    h.state_changed(ACTIVE1, 4);
    assert_eq!(
        h.updates(),
        [
            update(VpnStatus::Connecting, Some("wg-work")),
            update(VpnStatus::Connected, Some("wg-work")),
            update(VpnStatus::Disconnecting, Some("wg-work")),
            // Having just been used, wg-work is now the one to turn on.
            update(VpnStatus::Off, Some("wg-work")),
        ]
    );
    h.listed_changed(&[]);
    assert!(h.app.resource::<Vpn>().active.is_empty());
    assert!(h.updates().is_empty());
}

#[test]
fn toggle_turns_the_active_connection_off() {
    let mut h = Harness::with_profiles();
    h.listed_changed(&[ACTIVE1]);
    h.active(ACTIVE1, active(WIREGUARD, "wg-work", 2, WG1));
    h.manager_calls();
    h.app.signal(ToggleVpn);
    h.app.flush();
    assert_eq!(
        h.manager_calls(),
        [("DeactivateConnection".to_owned(), vec![ACTIVE1.to_owned()])]
    );
    // While it is going down a tap does nothing.
    h.state_changed(ACTIVE1, 3);
    h.app.signal(ToggleVpn);
    h.app.flush();
    assert!(h.manager_calls().is_empty());
}

#[test]
fn other_active_connections_are_ignored() {
    let mut h = Harness::with_profiles();
    h.listed_changed(&[ACTIVE1, ACTIVE2]);
    h.active(ACTIVE1, active("802-11-wireless", "Office", 2, WIFI));
    h.active(ACTIVE2, active(WIREGUARD, "wg-home", 2, WG2));
    assert_eq!(h.last(), update(VpnStatus::Connected, Some("wg-home")));
    assert_eq!(h.app.resource::<Vpn>().active.len(), 1);
}

#[test]
fn an_active_connection_that_left_before_its_reply_is_dropped() {
    let mut h = Harness::with_profiles();
    h.listed_changed(&[ACTIVE1]);
    let call = h.pending(|c| matches!(c, Call::Active(_)));
    h.listed_changed(&[]);
    h.reply(call, &(active(WIREGUARD, "wg-work", 2, WG1),));
    assert_eq!(h.last(), update(VpnStatus::Off, Some("wg-home")));
}

#[test]
fn startup_reads_active_connections() {
    let mut h = Harness::new();
    h.active_list(&[ACTIVE1]);
    h.active(ACTIVE1, active(WIREGUARD, "wg-work", 2, WG1));
    h.list(&[WG1, WG2]);
    h.settings(WG2, settings(WIREGUARD, "wg-home", Some(200)));
    h.settings(WG1, settings(WIREGUARD, "wg-work", Some(100)));
    assert_eq!(h.last(), update(VpnStatus::Connected, Some("wg-work")));
    // The connected profile counts as the latest, whatever was stored.
    let vpn = h.app.resource::<Vpn>();
    assert_eq!(vpn.latest().unwrap().1.id, "wg-work");
}

#[test]
fn new_updated_and_removed_profiles_are_followed() {
    let mut h = Harness::new();
    h.list(&[]);
    h.active_list(&[]);
    assert_eq!(h.updates(), [update(VpnStatus::Unavailable, None)]);

    h.raise(
        |m| m.new_connection,
        Message::signal(SETTINGS_OBJ, SETTINGS, "NewConnection").with_body(&(path(WG1),)),
    );
    h.settings(WG1, settings(WIREGUARD, "proton-NL-42", None));
    assert_eq!(h.updates(), [update(VpnStatus::Off, Some("proton-NL-42"))]);

    h.raise(
        |m| m.connection_updated,
        Message::signal(WG1, CONNECTION, "Updated"),
    );
    h.settings(WG1, settings(WIREGUARD, "Netherlands", None));
    assert_eq!(h.updates(), [update(VpnStatus::Off, Some("Netherlands"))]);

    // No longer WireGuard: no longer a profile.
    h.raise(
        |m| m.connection_updated,
        Message::signal(WG1, CONNECTION, "Updated"),
    );
    h.settings(WG1, settings("802-11-wireless", "Netherlands", None));
    assert_eq!(h.updates(), [update(VpnStatus::Unavailable, None)]);

    h.raise(
        |m| m.new_connection,
        Message::signal(SETTINGS_OBJ, SETTINGS, "NewConnection").with_body(&(path(WG2),)),
    );
    h.settings(WG2, settings(WIREGUARD, "wg-home", None));
    h.raise(
        |m| m.connection_removed,
        Message::signal(SETTINGS_OBJ, SETTINGS, "ConnectionRemoved").with_body(&(path(WG2),)),
    );
    assert_eq!(
        h.updates(),
        [
            update(VpnStatus::Off, Some("wg-home")),
            update(VpnStatus::Unavailable, None),
        ]
    );
}

#[test]
fn unchanged_status_is_not_published_again() {
    let mut h = Harness::with_profiles();
    h.raise(
        |m| m.connection_updated,
        Message::signal(WG1, CONNECTION, "Updated"),
    );
    h.settings(WG1, settings(WIREGUARD, "wg-work", Some(100)));
    assert!(h.updates().is_empty());
}

#[test]
fn installing_twice_keeps_one_state() {
    let mut h = Harness::new();
    let pending = h.app.resource::<Vpn>().pending.len();
    h.app.add_module(VpnModule);
    assert_eq!(h.app.resource::<Vpn>().pending.len(), pending);
}
