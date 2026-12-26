//! mxpind: serves `org.mechanix.Pin1` on the system bus (see the library).

use std::io::Write;
use std::process::{Command, ExitCode, Stdio};

use app::prelude::*;
use dbus::prelude::*;
use mxpind::{Pins, Status};
use nix::unistd::{Uid, User};
use ring::prelude::*;

/// The mxpin tool, run as root for one account.
struct Tool;

impl Tool {
    fn run(&self, command: &str, user: &str, stdin: Option<&[u8]>) -> Result<String, String> {
        let mut child = Command::new(mxpin::TOOL)
            .args([command, user])
            .env_clear()
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("running mxpin: {e}"))?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(input)
                .map_err(|e| format!("writing to mxpin: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("waiting for mxpin: {e}"))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let said = String::from_utf8_lossy(&out.stderr);
        Err(said.trim().trim_start_matches("mxpin: ").to_string())
    }
}

impl Pins for Tool {
    fn status(&mut self, user: &str) -> Result<Status, String> {
        let line = self.run("status", user, None)?;
        Status::parse(&line).ok_or_else(|| format!("mxpin: unexpected status {line:?}"))
    }

    fn set(&mut self, user: &str, pin: &[u8]) -> Result<(), String> {
        self.run("set", user, Some(pin)).map(drop)
    }

    fn unset(&mut self, user: &str) -> Result<(), String> {
        self.run("unset", user, None).map(drop)
    }

    fn user(&mut self, uid: u32) -> Option<String> {
        User::from_uid(Uid::from_raw(uid))
            .ok()
            .flatten()
            .map(|u| u.name)
    }
}

fn main() -> ExitCode {
    let mut app = App::new();
    app.add_module(RingModule::default())
        .add_module(DBusModule::new().system());
    mxpind::install(&mut app, BusId::System, Tool);
    app.run()
}
