mod agents;
mod cargo;
mod cli;
mod compiled;
mod compose;
mod config;
mod containers;
mod db;
mod deps;
mod dotenv;
mod env;
mod frameworks;
mod fsx;
mod git;
mod hooks;
mod index;
mod inherit;
mod listing;
mod lock;
mod needles;
mod par;
mod path;
mod policy;
mod pool;
mod ports;
mod prepare;
mod prescan;
mod procs;
mod python;
mod relocate;
mod roles;
mod settings;
mod shell;
mod start;
mod state;
mod submodules;
mod trace;
mod ui;
mod visitors;
mod work;

fn main() -> std::process::ExitCode {
    cli::main()
}
