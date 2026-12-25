//! `tt-cache`: for now its cache service, the package stores, the Docker layers, .NET uploads and the start of sccache. `bin/tt-cache` still
//! plans and runs, and calls this program.
//!
//! A cache that cannot be used is a warning, never a failed build: every command here succeeds unless it was called the wrong way.

mod access;
mod dotnet;
mod env;
mod job;
mod layers;
mod remote;
mod sccache;
mod service;
mod shell;
mod stop;
mod storage_settings;
mod store;

use std::process::ExitCode;

const USAGE: &str = "usage: tt-cache service start|stop|env|sizes <hash-file>
       tt-cache store restore|save|bench pnpm|uv|nuget <lockfile>...
       tt-cache store restore-all|save-all <repository> <manifest.json> <log folder>
       tt-cache layers key <image> <base-image> [word]...
       tt-cache layers restore|save <name> <folder>
       tt-cache dotnet save <run folder> <entries folder>
       tt-cache sccache start|stop";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["service", "start"] => service::start(&env::Env::read()),
        ["service", "serve"] => service::serve().await,
        ["service", "stop"] => service::stop(&env::Env::read()),
        ["service", "env"] => service::env(&env::Env::read()),
        ["service", "sizes", file] => service::sizes(&env::Env::read(), file.as_ref()).await,
        ["store", action, ..] if store::run(action, &args[2..]).await => {}
        ["dotnet", "save", run, entries] => dotnet::save(&env::Env::read(), run.as_ref(), entries.as_ref()).await,
        ["sccache", "start"] => sccache::start(&env::Env::read()).await,
        ["sccache", "stop"] => sccache::stop(&env::Env::read()).await,
        ["layers", action, ..] if layers::run(action, &args[2..]).await => {}
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
