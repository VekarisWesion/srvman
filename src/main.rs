mod config;
mod ctl;
mod socket;
mod specifier;
mod srvman;

use std::env;
use std::path::Path;

fn main() {
    let mut args: Vec<String> = env::args().collect();
    let program = args.remove(0);
    let name = Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let via_subcommand = args.first().map(String::as_str) == Some("ctl");

    let code = if name == "srvmanctl" || name == "srvman-ctl" || via_subcommand {
        if via_subcommand {
            args.remove(0);
        }
        ctl::run(args)
    } else {
        srvman::run(args)
    };
    std::process::exit(code);
}
