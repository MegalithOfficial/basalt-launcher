use basalt_app::{Memory, Session, Target, parse_level};
use clap::{Parser, Subcommand, ValueEnum};
use std::{
    io::{self, Write},
    process::ExitCode,
};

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
    /// List Minecraft releases, newest first.
    Versions {
        /// Include snapshots and historical builds.
        #[arg(long)]
        snapshots: bool,
        #[arg(long)]
        offline: bool,
    },
    /// Verify Minecraft version metadata and show the required Java major.
    Version {
        id: String,
        #[arg(long)]
        offline: bool,
    },
    /// Download and verify a Minecraft client JAR without starting it.
    FetchClient { id: String },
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

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let cli = Cli::parse();
    if cli.data_dir {
        writeln!(out, "{}", basalt_platform::data_dir()?.display())?;
        return Ok(());
    }
    let mut session = Session::open()?;
    match cli.command {
        Some(Command::FetchClient { id }) => {
            let result = session
                .fetch_client(&id, async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            writeln!(out, "{}", result.value.display())?;
            return Ok(());
        }
        Some(Command::Versions { offline, snapshots }) => {
            let catalog = session.catalog(offline).await?;
            for warning in catalog.warnings {
                eprintln!("Warning: {warning}");
            }
            for v in catalog.value.list(snapshots) {
                writeln!(out, "{}\t{}\t{}", v.id, v.kind, v.release_time)?;
            }
            return Ok(());
        }
        Some(Command::Version { id, offline }) => {
            let result = session.version(&id, offline).await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            let v = result.value;
            writeln!(out, "{}\tJava {}\t{}", v.id, v.java_major(), v.main_class)?;
            return Ok(());
        }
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
        writeln!(out, "{target:?} memory: {}–{} MiB", m.min_mb, m.max_mb)?;
    }
    writeln!(
        out,
        "Log level: {}{}",
        session.log_level(),
        if session.log_overridden() {
            " (overridden by BASALT_LOG)"
        } else {
            ""
        }
    )?;
    writeln!(
        out,
        "Interrupted operations: {}",
        session.tasks().interrupted().len()
    )?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
