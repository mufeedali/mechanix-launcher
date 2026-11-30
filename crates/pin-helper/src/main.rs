//! `mechanix-pin-helper`: setuid `mechanix-pin`, the one thing that reads
//! or writes the PIN's files (see the `mechanix_pin` crate).
//!
//! It runs for whoever calls it, so it trusts nothing of theirs: not the
//! environment, which its own code never reads (libc runs in its secure
//! mode for a setuid program, and the standard library looks only at
//! `RUST_BACKTRACE`, on a panic, for what to print); not its file
//! descriptors, past stdin, stdout and stderr; not a path. Only its
//! arguments and stdin, and only within limits.
#![allow(unsafe_code)]

mod attempts;
mod hash;
mod store;

use std::ffi::{CString, c_char};
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use mechanix_pin::Exit;
use zeroize::Zeroizing;

use attempts::{Attempts, Now};
use store::{Pin, Store};

/// The system user the helper runs as.
const USER: &str = "mechanix-pin";
/// The most of stdin read: a PIN is 6 digits.
const MAX_PIN: usize = 64;
const USAGE: &str = "usage: status|verify [user] | set|unset <user>";

/// Why a command failed: said on stderr, then [`Exit::Error`].
struct Failed(String);

impl<E: std::fmt::Display> From<E> for Failed {
    fn from(e: E) -> Self {
        Failed(e.to_string())
    }
}

type Result<T> = std::result::Result<T, Failed>;

/// The uid of the user named `name`.
fn uid_of(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    // SAFETY: all zeroes is a valid empty `passwd`.
    let mut pwd = unsafe { std::mem::zeroed::<libc::passwd>() };
    let mut buf = vec![0 as c_char; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: the buffers outlive the call; only the uid is kept.
    let rc = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &raw mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut out,
        )
    };
    (rc == 0 && !out.is_null()).then_some(pwd.pw_uid)
}

/// Make the process safe to run on a caller's behalf: stdin, stdout and
/// stderr open, so nothing written lands in a file the caller left there;
/// every other inherited descriptor closed; private files.
fn harden() {
    // SAFETY: plain calls on this process's own descriptors and mask.
    unsafe {
        for fd in 0..3 {
            if libc::fcntl(fd, libc::F_GETFD) == -1 {
                // Takes the lowest free descriptor: this one.
                libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            }
        }
        // Its failure is left be: the helper never execs and uses no
        // descriptor it didn't open, so one left open reaches nothing.
        libc::syscall(libc::SYS_close_range, 3, u32::MAX, 0);
        libc::umask(0o077);
    }
}

/// Now, on `CLOCK_BOOTTIME`, in this boot.
fn now() -> Result<Now> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: fills `ts`.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut ts) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(Now {
        boot: boot.trim().to_owned(),
        ms: ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000,
    })
}

/// The PIN on stdin, one trailing newline dropped.
fn read_pin() -> Result<Zeroizing<Vec<u8>>> {
    let mut pin = Zeroizing::new(Vec::with_capacity(MAX_PIN + 1));
    std::io::stdin()
        .take(MAX_PIN as u64 + 1)
        .read_to_end(&mut pin)?;
    if pin.len() > MAX_PIN {
        return Err("the PIN is too long".into());
    }
    if pin.last() == Some(&b'\n') {
        pin.pop();
    }
    Ok(pin)
}

/// `status`: the line on stdout. A wait from another boot restarts here,
/// so it is saved.
fn status(store: &Store) -> Result<Exit> {
    let now = now()?;
    let mut a = store.attempts()?;
    if a.catch_up(&now) {
        store.save_attempts(&a)?;
    }
    let digits = store.pin()?.map_or(0, |p| p.digits);
    println!("{}", a.status(digits, &now).encode());
    Ok(Exit::Ok)
}

/// `verify`: the try counts, saved to the disk, before the PIN is checked,
/// so no answer comes for a try that didn't count.
fn verify(store: &Store, entered: &[u8]) -> Result<Exit> {
    let now = now()?;
    let Some(pin) = store.pin()? else {
        return Ok(Exit::NotSet);
    };
    let mut a = store.attempts()?;
    let caught_up = a.catch_up(&now);
    if !a.remaining(&now).is_zero() {
        if caught_up {
            store.save_attempts(&a)?;
        }
        return Ok(Exit::Wait);
    }
    a.fail(&now);
    store.save_attempts(&a)?;
    if !hash::verify(&pin.phc, entered)? {
        return Ok(Exit::Wrong);
    }
    store.save_attempts(&Attempts::default())?;
    Ok(Exit::Ok)
}

/// `set`: a PIN, 4 or 6 digits, kept with its length.
fn set(store: &Store, entered: &[u8]) -> Result<Exit> {
    if !hash::well_formed(entered) {
        return Err("a PIN is 4 or 6 digits".into());
    }
    store.set_pin(&Pin {
        phc: hash::hash(entered)?,
        digits: entered.len() as u8,
    })?;
    Ok(Exit::Ok)
}

fn run() -> Result<Exit> {
    // SAFETY: plain getters.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    // Running as the helper's user: the setuid bit is in place.
    if uid_of(USER) != Some(euid) {
        eprintln!("mechanix-pin-helper: not installed setuid {USER}");
        return Ok(Exit::NotSetUp);
    }
    let args = std::env::args_os()
        .skip(1)
        .map(|a| a.into_string().map_err(|_| Failed::from(USAGE)))
        .collect::<Result<Vec<String>>>()?;
    let (command, user) = match args.as_slice() {
        [command] => (command.as_str(), uid),
        [command, name] => (command.as_str(), uid_of(name).ok_or("unknown user")?),
        _ => return Err(USAGE.into()),
    };
    if !matches!(command, "status" | "verify" | "set" | "unset") {
        return Err(USAGE.into());
    }
    // Anyone but root asks about themselves only, and only root sets.
    if uid != 0 && (user != uid || matches!(command, "set" | "unset")) {
        return Err("only root sets a PIN, or names another user".into());
    }
    // Stdin is read before the lock is taken: a caller that never closes
    // it holds up no one but itself.
    let entered = match command {
        "verify" | "set" => read_pin()?,
        _ => Zeroizing::new(Vec::new()),
    };
    let store = Store::lock(Path::new(store::DIR), user)?;
    match command {
        "status" => status(&store),
        "verify" => verify(&store, &entered),
        "set" => set(&store, &entered),
        _ => {
            store.clear()?;
            Ok(Exit::Ok)
        }
    }
}

fn main() -> ExitCode {
    harden();
    let exit = run().unwrap_or_else(|Failed(e)| {
        eprintln!("mechanix-pin-helper: {e}");
        Exit::Error
    });
    ExitCode::from(exit as u8)
}
