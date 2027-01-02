//! WireGuard VPN status and toggling through NetworkManager.
//!
//! Tracks the saved WireGuard profiles and the active WireGuard
//! connections, and publishes one [`VpnUpdate`] for the quick settings tile.
//! [`ToggleVpn`] turns the active connection off, or the most recently used
//! profile on.

use mecha_wayland::dbus::{Decode, Type};
use mecha_wayland::prelude::*;
use std::collections::HashMap;

const NM: &str = "org.freedesktop.NetworkManager";
const NM_OBJ: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const SETTINGS_OBJ: &str = "/org/freedesktop/NetworkManager/Settings";
const CONNECTION: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const ACTIVE_NS: &str = "/org/freedesktop/NetworkManager/ActiveConnection";
const WIREGUARD: &str = "wireguard";

/// NMActiveConnectionState.
mod active_state {
    pub(super) const ACTIVATING: u32 = 1;
    pub(super) const ACTIVATED: u32 = 2;
    pub(super) const DEACTIVATING: u32 = 3;
}

/// What the VPN tile shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpnStatus {
    /// No WireGuard profile is saved.
    Unavailable,
    Off,
    Connecting,
    Connected,
    Disconnecting,
}

/// The VPN's status and the name of the connection it concerns: the active
/// one, else the profile a toggle would turn on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnUpdate {
    pub status: VpnStatus,
    pub name: Option<String>,
}
impl Event for VpnUpdate {}

/// Turn the active WireGuard connection off, or the latest profile on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToggleVpn;
impl Signal for ToggleVpn {}

enum Call {
    ListConnections,
    /// GetSettings on a saved connection.
    Settings(ObjectPath),
    /// Get ActiveConnections on the manager.
    ActiveConnections,
    /// GetAll on an active connection.
    Active(ObjectPath),
    /// ActivateConnection or DeactivateConnection; only failures matter.
    Toggle,
}

struct Profile {
    id: String,
    /// Seconds since the epoch it was last connected; 0 for never.
    timestamp: u64,
    /// Order of discovery, so equal timestamps keep a stable choice.
    seen: u64,
}

struct Active {
    id: String,
    state: u32,
    profile: ObjectPath,
}

struct Matches {
    manager: MatchId,
    new_connection: MatchId,
    connection_removed: MatchId,
    connection_updated: MatchId,
    active_state: MatchId,
}

pub struct Vpn {
    /// Saved WireGuard profiles by settings path.
    profiles: HashMap<ObjectPath, Profile>,
    /// Active WireGuard connections by active-connection path.
    active: HashMap<ObjectPath, Active>,
    /// The manager's ActiveConnections, WireGuard or not.
    listed: Vec<ObjectPath>,
    pending: HashMap<CallId, Call>,
    matches: Matches,
    next_seen: u64,
    /// Last published update; None until the first.
    published: Option<VpnUpdate>,
}
impl Resource for Vpn {}

impl Vpn {
    /// The active connection a toggle concerns: the furthest along.
    fn current(&self) -> Option<(&ObjectPath, &Active)> {
        let rank = |state| match state {
            active_state::ACTIVATED => 3,
            active_state::ACTIVATING => 2,
            active_state::DEACTIVATING => 1,
            _ => 0,
        };
        self.active
            .iter()
            .filter(|(_, active)| rank(active.state) > 0)
            .max_by(|a, b| {
                rank(a.1.state)
                    .cmp(&rank(b.1.state))
                    .then(b.0.as_str().cmp(a.0.as_str()))
            })
    }

    /// The most recently used profile; the first found among equals.
    fn latest(&self) -> Option<(&ObjectPath, &Profile)> {
        self.profiles.iter().max_by(|a, b| {
            a.1.timestamp
                .cmp(&b.1.timestamp)
                .then(b.1.seen.cmp(&a.1.seen))
        })
    }

    fn update(&self) -> VpnUpdate {
        if let Some((_, active)) = self.current() {
            let status = match active.state {
                active_state::ACTIVATED => VpnStatus::Connected,
                active_state::ACTIVATING => VpnStatus::Connecting,
                _ => VpnStatus::Disconnecting,
            };
            return VpnUpdate {
                status,
                name: Some(active.id.clone()),
            };
        }
        match self.latest() {
            Some((_, profile)) => VpnUpdate {
                status: VpnStatus::Off,
                name: Some(profile.id.clone()),
            },
            None => VpnUpdate {
                status: VpnStatus::Unavailable,
                name: None,
            },
        }
    }
}

