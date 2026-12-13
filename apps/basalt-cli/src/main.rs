use basalt_app::{Memory, Session, Target, parse_level};
use clap::{Parser, Subcommand, ValueEnum};
use std::{
    io::{self, IsTerminal, Write},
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
    /// Show or update service URLs. Omitted options keep their saved values.
    Urls {
        #[arg(long)]
        manifest: Option<String>,
        #[arg(long)]
        metadata: Option<String>,
        #[arg(long)]
        libraries: Option<String>,
        #[arg(long)]
        client: Option<String>,
        #[arg(long)]
        resources: Option<String>,
        #[arg(long)]
        modrinth: Option<String>,
        #[arg(long)]
        curseforge: Option<String>,
        #[arg(long)]
        curseforge_web: Option<String>,
        #[arg(long)]
        modrinth_cdn: Option<String>,
        #[arg(long)]
        curseforge_cdn: Option<String>,
        /// Start with the built-in service URLs.
        #[arg(long)]
        reset: bool,
    },
    /// Inspect a local or remote pack.toml without installing it.
    Packwiz { source: String },
    /// Import packwiz client files into a new development instance.
    ImportPackwiz {
        source: String,
        #[arg(long)]
        name: Option<String>,
        /// Allow restricted CurseForge pages to open without the first interactive prompt.
        #[arg(long)]
        open_browser: bool,
    },
    /// List development instances.
    Instances,
    /// Resolve CurseForge projects. Uses BASALT_CURSEFORGE_API_KEY only for the official API.
    Curseforge {
        #[arg(required = true)]
        ids: Vec<u64>,
    },
    /// Resolve Modrinth projects by ID in batches.
    Projects {
        #[arg(required = true)]
        ids: Vec<String>,
    },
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
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long)]
        offline: bool,
    },
    /// Verify the asset index and summarize unique files without downloading them.
    Assets {
        id: String,
        #[arg(long)]
        offline: bool,
    },
    /// Download verified asset objects into the shared development cache.
    FetchAssets { id: String },
    /// Verify vanilla libraries for this platform without extracting or launching them.
    FetchLibraries { id: String },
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

