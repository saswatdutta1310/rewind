use clap::Parser;

mod cli;
mod diff;
mod run;
mod search;
#[cfg_attr(not(test), allow(dead_code))]
mod snapshot;
#[cfg_attr(not(test), allow(dead_code))]
mod store;
mod ui;
mod watcher;

fn main() {
    ui::init();
    let args = cli::Cli::parse();
    if let Err(err) = cli::run(args) {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
