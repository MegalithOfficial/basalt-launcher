use basalt_app::{Memory, Session, Target, parse_level};
use clap::{Parser, Subcommand, ValueEnum};
use std::process::ExitCode;

#[derive(Parser)]
#[command(arg_required_else_help = true, args_conflicts_with_subcommands = true)]
struct Cli {
    /// Print the development data directory without opening the profile.
    #[arg(long)]
    data_dir: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show the saved development settings.
    Settings,
    /// Save both limits for one section, in MiB.
    Memory {
        target: Scope,
        min_mb: u32,
        max_mb: u32,
    },
    /// Save the log capture level.
    LogLevel { level: String },
}

#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    Game,
    Server,
}

fn run() -> Result<(), basalt_app::Error> {
    let cli = Cli::parse();
    if cli.data_dir {
        println!("{}", basalt_platform::data_dir()?.display());
        return Ok(());
    }
    let mut session = Session::open()?;
    match cli.command {
        Some(Command::Memory {
            target,
            min_mb,
            max_mb,
        }) => {
            let target = match target {
                Scope::Game => Target::Game,
                Scope::Server => Target::Server,
            };
            session.save_memory(target, Memory { min_mb, max_mb })?;
        }
        Some(Command::LogLevel { level }) => session.save_log_level(parse_level(&level)?)?,
        _ => {}
    }
    for key in session.invalid_sections() {
        eprintln!("Invalid {key} settings. Using defaults until this section is saved.");
    }
    for target in [Target::Game, Target::Server] {
        let m = session.memory(target);
        println!("{target:?} memory: {}–{} MiB", m.min_mb, m.max_mb);
    }
    println!(
        "Log level: {}{}",
        session.log_level(),
        if session.log_overridden() {
            " (overridden by BASALT_LOG)"
        } else {
            ""
        }
    );
    println!(
        "Interrupted operations: {}",
        session.tasks().interrupted().len()
    );
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
