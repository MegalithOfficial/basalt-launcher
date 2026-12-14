use basalt_app::{InstanceEdit, Loader, Memory, Session, Target, parse_level};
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

#[derive(clap::Args)]
struct UrlOptions {
    #[arg(long)]
    fabric_meta: Option<String>,
    #[arg(long)]
    quilt_meta: Option<String>,
    #[arg(long)]
    forge_maven: Option<String>,
    #[arg(long)]
    neoforge_maven: Option<String>,
    #[arg(long)]
    fabric_maven: Option<String>,
    #[arg(long)]
    quilt_maven: Option<String>,
    #[arg(long)]
    forge_promotions: Option<String>,
    #[arg(long)]
    neoforge_versions: Option<String>,
    #[arg(long)]
    manifest: Option<String>,
    #[arg(long)]
    metadata: Option<String>,
    #[arg(long)]
    adoptium: Option<String>,
    #[arg(long)]
    temurin: Option<String>,
    #[arg(long)]
    release_assets: Option<String>,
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
}

#[derive(clap::Args)]
struct LoaderOptions {
    #[arg(long, requires = "loader_version", value_parser = ["fabric","quilt","forge","neoforge"])]
    loader: Option<String>,
    #[arg(long, requires = "loader")]
    loader_version: Option<String>,
}

