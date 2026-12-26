use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "shelllf-cli",
    version,
    about = "ShellLF headless LAN serial debugging client"
)]
struct Cli {
    #[command(subcommand)]
    command: TopCommand,
}

#[derive(Subcommand)]
enum TopCommand {
    /// Canonical namespace compatible with the desktop ShellLF CLI (`shelllf-cli lan debug ...`).
    Lan {
        #[command(subcommand)]
        command: LanCommand,
    },
    #[command(flatten)]
    Direct(shellrs_cli::Command),
}

#[derive(Subcommand)]
enum LanCommand {
    Debug {
        #[command(subcommand)]
        command: shellrs_cli::Command,
    },
}

fn main() {
    let command = match Cli::parse().command {
        TopCommand::Lan {
            command: LanCommand::Debug { command },
        } => command,
        TopCommand::Direct(command) => command,
    };
    let directory = std::env::var_os("SHELLRS_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            dirs::data_dir()
                .unwrap_or_else(|| ".".into())
                .join("shellrs")
        });
    let code = match shellrs_cli::run(
        command,
        &directory,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    ) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("shelllf-cli: {error}");
            255
        }
    };
    std::process::exit(code);
}
