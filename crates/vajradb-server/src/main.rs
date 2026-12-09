//! `vajradb-server`: the historian (see the library, `src/lib.rs`, for what it does). Usage:
//! see `USAGE`, or `vajradb-server --help`.

use std::process::ExitCode;

use vajradb_server::{Config, Server};

fn main() -> ExitCode {
    let config = match Config::parse(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("vajradb-server: {e}");
            return ExitCode::from(2);
        }
    };
    // Multi-threaded even with one worker: MCP and SQL use `block_in_place`, which needs it.
    // The blocking pool keeps tokio's defaults (see docs/design.md, Deployment).
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = config.threads {
        runtime.worker_threads(n);
    }
    let runtime = match runtime.enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("vajradb-server: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(async { Server::open(config).await?.serve().await }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vajradb-server: {e}");
            ExitCode::FAILURE
        }
    }
}
