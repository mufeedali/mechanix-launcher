//! The PIN's state, from `mechanix-pin-helper status` (see `mechanix_pin`):
//! run as a [`Child`], its line read on the ring. One at a time; asked
//! again while one runs, it runs once more after.

use std::os::fd::{AsFd, OwnedFd};
use std::process::{Command, Stdio};

use mecha_wayland::prelude::*;
use mechanix_pin::{HELPER, Status};

use crate::child::Child;

/// What `status` said: `None` if the helper didn't answer (not installed,
/// not set up, broken).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PinStatusRead(pub Option<Status>);
impl Signal for PinStatusRead {}

/// One `status` run. Its stdout stays open while the ring may read it.
struct Run {
    child: Child,
    _out: OwnedFd,
    reading: Option<Token>,
    status: Option<Status>,
}

#[derive(Default)]
struct PinStatus {
    run: Option<Run>,
    again: bool,
}
impl Resource for PinStatus {}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<PinStatus>().system(on_io);
}

/// Ask for the status. [`PinStatusRead`] answers.
pub(crate) fn fetch(app: &mut App) {
    if app.resource::<PinStatus>().run.is_some() {
        app.resource_mut::<PinStatus>().again = true;
        return;
    }
    let mut command = Command::new(HELPER);
    command
        .arg("status")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let spawned = Child::spawn(&mut command, &mut app.resource_mut::<Ring>()).map(|mut child| {
        let out = child.process.stdout.take().expect("stdout is piped");
        (child, OwnedFd::from(out))
    });
    let (child, out) = match spawned {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("the PIN's status: {HELPER}: {e}");
            app.signal(PinStatusRead(None));
            return;
        }
    };
    let reading = app
        .resource_mut::<Ring>()
        .read(out.as_fd(), Vec::with_capacity(128));
    app.resource_mut::<PinStatus>().run = Some(Run {
        child,
        _out: out,
        reading: Some(reading),
        status: None,
    });
}

fn on_io(app: &mut App, e: &IoEvent) {
    let (status, again) = {
        let (mut ps, mut ring) = app.query::<(ResMut<PinStatus>, ResMut<Ring>)>();
        let Some(run) = ps.run.as_mut() else {
            return;
        };
        if run.reading == Some(e.token) {
            run.reading = None;
            let buf = ring.finish(e.token).map(|c| c.buf).unwrap_or_default();
            // One line, written at once.
            if e.result > 0 {
                run.status = std::str::from_utf8(&buf).ok().and_then(Status::parse);
            }
        } else if !run.child.exited(e.token, &mut ring) {
            return;
        }
        if run.reading.is_some() || run.child.running() {
            return;
        }
        let status = run.status;
        ps.run = None;
        (status, std::mem::take(&mut ps.again))
    };
    app.signal(PinStatusRead(status));
    if again {
        fetch(app);
    }
}