pub struct VpnModule;
impl Module for VpnModule {
    fn install(self, app: &mut App) {
        if app.has_resource::<Vpn>() {
            return;
        }
        let (matches, list, active) = {
            let mut dbus = app.resource_mut::<DBus>();
            let mut bus = dbus.system();
            let signal = |member: &'static str| MatchRule::signal().sender(NM).member(member);
            let matches = Matches {
                manager: bus.watch_properties(NM, NM_OBJ, NM),
                new_connection: bus.add_match(
                    signal("NewConnection")
                        .path(SETTINGS_OBJ)
                        .interface(SETTINGS),
                ),
                connection_removed: bus.add_match(
                    signal("ConnectionRemoved")
                        .path(SETTINGS_OBJ)
                        .interface(SETTINGS),
                ),
                connection_updated: bus.add_match(
                    signal("Updated")
                        .path_namespace(SETTINGS_OBJ)
                        .interface(CONNECTION),
                ),
                active_state: bus.add_match(
                    signal("StateChanged")
                        .path_namespace(ACTIVE_NS)
                        .interface(ACTIVE),
                ),
            };
            let list = bus
                .object(NM, SETTINGS_OBJ)
                .call(SETTINGS, "ListConnections", &());
            let active = dbus
                .system()
                .object(NM, NM_OBJ)
                .get_property(NM, "ActiveConnections");
            (matches, list, active)
        };
        app.insert_resource(Vpn {
            profiles: HashMap::new(),
            active: HashMap::new(),
            listed: Vec::new(),
            pending: HashMap::from([
                (list, Call::ListConnections),
                (active, Call::ActiveConnections),
            ]),
            matches,
            next_seen: 0,
            published: None,
        });
        app.system(on_method_reply);
        app.system(on_signal_received);
        app.system(on_toggle);
    }
}

fn publish(app: &mut App) {
    let update = app.resource::<Vpn>().update();
    if app.resource::<Vpn>().published.as_ref() == Some(&update) {
        return;
    }
    app.resource_mut::<Vpn>().published = Some(update.clone());
    app.emit(update, app.descendants(app.root()).collect::<Vec<_>>());
}

fn read_settings(app: &mut App, path: ObjectPath) {
    let call = app
        .resource_mut::<DBus>()
        .system()
        .object(NM, path.clone())
        .call(CONNECTION, "GetSettings", &());
    app.resource_mut::<Vpn>()
        .pending
        .insert(call, Call::Settings(path));
}

/// Follows a new ActiveConnections list: forgets what left it and reads
/// what joined it.
fn set_listed(app: &mut App, listed: Vec<ObjectPath>) {
    let new: Vec<ObjectPath> = {
        let mut vpn = app.resource_mut::<Vpn>();
        vpn.active.retain(|path, _| listed.contains(path));
        let new = listed
            .iter()
            .filter(|path| !vpn.listed.contains(path))
            .cloned()
            .collect();
        vpn.listed = listed;
        new
    };
    for path in new {
        let call = app
            .resource_mut::<DBus>()
            .system()
            .object(NM, path.clone())
            .get_all(ACTIVE);
        app.resource_mut::<Vpn>()
            .pending
            .insert(call, Call::Active(path));
    }
    publish(app);
}

fn on_toggle(app: &mut App, _: &ToggleVpn) {
    let (method, path) = {
        let vpn = app.resource::<Vpn>();
        match vpn.current() {
            Some((_, active)) if active.state == active_state::DEACTIVATING => return,
            Some((path, _)) => ("DeactivateConnection", path.clone()),
            None => match vpn.latest() {
                Some((path, _)) => ("ActivateConnection", path.clone()),
                None => return,
            },
        }
    };
    let call = {
        let mut dbus = app.resource_mut::<DBus>();
        let mut manager = dbus.system().object(NM, NM_OBJ);
        if method == "ActivateConnection" {
            let any = ObjectPath::from("/");
            manager.call(NM, method, &(path, any.clone(), any))
        } else {
            manager.call(NM, method, &(path,))
        }
    };
    app.resource_mut::<Vpn>().pending.insert(call, Call::Toggle);
}

