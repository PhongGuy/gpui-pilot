//! The `gpui-pilot` binary: an MCP server that drives a GPUI app's pilot host.

// ToolError carries a whole PilotError; it only travels on the cold failure path.
#![allow(clippy::result_large_err)]

mod backend;
mod bound;
mod budget;
mod config;
mod driver;
mod driver_thread;
mod error;
mod launch;
mod params;
mod procs;
mod project;
mod redact;
mod server;
mod stage;
mod summary;

use std::process::ExitCode;

use rmcp::ServiceExt;

use crate::driver::Driver;
use crate::driver_thread::DriverThread;
use crate::launch::{Timeouts, temp_root};
use crate::server::PilotServer;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("mcp") | None => match serve() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("gpui-pilot: {error}");
                ExitCode::from(1)
            }
        },
        Some("session-agent") => gpui_pilot_session::agent::run(std::env::args_os().skip(2)),
        Some("--version" | "-V") => {
            println!("gpui-pilot {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!(
                "gpui-pilot: unknown command `{other}`; usage: gpui-pilot [mcp] | gpui-pilot --version | gpui-pilot session-agent [--env NAME=VALUE | --pin DEV:INO:/PATH]... -- PROGRAM [ARG]..."
            );
            ExitCode::from(2)
        }
    }
}

/// Serves MCP over stdio until the client disconnects, then waits for the driver thread to drop
/// the driver, whose process group takes any running app with it.
fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::current_dir()?;
    let driver = Driver::new(
        root,
        temp_root(std::env::var_os("TMPDIR")),
        Timeouts::default(),
    );
    let (driver, driver_thread) = DriverThread::start(driver)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let served: Result<(), Box<dyn std::error::Error>> = runtime.block_on(async {
        PilotServer::new(driver)
            .serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
        Ok(())
    });
    // Dropping the runtime drops any call still holding a handle, so the thread's queue ends.
    drop(runtime);
    driver_thread
        .join()
        .map_err(|_| "the driver thread panicked during teardown")?;
    served
}