impl LoaderOptions {
    fn requested(self) -> Option<Loader> {
        self.loader
            .zip(self.loader_version)
            .map(|(kind, version)| Loader::Modded { kind, version })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Show or update service URLs. Omitted options keep their saved values.
    Urls(Box<UrlOptions>),
    /// Validate a Forge or NeoForge installer without executing its Java code.
    InspectInstaller {
        #[arg(value_parser=["forge","neoforge"])]
        loader: String,
        minecraft: String,
        version: String,
        #[arg(long)]
        server: bool,
        #[arg(long)]
        offline: bool,
    },
    /// List compatible loaders. Omit loader names to query all four providers.
    LoaderVersions {
        minecraft: String,
        #[arg(value_parser = ["fabric","quilt","forge","neoforge"])]
        loaders: Vec<String>,
        #[arg(long)]
        offline: bool,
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
    /// Detect and probe system and managed Java runtimes.
    ListJava,
    /// Choose a detected Java globally or for one instance. Reset to inherit the default.
    SelectJava {
        #[arg(required_unless_present = "reset", conflicts_with = "reset")]
        path: Option<std::path::PathBuf>,
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        instance: Option<String>,
    },
    /// Check Java compatibility for a Minecraft version or an imported instance.
    JavaStatus {
        #[arg(required_unless_present = "instance")]
        version: Option<String>,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        offline: bool,
    },
    /// Install Temurin. With --instance, omit the major to use the Minecraft requirement.
    InstallJava {
        #[arg(required_unless_present = "instance")]
        majors: Vec<u32>,
        #[arg(long)]
        instance: Option<String>,
    },
    /// Create an empty game directory for a known Minecraft version.
    CreateInstance {
        name: String,
        version: String,
        #[command(flatten)]
        loader: LoaderOptions,
        #[arg(long)]
        offline: bool,
    },
    /// Show requested versions, installation state and memory without network access.
    InstanceStatus { id: String },
    /// Verify and repair a Vanilla, Fabric or Quilt instance, or preview missing files.
    InstallInstance {
        id: String,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        dry_run: bool,
        /// Allow Maven files with no published checksum for this installation only.
        #[arg(long, conflicts_with = "offline")]
        allow_missing_maven_checksum: bool,
    },
    /// Change only the supplied fields. Empty notes clear the saved text.
    EditInstance {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        version: Option<String>,
        #[command(flatten)]
        loader: LoaderOptions,
        #[arg(long, conflicts_with = "loader")]
        vanilla: bool,
        #[arg(long)]
        min_mb: Option<u32>,
        #[arg(long)]
        max_mb: Option<u32>,
        /// Clear both overrides before applying any new limits.
        #[arg(long)]
        reset_memory: bool,
        #[arg(long)]
        offline: bool,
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
    /// Verify the classpath and test native extraction in a temporary launch directory.
    PrepareLibraries { id: String },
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

async fn interrupt() {
    let _ = tokio::signal::ctrl_c().await;
}

fn report_cache(progress: basalt_app::CacheProgress) {
    if progress.verified.is_multiple_of(100) {
        eprintln!("Verified {}/{} files", progress.verified, progress.total);
    }
}

fn print_cache(
    out: &mut impl Write,
    result: basalt_app::Metadata<basalt_app::CacheProgress>,
) -> io::Result<()> {
    for warning in result.warnings {
        eprintln!("Warning: {warning}");
    }
    let p = result.value;
    writeln!(
        out,
        "{} verified files, {} reused, {} bytes",
        p.verified, p.reused, p.verified_bytes
    )
}

fn print_instance(
    out: &mut impl Write,
    result: basalt_app::Metadata<basalt_app::Instance>,
) -> io::Result<()> {
    for warning in result.warnings {
        eprintln!("Warning: {warning}");
    }
    writeln!(out, "{}\t{}", result.value.id, result.value.name)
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
        Some(Command::InspectInstaller {
            loader,
            minecraft,
            version,
            server,
            offline,
        }) => {
            let side = if server {
                basalt_app::InstallerSide::Server
            } else {
                basalt_app::InstallerSide::Client
            };
            let plan = tokio::select! {
                _ = interrupt()=> return Err(basalt_app::Error::Cancelled.into()),
                plan=session.inspect_installer(loader.parse()?, &minecraft,&version,side,offline)=>plan?,
            };
            writeln!(
                out,
                "{} ({:?}) {} dependencies, {} processors",
                plan.id,
                side,
                plan.dependencies.len(),
                plan.processors.len()
            )?;
            for step in plan.processors {
                writeln!(out, "{}\t{}", step.jar, step.args.join(" "))?;
            }
            if let Some(output) = plan.patched {
                writeln!(
                    out,
                    "{}\t{}",
                    output,
                    plan.patched_sha1
                        .as_deref()
                        .unwrap_or("no published checksum")
                )?;
            }
            return Ok(());
        }
        Some(Command::LoaderVersions {
            minecraft,
            loaders,
            offline,
        }) => {
            let kinds = loaders
                .iter()
                .map(|s| s.parse::<basalt_app::LoaderKind>())
                .collect::<Result<Vec<_>, _>>()?;
            let results = session.loader_versions(&minecraft, &kinds, offline).await;
            let mut failure = None;
            for (kind, result) in results {
                let result = match result {
                    Ok(list) => list,
                    Err(e) => {
                        eprintln!("{}: {e}", kind.name());
                        failure = Some(e);
                        continue;
                    }
                };
                for warning in result.warnings {
                    eprintln!("Warning: {warning}");
                }
                let list = result.value;
                writeln!(
                    out,
                    "{} {} ({} entries) {}",
                    list.kind.name(),
                    list.minecraft,
                    list.versions.len(),
                    list.source
                )?;
                for row in list.versions {
                    writeln!(out, "{}\t{:?}", row.version, row.channel)?;
                }
            }
            if let Some(error) = failure {
                return Err(error.into());
            }
            return Ok(());
        }
        Some(Command::Urls(options)) => {
            let UrlOptions {
                fabric_meta,
                quilt_meta,
                forge_maven,
                neoforge_maven,
                fabric_maven,
                quilt_maven,
                forge_promotions,
                neoforge_versions,
                manifest,
                metadata,
                client,
                resources,
                modrinth,
                curseforge,
                curseforge_web,
                adoptium,
                temurin,
                release_assets,
                libraries,
                modrinth_cdn,
                curseforge_cdn,
                reset,
            } = *options;
            let defaults = basalt_app::Endpoints::default();
            let mut urls = if reset {
                defaults.clone()
            } else {
                session.endpoints().clone()
            };
            let mut save = reset;
            for (field, value) in [
                (&mut urls.fabric_meta, fabric_meta),
                (&mut urls.quilt_meta, quilt_meta),
                (&mut urls.forge_maven, forge_maven),
                (&mut urls.neoforge_maven, neoforge_maven),
                (&mut urls.fabric_maven, fabric_maven),
                (&mut urls.quilt_maven, quilt_maven),
                (&mut urls.forge_promotions, forge_promotions),
                (&mut urls.neoforge_versions, neoforge_versions),
                (&mut urls.manifest, manifest),
                (&mut urls.metadata, metadata),
                (&mut urls.client, client),
                (&mut urls.resources, resources),
                (&mut urls.modrinth, modrinth),
                (&mut urls.curseforge, curseforge),
                (&mut urls.curseforge_web, curseforge_web),
                (&mut urls.adoptium, adoptium),
                (&mut urls.temurin, temurin),
                (&mut urls.release_assets, release_assets),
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
                ("fabric-meta", urls.fabric_meta, defaults.fabric_meta),
                ("quilt-meta", urls.quilt_meta, defaults.quilt_meta),
                ("forge-maven", urls.forge_maven, defaults.forge_maven),
                (
                    "neoforge-maven",
                    urls.neoforge_maven,
                    defaults.neoforge_maven,
                ),
                ("fabric-maven", urls.fabric_maven, defaults.fabric_maven),
                ("quilt-maven", urls.quilt_maven, defaults.quilt_maven),
                (
                    "forge-promotions",
                    urls.forge_promotions,
                    defaults.forge_promotions,
                ),
                (
                    "neoforge-versions",
                    urls.neoforge_versions,
                    defaults.neoforge_versions,
                ),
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
                ("adoptium", urls.adoptium, defaults.adoptium),
                ("temurin", urls.temurin, defaults.temurin),
                (
                    "release-assets",
                    urls.release_assets,
                    defaults.release_assets,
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
        Some(Command::CreateInstance {
            name,
            version,
            loader,
            offline,
        }) => {
            let result = session
                .create_instance(
                    &name,
                    &version,
                    loader.requested().unwrap_or(Loader::Vanilla),
                    offline,
                )
                .await?;
            print_instance(&mut out, result)?;
            return Ok(());
        }
        Some(Command::EditInstance {
            id,
            name,
            notes,
            version,
            loader,
            vanilla,
            min_mb,
            max_mb,
            reset_memory,
            offline,
        }) => {
            let edit = InstanceEdit {
                name,
                notes,
                version,
                loader: if vanilla {
                    Some(Loader::Vanilla)
                } else {
                    loader.requested()
                },
                min_mb,
                max_mb,
                reset_memory,
            };
            print_instance(&mut out, session.edit_instance(&id, edit, offline).await?)?;
            return Ok(());
        }
        Some(Command::InstallInstance {
            id,
            offline,
            dry_run,
            allow_missing_maven_checksum,
        }) => {
            let cancel = interrupt();
            tokio::pin!(cancel);
            let plan = tokio::select! {
                _ = &mut cancel => return Err(basalt_app::Error::Cancelled.into()),
                result = session.plan_install_with_policy(&id,offline, if allow_missing_maven_checksum {basalt_app::MavenPolicy::AllowMissingOnce} else {basalt_app::MavenPolicy::RequireChecksum}) => result?,
            };
            for warning in plan.warnings {
                eprintln!("Warning: {warning}");
            }
            if dry_run {
                let preview = tokio::select! {
                    _ = &mut cancel => return Err(basalt_app::Error::Cancelled.into()),
                    result = plan.value.preview() => result?,
                };
                writeln!(
                    out,
                    "{} cache files, {} missing or invalid ({} bytes), {} bytes of resource copies, {} bytes of index writes",
                    preview.files,
                    preview.missing.len(),
                    preview.missing_bytes,
                    preview.copy_bytes,
                    preview.index_bytes
                )?;
                if preview.unverified_bytes > 0 {
                    writeln!(
                        out,
                        "{} bytes of unverified private downloads",
                        preview.unverified_bytes
                    )?;
                }
                for path in preview.missing {
                    writeln!(out, "{}", path.display())?;
                }
            } else {
                let p = session
                    .install_instance(plan.value, cancel, report_cache)
                    .await?;
                writeln!(
                    out,
                    "{} verified files, {} bytes reused, {} bytes fetched",
                    p.verified,
                    p.reused_bytes,
                    p.verified_bytes - p.reused_bytes
                )?;
                if p.unverified_bytes > 0 {
                    writeln!(
                        out,
                        "{} additional unverified bytes fetched privately",
                        p.unverified_bytes
                    )?;
                }
            }
            return Ok(());
        }
        Some(Command::InstanceStatus { id }) => {
            let status = session.instance_status(&id)?;
            let item = status.instance;
            writeln!(out, "{}\t{}", item.id, item.name)?;
            for (component, version) in item.versions {
                writeln!(out, "Requested {component}\t{version}")?;
            }
            writeln!(out, "Installation\t{:?}", status.installation)?;
            writeln!(
                out,
                "Game directory\t{}",
                if status.game_present {
                    "present"
                } else {
                    "missing"
                }
            )?;
            writeln!(
                out,
                "Last launch profile\t{}",
                item.launch_version.as_deref().unwrap_or("none")
            )?;
            if let Some(installed) = item.installed_versions {
                for (component, version) in installed {
                    writeln!(out, "Installed {component}\t{version}")?;
                }
            }
            writeln!(out, "Packwiz metadata\t{:?}", status.packwiz)?;
            writeln!(
                out,
                "Memory\t{}–{} MiB",
                status.memory.min_mb, status.memory.max_mb
            )?;
            writeln!(
                out,
                "Running\t{}",
                status
                    .running
                    .map_or("unknown", |v| if v { "yes" } else { "no" })
            )?;
            if let Some(id) = status.active_task {
                writeln!(out, "Active task\t{id}")?;
            }
            if let Some(id) = status.interrupted_task {
                writeln!(out, "Interrupted task\t{id}")?;
            }
            if let Some(notes) = item.notes {
                let notes: String = notes
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
                writeln!(out, "Notes\t{notes}")?;
            }
            return Ok(());
        }
        Some(Command::Instances) => {
            for instance in session.instances()? {
                writeln!(
                    out,
                    "{}\t{}\t{:?}",
                    instance.id,
                    instance.name,
                    instance.installation()
                )?;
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
        Some(Command::ListJava) => {
            for java in session.list_java().await? {
                writeln!(out, "Java {}\t{}", java.major, java.path.display())?;
            }
            return Ok(());
        }
        Some(Command::SelectJava { path, instance, .. }) => {
            session
                .select_java(instance.as_deref(), path.as_deref())
                .await?;
            return Ok(());
        }
        Some(Command::JavaStatus {
            version,
            instance,
            offline,
        }) => {
            let result = session
                .java_status(version.as_deref(), instance.as_deref(), offline)
                .await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            let status = result.value;
            writeln!(
                out,
                "Requires Java {}\tcompatible={}",
                status.required,
                status.compatible()
            )?;
            if let Some(java) = status.selected {
                writeln!(out, "Java {}\t{}", java.major, java.path.display())?;
            }
            return Ok(());
        }
        Some(Command::InstallJava {
            mut majors,
            instance,
        }) => {
            if let Some(id) = instance.as_deref()
                && majors.is_empty()
            {
                let result = session.install_instance_java(id, interrupt()).await?;
                for warning in result.warnings {
                    eprintln!("Warning: {warning}");
                }
                writeln!(
                    out,
                    "Java {}\t{}",
                    result.value.major,
                    result.value.path.display()
                )?;
                return Ok(());
            }
            majors.sort_unstable();
            majors.dedup();
            if instance.is_some() && majors.len() != 1 {
                return Err("Select exactly one Java major for an instance".into());
            }
            for major in majors {
                let path = session
                    .install_java(major, instance.as_deref(), interrupt())
                    .await?;
                writeln!(out, "Java {major}\t{}", path.display())?;
            }
            return Ok(());
        }
        Some(Command::PrepareLibraries { id }) => {
            let result = session
                .prepare_libraries(&id, interrupt(), report_cache)
                .await?;
            for warning in result.warnings {
                eprintln!("Warning: {warning}");
            }
            writeln!(
                out,
                "{} classpath entries, {} temporary native files",
                result.value.classpath.len(),
                result.value.native_files
            )?;
            return Ok(());
        }
        Some(Command::FetchAssets { id }) => {
            print_cache(
                &mut out,
                session.fetch_assets(&id, interrupt(), report_cache).await?,
            )?;
            return Ok(());
        }
        Some(Command::FetchLibraries { id }) => {
            print_cache(
                &mut out,
                session
                    .fetch_libraries(&id, interrupt(), report_cache)
                    .await?,
            )?;
            return Ok(());
        }
        Some(Command::FetchClient { id }) => {
            let result = session.fetch_client(&id, interrupt()).await?;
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