fn on_signal_received(app: &mut App, event: &SignalReceived) {
    if event.bus != BusId::System {
        return;
    }
    let (manager, new, removed, updated, state) = {
        let m = &app.resource::<Vpn>().matches;
        (
            m.manager,
            m.new_connection,
            m.connection_removed,
            m.connection_updated,
            m.active_state,
        )
    };
    for id in &event.matches {
        if *id == manager {
            let Ok((_, properties, _)) = PropertiesChanged::parse(&event.msg) else {
                eprintln!("VPN: invalid manager PropertiesChanged");
                continue;
            };
            if let Some(listed) = property::<Vec<ObjectPath>>(&properties, "ActiveConnections") {
                set_listed(app, listed);
            }
        } else if *id == new || *id == updated {
            let path = if *id == new {
                event.msg.body::<(ObjectPath,)>().ok().map(|(path,)| path)
            } else {
                event.msg.path().cloned()
            };
            match path {
                Some(path) => read_settings(app, path),
                None => eprintln!("VPN: connection signal without a path"),
            }
        } else if *id == removed {
            let Ok((path,)) = event.msg.body::<(ObjectPath,)>() else {
                eprintln!("VPN: invalid ConnectionRemoved");
                continue;
            };
            app.resource_mut::<Vpn>().profiles.remove(&path);
            publish(app);
        } else if *id == state {
            let (Some(path), Ok((new_state, _reason))) =
                (event.msg.path().cloned(), event.msg.body::<(u32, u32)>())
            else {
                eprintln!("VPN: invalid active connection StateChanged");
                continue;
            };
            if let Some(active) = app.resource_mut::<Vpn>().active.get_mut(&path) {
                active.state = new_state;
            }
            publish(app);
        }
    }
}

fn on_method_reply(app: &mut App, event: &MethodReply) {
    let Some(call) = app.resource_mut::<Vpn>().pending.remove(&event.call) else {
        return;
    };
    let message = match &event.result {
        Ok(message) => message,
        Err(error) => {
            eprintln!("VPN: NetworkManager request failed: {error:?}");
            return;
        }
    };
    match call {
        Call::ListConnections => {
            let Ok((paths,)) = message.body::<(Vec<ObjectPath>,)>() else {
                eprintln!("VPN: invalid ListConnections reply");
                return;
            };
            for path in paths {
                read_settings(app, path);
            }
        }
        Call::Settings(path) => {
            let Ok((settings,)) = message.body::<(HashMap<String, PropMap>,)>() else {
                eprintln!("VPN: invalid GetSettings reply for {path:?}");
                return;
            };
            let connection = settings.get("connection");
            let get = |name| connection.and_then(|c| property::<String>(c, name));
            let mut vpn = app.resource_mut::<Vpn>();
            if get("type").as_deref() == Some(WIREGUARD) {
                let id = get("id").unwrap_or_default();
                let timestamp = connection
                    .and_then(|c| property::<u64>(c, "timestamp"))
                    .unwrap_or(0);
                let seen = match vpn.profiles.get(&path) {
                    Some(profile) => profile.seen,
                    None => {
                        vpn.next_seen += 1;
                        vpn.next_seen
                    }
                };
                // NetworkManager's stored timestamp lags a connection made now.
                let mut timestamp = vpn
                    .profiles
                    .get(&path)
                    .map_or(timestamp, |p| p.timestamp.max(timestamp));
                if vpn.active.values().any(|active| active.profile == path) {
                    timestamp = timestamp.max(now());
                }
                vpn.profiles.insert(
                    path,
                    Profile {
                        id,
                        timestamp,
                        seen,
                    },
                );
            } else {
                vpn.profiles.remove(&path);
            }
            publish(app);
        }
        Call::ActiveConnections => {
            let Ok((value,)) = message.body::<(Value,)>() else {
                eprintln!("VPN: invalid ActiveConnections reply");
                return;
            };
            match value.get::<Vec<ObjectPath>>() {
                Ok(listed) => set_listed(app, listed),
                Err(error) => eprintln!("VPN: invalid ActiveConnections: {error:?}"),
            }
        }
        Call::Active(path) => {
            let Ok((properties,)) = message.body::<(PropMap,)>() else {
                eprintln!("VPN: invalid active connection reply for {path:?}");
                return;
            };
            let mut vpn = app.resource_mut::<Vpn>();
            // It may have gone while we asked.
            if !vpn.listed.contains(&path)
                || property::<String>(&properties, "Type").as_deref() != Some(WIREGUARD)
            {
                return;
            }
            let profile = property::<ObjectPath>(&properties, "Connection")
                .unwrap_or_else(|| ObjectPath::from("/"));
            let state = property::<u32>(&properties, "State").unwrap_or(0);
            // Connecting makes it the most recent, whatever NetworkManager has stored.
            if let Some(saved) = vpn.profiles.get_mut(&profile) {
                saved.timestamp = saved.timestamp.max(now());
            }
            vpn.active.insert(
                path,
                Active {
                    id: property::<String>(&properties, "Id").unwrap_or_default(),
                    state,
                    profile,
                },
            );
            publish(app);
        }
        Call::Toggle => {}
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn property<T: Decode + Type>(properties: &PropMap, name: &str) -> Option<T> {
    match properties.get_as::<T>(name) {
        Some(Ok(value)) => Some(value),
        Some(Err(error)) => {
            eprintln!("VPN: invalid {name}: {error:?}");
            None
        }
        None => None,
    }
}

#[cfg(test)]
mod tests;
