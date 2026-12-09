use std::io::Write as _;

use gworkspace_mcp::cli::{self, Command};

fn main() {
    let command = match cli::parse_args(std::env::args().skip(1)) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("Error: {err}");
            let _ = std::io::stderr().flush();
            std::process::exit(2);
        }
    };

    match command {
        Command::Help => {
            cli::print_help();
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        Command::Version => {
            cli::print_version();
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        Command::Serve | Command::Auth(_) => {}
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("FATAL: failed to initialize async runtime: {err}");
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    };

    let res = match command {
        Command::Serve => rt.block_on(gworkspace_mcp::server::run_stdio()),
        Command::Auth(opts) => rt.block_on(cli::run_auth(opts)),
        Command::Help | Command::Version => Ok(()),
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    // Exit directly without destroying the runtime so a blocked stdin read thread
    // never stalls process termination.
    match res {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            eprintln!("FATAL: {err}");
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    }
}