async fn approve_downloads() -> Result<(), basalt_app::Error> {
    use basalt_app::Error;
    if !io::stdin().is_terminal() {
        return Err(Error::Browser(io::Error::other(
            "Use --open-browser to start manual downloads",
        )));
    }
    eprintln!("Press Enter to open CurseForge pages one at a time, or Ctrl+C to cancel.");
    // Keep Ctrl+C responsive even when the terminal has not sent a newline.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut input = String::new();
        let _ = send.send(io::stdin().read_line(&mut input).map(|_| input));
    });
    match receive
        .await
        .map_err(|_| Error::Cancelled)?
        .map_err(Error::Browser)?
    {
        input if input == "\n" || input == "\r\n" => Ok(()),
        _ => Err(Error::Cancelled),
    }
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
        Some(Command::Assets { id, offline }) => {
            let result = session.assets(&id, offline).await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            let plan = result.value;
            let names: usize = plan.objects.iter().map(|object| object.names.len()).sum();
            writeln!(
                out,
                "Index {}\t{} names\t{} unique files\t{} bytes",
                plan.id,
                names,
                plan.objects.len(),
                plan.total_bytes
            )?;
            return Ok(());
        }
        Some(Command::Urls {
            manifest,
            metadata,
            client,
            resources,
            modrinth,
            curseforge,
            curseforge_web,
            libraries,
            modrinth_cdn,
            curseforge_cdn,
            reset,
        }) => {
            let defaults = basalt_app::Endpoints::default();
            let mut urls = if reset {
                defaults.clone()
            } else {
                session.endpoints().clone()
            };
            let mut save = reset;
            for (field, value) in [
                (&mut urls.manifest, manifest),
                (&mut urls.metadata, metadata),
                (&mut urls.client, client),
                (&mut urls.resources, resources),
                (&mut urls.modrinth, modrinth),
                (&mut urls.curseforge, curseforge),
                (&mut urls.curseforge_web, curseforge_web),
                (&mut urls.libraries, libraries),
                (&mut urls.modrinth_cdn, modrinth_cdn),
                (&mut urls.curseforge_cdn, curseforge_cdn),
            ] {
                if let Some(value) = value {
                    *field = value.parse()?;
                    save = true;
                }
            }
            if save {
                session.save_endpoints(urls.clone())?;
            }
            writeln!(out, "Service\tCurrent\tDefault")?;
            for (key, current, default) in [
                ("manifest", urls.manifest, defaults.manifest),
                ("metadata", urls.metadata, defaults.metadata),
                ("client", urls.client, defaults.client),
                ("resources", urls.resources, defaults.resources),
                ("modrinth", urls.modrinth, defaults.modrinth),
                ("curseforge", urls.curseforge, defaults.curseforge),
                (
                    "curseforge-web",
                    urls.curseforge_web,
                    defaults.curseforge_web,
                ),
                ("libraries", urls.libraries, defaults.libraries),
                ("modrinth-cdn", urls.modrinth_cdn, defaults.modrinth_cdn),
                (
                    "curseforge-cdn",
                    urls.curseforge_cdn,
                    defaults.curseforge_cdn,
                ),
            ] {
                writeln!(out, "{key}\t{current}\t{default}")?;
            }
            return Ok(());
        }
        Some(Command::ImportPackwiz {
            source,
            name,
            open_browser,
        }) => {
            let mut approved = open_browser;
            let key = std::env::var("BASALT_CURSEFORGE_API_KEY").ok();
            let instance = session
                .import_packwiz_with_browser(
                    &source,
                    name.as_deref(),
                    key.as_deref(),
                    async {
                        let _ = tokio::signal::ctrl_c().await;
                    },
                    async |download| {
                        eprintln!(
                            "Manual download required for {}\n{}",
                            download.file.filename,
                            download.page()
                        );
                        if !approved {
                            approve_downloads().await?;
                            approved = true;
                        }
                        let watch = download.open().await?;
                        eprintln!(
                            "Watching Downloads for {}. Press Ctrl+C to cancel.",
                            download.file.filename
                        );
                        Ok(watch)
                    },
                )
                .await?;
            writeln!(
                out,
                "{}\t{}\tImported pack files. Game installation pending.",
                instance.id, instance.name
            )?;
            return Ok(());
        }
        Some(Command::Instances) => {
            for instance in session.instances()? {
                let status = instance
                    .launch_version
                    .as_deref()
                    .unwrap_or("Game installation pending");
                writeln!(out, "{}\t{}\t{}", instance.id, instance.name, status)?;
            }
            return Ok(());
        }
        Some(Command::Packwiz { source }) => {
            let preview = session.inspect_packwiz(&source).await?;
            let plan = preview.client_plan()?;
            writeln!(
                out,
                "{}\tMinecraft {}\t{} entries\t{} metafiles",
                preview.pack.name,
                preview.pack.versions["minecraft"],
                preview.files.len(),
                preview.metadata.len()
            )?;
            writeln!(
                out,
                "{} client files, {} disabled, {} server-only",
                plan.files.len(),
                plan.disabled,
                plan.server_only
            )?;
            return Ok(());
        }
        Some(Command::Curseforge { ids }) => {
            let key = std::env::var("BASALT_CURSEFORGE_API_KEY").ok();
            let results = session.curseforge_projects(&ids, key.as_deref()).await?;
            for (id, result) in ids.iter().zip(results) {
                match result {
                    Some(project) => writeln!(out, "{id}\t{}\t{}", project.slug, project.title)?,
                    None => writeln!(out, "{id}\tmissing")?,
                }
            }
            return Ok(());
        }
        Some(Command::Projects { ids }) => {
            let keys: Vec<_> = ids.iter().map(String::as_str).collect();
            let results = session.modrinth_projects(&keys).await?;
            for (id, result) in ids.iter().zip(results) {
                match result {
                    Some(project) => writeln!(out, "{id}\t{}\t{}", project.slug, project.title)?,
                    None => writeln!(out, "{id}\tmissing")?,
                }
            }
            return Ok(());
        }
        Some(command @ (Command::FetchAssets { .. } | Command::FetchLibraries { .. })) => {
            let cancel = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            let report = |p: basalt_app::CacheProgress| {
                if p.verified.is_multiple_of(100) {
                    eprintln!("Verified {}/{} files", p.verified, p.total);
                }
            };
            let result = match command {
                Command::FetchAssets { id } => session.fetch_assets(&id, cancel, report).await?,
                Command::FetchLibraries { id } => {
                    session.fetch_libraries(&id, cancel, report).await?
                }
                _ => unreachable!(),
            };
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            let p = result.value;
            writeln!(
                out,
                "{} verified files, {} reused, {} bytes",
                p.verified, p.reused, p.verified_bytes
            )?;
            return Ok(());
        }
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
        Some(Command::Version { ids, offline }) => {
            let keys: Vec<_> = ids.iter().map(String::as_str).collect();
            let result = session.version_details(&keys, offline).await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            for v in result.value {
                writeln!(out, "{}\tJava {}\t{}", v.id, v.java_major(), v.main_class)?;
            }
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
