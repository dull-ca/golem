use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clap::Parser;
use golem_usersd::{server, watch, SystemHost, Usersd};
use usersd_wire::{DECLARATION_DIR, SOCKET_PATH};

const DEBOUNCE: Duration = Duration::from_millis(500);
const DECLARATION_DIR_MODE: u32 = 0o755;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Keep host accounts in step with golem user and group declarations"
)]
struct Cli {
    #[arg(long, default_value = DECLARATION_DIR)]
    declarations: PathBuf,
    #[arg(long, default_value = SOCKET_PATH)]
    socket: PathBuf,
    #[arg(long, default_value = "/var/lib/golem-usersd")]
    state: PathBuf,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("golem-usersd: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    if !cli.declarations.exists() {
        std::fs::create_dir_all(&cli.declarations)?;
        std::fs::set_permissions(
            &cli.declarations,
            std::fs::Permissions::from_mode(DECLARATION_DIR_MODE),
        )?;
    }
    let usersd = Arc::new(Usersd::new(
        &cli.declarations,
        &cli.state,
        Arc::new(SystemHost),
    ));
    let watcher = watch::Watcher::arm(&cli.declarations)?;
    let listener = server::bind(&cli.socket)?;
    usersd.sync();

    let syncing = Arc::clone(&usersd);
    thread::spawn(move || {
        if let Err(error) = watcher.run(DEBOUNCE, || {
            syncing.sync();
        }) {
            eprintln!("golem-usersd: watch stopped: {error}");
            std::process::exit(1);
        }
    });

    server::serve(listener, usersd);
    Ok(())
}
