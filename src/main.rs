use std::process::exit;

use yeelight::cli::{self, ParseError};
use yeelight::daemon::spawn_detached;
use yeelight::log::Log;
use yeelight::state::{mono_ms, Store};
use yeelight::worker;

/// The client: merge the request into the state, start a worker if none runs,
/// and exit at once. It must start no threads, since it may fork.
fn main() {
    let args = match cli::parse_args(std::env::args()) {
        Ok(args) => args,
        Err(ParseError::Info(text)) => {
            print!("{text}");
            exit(0);
        }
        Err(ParseError::Invalid(e)) => {
            eprintln!("{e}");
            exit(2);
        }
    };
    let store = Store { dir: args.state_dir.clone(), host: args.host.clone() };
    if let Err(e) = client(&store, &args) {
        eprintln!("yeelight {}: {e}", args.host);
        exit(1);
    }
}

fn client(store: &Store, args: &cli::Args) -> std::io::Result<()> {
    let locked = store.lock()?;
    let (mut state, corrupt) = locked.read_checked();
    if corrupt {
        Log::open(&args.log).warn(&args.host, "state file corrupt, starting from empty state");
    }
    state.merge(&args.parts, mono_ms());
    locked.write(&state)?;

    // Still under state.lock: a worker that is exiting releases worker.lock
    // under state.lock only after seeing nothing pending, so either it sees
    // this request or this client gets the lock.
    if let Some(lock) = store.try_worker_lock()? {
        let fd = lock.raw_fd();
        let (port, timings, log_path) = (args.port, args.timings.clone(), args.log.clone());
        // The parent drops the closure unrun, which closes its copy of the
        // worker lock without unlocking; the child keeps the lock.
        spawn_detached(fd, &args.log, move || {
            let mut log = Log::open(&log_path);
            worker::run(store, lock, port, &timings, &mut log);
        })?;
    }
    // Explicit LOCK_UN, so release does not wait for the child to close its copy.
    drop(locked);
    Ok(())
}
