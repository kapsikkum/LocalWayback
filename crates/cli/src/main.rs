//! `localwayback` command-line interface.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use localwayback_admin::register_admin_jobs;
use localwayback_app::jobs::{PreviewPurger, register_preview_jobs};
use localwayback_app::preview::build_preview_service;
use localwayback_core::config::Config;
use localwayback_core::db;
use localwayback_core::jobs::{JobQueue, JobRegistry, JobRunner, RunnerConfig};
use localwayback_core::repos::{collections, replicas, tiers, users};
use localwayback_core::search;
use localwayback_crawl::model::FrontierState;
use localwayback_crawl::service::SeedEntry;
use localwayback_crawl::{CrawlService, MatchKind, NewSeed, Scope, SeedKind};
use localwayback_export::{BuildOptions, ExportFormat, ExportScope, ExportService, build, tar};
use localwayback_git::jobs::{GIT_REPO_SYNC, GIT_THREAD_SYNC, register_git_jobs};
use localwayback_git::{GitService, GitSettings, store as git_store};
use localwayback_ia::jobs::register_ia_jobs;
use localwayback_ia::register_capture_thumb_job;
use localwayback_ia::service::{CdxRequest, IaService, ItemRequest};
use localwayback_ingest::jobs::register_ingest_jobs;
use localwayback_ingest::{ImportOptions, IngestService, import_dir};
use localwayback_storage::StorageRouter;
use localwayback_storage::jobs::{BlobGcHandler, register_storage_jobs};
use localwayback_torrent::dht::{self, repo as dht_repo};
use localwayback_torrent::gate::{self, WARNING as TORRENT_WARNING};
use localwayback_torrent::{DhtService, TorrentService, register_dht_jobs};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "localwayback",
    version,
    about = "Self-hosted archive and Wayback Machine"
)]
struct Cli {
    /// Path to config.toml (also `$LW_CONFIG`).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Role {
    /// HTTP server only. Run one or more behind a load balancer.
    Web,
    /// Job workers and the crawl scheduler, without HTTP.
    Worker,
    /// Both HTTP and workers in one process (default).
    All,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP server, job workers and scheduler.
    Serve {
        /// Override `server.bind` (e.g. 127.0.0.1:8420).
        #[arg(long)]
        bind: Option<String>,
        /// Process role: web, worker or all.
        #[arg(long, value_enum, default_value_t = Role::All)]
        role: Role,
        /// Use the local SQLite database instead of the default PostgreSQL URL.
        #[arg(long)]
        sqlite: bool,
    },
    /// Apply database migrations.
    Migrate,
    /// Check configuration, database, migrations and tier health.
    Doctor {
        /// Adopt orphan files, mark missing replicas and quarantine mismatches.
        #[arg(long)]
        fix: bool,
    },
    /// Walk a directory and ingest its files.
    Import {
        #[command(subcommand)]
        command: ImportCommand,
    },
    /// Rebuild the full-text index from canonical tables.
    Reindex,
    /// Record consent for torrent and DHT activity.
    Setup {
        #[command(subcommand)]
        command: SetupCommand,
    },
    /// Torrent metadata archive (no swarm or DHT traffic).
    Torrent {
        #[command(subcommand)]
        command: TorrentCommand,
    },
    /// Upload maintenance.
    Upload {
        #[command(subcommand)]
        command: UploadCommand,
    },
    /// Blob maintenance.
    Blob {
        #[command(subcommand)]
        command: BlobCommand,
    },
    /// PAR2-style Reed-Solomon parity for critical blobs.
    Parity {
        #[command(subcommand)]
        command: ParityCommand,
    },
    /// Storage tier maintenance.
    Tier {
        #[command(subcommand)]
        command: TierCommand,
    },
    /// Configuration helpers.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage local accounts.
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
    /// Manage API bearer tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Mirror repositories and archive their issues and pull requests.
    Git {
        #[command(subcommand)]
        command: GitCommand,
    },
    /// Internet Archive ingest.
    Ia {
        #[command(subcommand)]
        command: IaCommand,
    },
    /// Polite live crawling (disabled unless `[crawl] enabled = true`).
    Crawl {
        #[command(subcommand)]
        command: CrawlCommand,
    },
    /// WARC files.
    Warc {
        #[command(subcommand)]
        command: WarcCommand,
    },
    /// Build an archive export (BagIt or JSONL metadata).
    Export {
        #[command(subcommand)]
        command: ExportCommand,
    },
}

#[derive(Debug, Subcommand)]
enum UserCommand {
    /// Create an account. Prompts for a password on the terminal.
    Add {
        username: String,
        /// admin | curator | uploader | viewer
        #[arg(long, default_value = "viewer")]
        role: String,
    },
    /// Replace a password. Prompts on the terminal.
    Passwd { username: String },
    /// List accounts without password material.
    List,
    /// Disable an account and revoke its sessions.
    Disable { username: String },
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a bearer token. The secret is printed once.
    Create {
        #[arg(long)]
        user: String,
        #[arg(long)]
        name: String,
        /// Comma-separated: read, write, admin
        #[arg(long, default_value = "read")]
        scopes: String,
        /// Lifetime in days; omit for a non-expiring token.
        #[arg(long)]
        expires_days: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum IaCommand {
    /// Download and ingest one Internet Archive item.
    Item {
        identifier: String,
        #[arg(long)]
        collection: Option<String>,
        /// Comma-separated globs, e.g. *.flac,*.txt
        #[arg(long)]
        files: Option<String>,
        /// Comma-separated tags.
        #[arg(long)]
        tags: Option<String>,
        /// Only fetch metadata and print the file plan.
        #[arg(long)]
        dry_run: bool,
    },
    /// Backfill titles and thumbnails for existing HTML captures.
    Thumbs {
        /// Resume after this capture id cursor.
        #[arg(long)]
        after: Option<String>,
        /// Page size, 1..=500.
        #[arg(long, default_value_t = 500)]
        limit: i64,
    },
    /// Import a CDX range.
    Cdx {
        pattern: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value = "prefix")]
        match_type: String,
        #[arg(long)]
        collapse: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(long)]
        max_captures: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum CrawlCommand {
    /// Create a seed.
    Add {
        /// Entry URL, sitemap, feed, CDX pattern, item id or file path.
        #[arg(long)]
        seed: String,
        #[arg(long)]
        name: Option<String>,
        /// url | sitemap | feed | ia_cdx | warc | manifest | local_list
        #[arg(long, default_value = "url")]
        kind: String,
        /// prefix | host | domain | regex
        #[arg(long = "match", default_value = "prefix")]
        match_kind: String,
        #[arg(long)]
        max_pages: Option<u64>,
        #[arg(long)]
        max_depth: Option<u32>,
        #[arg(long)]
        max_bytes: Option<u64>,
        #[arg(long)]
        max_duration: Option<u64>,
        /// Extra glob patterns that must match.
        #[arg(long = "include")]
        include: Vec<String>,
        /// Glob patterns that are never fetched.
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        /// Schedule in UTC: @hourly, @daily, @weekly, @monthly, @yearly or a
        /// 5-field cron (`*`, numbers, ranges, lists, `*/n`). `serve` starts due seeds.
        #[arg(long)]
        schedule: Option<String>,
        /// Only save pages on the seed host. The pictures and styles those pages
        /// use are still fetched when they live on another host.
        #[arg(long)]
        same_host: bool,
    },
    /// Start a run. Without a job worker, use --foreground.
    Run {
        seed_id: String,
        #[arg(long)]
        foreground: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show seeds, runs and host state.
    Status {
        #[arg(long)]
        seed: Option<String>,
    },
    /// Pause a seed and its active run.
    Pause { seed_id: String },
    /// Resume a paused seed.
    Resume { seed_id: String },
    /// Concatenate a run's WARC segments.
    ExportWarc {
        run_id: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// List frontier rows for a run.
    ListUrls {
        run_id: String,
        /// queued | inflight | done | skipped | failed
        #[arg(long)]
        state: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum GitCommand {
    /// Register a repository URL and run its first mirror sync.
    Add {
        url: String,
        #[arg(long, default_value = "default")]
        source: String,
    },
    /// Sync one repository by id, owner/name, or URL.
    Sync {
        repo: String,
        /// Also archive GitHub releases (or update them if already archived).
        #[arg(long)]
        releases: bool,
        /// Also mirror `<owner>/<repo>.wiki.git` and archive its pages.
        #[arg(long)]
        wiki: bool,
        /// Also archive GitHub Discussions over GraphQL (needs GIT_TOKEN or a
        /// source secret). Overrides `include_discussions` for this run only.
        #[arg(long)]
        discussions: bool,
    },
    /// List mirrored repositories.
    List,
}

#[derive(Debug, Subcommand)]
enum WarcCommand {
    /// Store a .warc/.warc.gz and index its response records.
    Import {
        file: PathBuf,
        #[arg(long)]
        collection: Option<String>,
        #[arg(long)]
        tags: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ExportCommand {
    /// Build a BagIt 1.0 bag and write it as a tar file.
    Bagit {
        /// Collection slug or ULID. Omit for the whole archive.
        #[arg(long)]
        collection: Option<String>,
        /// Item ULID. Omit for the whole archive.
        #[arg(long)]
        item: Option<String>,
        /// Write the archive tar here.
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a streamed JSONL metadata export.
    Jsonl {
        /// Collection slug or ULID. Omit for the whole archive.
        #[arg(long)]
        collection: Option<String>,
        /// Item ULID. Omit for the whole archive.
        #[arg(long)]
        item: Option<String>,
        /// Write the JSONL file here.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum BlobCommand {
    /// Recompute stored digests and update replica state.
    Verify {
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        hash: Option<String>,
        #[arg(long, default_value_t = 0)]
        limit: i64,
    },
}

#[derive(Debug, Subcommand)]
enum ParityCommand {
    /// Create parity shards for one blob (off unless `[parity] enabled`).
    Create {
        /// Full or unique-prefix BLAKE3 hash.
        blob: String,
        /// Collection slug recorded as the reason for the cost.
        #[arg(long)]
        collection: Option<String>,
        /// Print the shard geometry without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Re-read every shard of a set or blob and repair nothing.
    Verify {
        /// Set id or blob hash.
        reference: String,
        /// Report only; do not update the recorded set state.
        #[arg(long)]
        dry_run: bool,
    },
    /// Reconstruct missing or corrupt shards from the survivors.
    Repair {
        /// Set id or blob hash.
        reference: String,
        /// Report what would be rebuilt without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// List parity sets and their states.
    Status {
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
}

#[derive(Debug, Subcommand)]
enum TierCommand {
    /// Write/read/delete a canary object on each tier.
    Probe {
        #[arg(long)]
        tier: Option<String>,
    },
    /// Enqueue age-based migration from one tier to another.
    Migrate {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long, default_value_t = 30)]
        older_than_days: i64,
        #[arg(long, default_value_t = 100)]
        limit: i64,
        #[arg(long)]
        delete_source: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ImportCommand {
    /// Import a directory tree (respects .gitignore/.ignore, skips symlinks).
    Dir {
        path: PathBuf,
        #[arg(long)]
        collection: Option<String>,
        /// Comma-separated tags, e.g. year:1998,medium:zine
        #[arg(long)]
        tags: Option<String>,
        #[arg(long)]
        placement: Option<String>,
        #[arg(long)]
        pinned: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TorrentCommand {
    /// Index one .torrent file, a magnet URI, or an Internet Archive torrent.
    Add {
        /// Path to a .torrent file.
        file: Option<PathBuf>,
        /// Magnet URI to index (metadata-only until resolved).
        #[arg(long, value_name = "URI")]
        magnet: Option<String>,
        /// Internet Archive identifier whose _archive.torrent should be fetched.
        #[arg(long, value_name = "IDENTIFIER")]
        ia: Option<String>,
    },
    /// Show the indexed metadata for one info hash.
    Show { infohash: String },
    /// Start, stop or inspect the DHT observer.
    Dht {
        #[command(subcommand)]
        command: DhtCommand,
    },
    /// Manage the DHT infohash blocklist.
    Blocklist {
        #[command(subcommand)]
        command: BlocklistCommand,
    },
}

#[derive(Debug, Subcommand)]
enum DhtCommand {
    /// Resume DHT jobs and ensure one crawl batch is queued.
    Start,
    /// Pause DHT jobs and cancel queued batches.
    Stop,
    /// Print effective state, node id, queue depth and discovery counts.
    Status,
}

#[derive(Debug, Subcommand)]
enum BlocklistCommand {
    /// Add one SHA-1 infohash.
    Add {
        infohash: String,
        #[arg(long, default_value = "operator")]
        reason: String,
    },
    /// List blocklisted infohashes.
    List {
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },
}

#[derive(Debug, Subcommand)]
enum SetupCommand {
    /// Record the legal-risk acknowledgement for torrent metadata indexing.
    Torrents {
        #[arg(long)]
        accept_risk: bool,
    },
    /// Record the separate DHT swarm-observation acknowledgement.
    Dht {
        #[arg(long)]
        accept_risk: bool,
    },
}

#[derive(Debug, Subcommand)]
enum UploadCommand {
    /// Expire stale upload sessions and remove their temp files.
    Sweep,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Parse and validate the configuration.
    Check,
}

#[tokio::main]
async fn main() {
    init_tracing();
    if let Err(err) = run().await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Serve { bind, role, sqlite } => {
            serve(cli.config.as_deref(), bind, role, sqlite).await
        }
        Command::Migrate => migrate(cli.config.as_deref()).await,
        Command::Doctor { fix } => doctor(cli.config.as_deref(), fix).await,
        Command::Import { command } => match command {
            ImportCommand::Dir {
                path,
                collection,
                tags,
                placement,
                pinned,
            } => {
                import_dir_cmd(
                    cli.config.as_deref(),
                    path,
                    collection,
                    tags,
                    placement,
                    pinned,
                )
                .await
            }
        },
        Command::Reindex => reindex(cli.config.as_deref()).await,
        Command::Setup { command } => match command {
            SetupCommand::Torrents { accept_risk } => {
                setup_torrents_cmd(cli.config.as_deref(), accept_risk).await
            }
            SetupCommand::Dht { accept_risk } => {
                setup_dht_cmd(cli.config.as_deref(), accept_risk).await
            }
        },
        Command::Torrent { command } => match command {
            TorrentCommand::Add { file, magnet, ia } => {
                torrent_add_cmd(cli.config.as_deref(), file, magnet, ia).await
            }
            TorrentCommand::Show { infohash } => {
                torrent_show_cmd(cli.config.as_deref(), &infohash).await
            }
            TorrentCommand::Dht { command } => {
                torrent_dht_cmd(cli.config.as_deref(), command).await
            }
            TorrentCommand::Blocklist { command } => {
                torrent_blocklist_cmd(cli.config.as_deref(), command).await
            }
        },
        Command::Upload {
            command: UploadCommand::Sweep,
        } => upload_sweep(cli.config.as_deref()).await,
        Command::Blob {
            command: BlobCommand::Verify { tier, hash, limit },
        } => blob_verify(cli.config.as_deref(), tier, hash, limit).await,
        Command::Parity { command } => parity_cmd(cli.config.as_deref(), command).await,
        Command::Tier {
            command: TierCommand::Probe { tier },
        } => tier_probe(cli.config.as_deref(), tier).await,
        Command::Tier {
            command:
                TierCommand::Migrate {
                    from,
                    to,
                    older_than_days,
                    limit,
                    delete_source,
                },
        } => {
            tier_migrate(
                cli.config.as_deref(),
                from,
                to,
                older_than_days,
                limit,
                delete_source,
            )
            .await
        }
        Command::Config {
            command: ConfigCommand::Check,
        } => config_check(cli.config.as_deref()),
        Command::User { command } => match command {
            UserCommand::Add { username, role } => {
                user_add(cli.config.as_deref(), &username, &role).await
            }
            UserCommand::Passwd { username } => user_passwd(cli.config.as_deref(), &username).await,
            UserCommand::List => user_list(cli.config.as_deref()).await,
            UserCommand::Disable { username } => {
                user_disable(cli.config.as_deref(), &username).await
            }
        },
        Command::Token { command } => match command {
            TokenCommand::Create {
                user,
                name,
                scopes,
                expires_days,
            } => token_create(cli.config.as_deref(), &user, &name, &scopes, expires_days).await,
        },
        Command::Git { command } => match command {
            GitCommand::Add { url, source } => git_add(cli.config.as_deref(), &url, &source).await,
            GitCommand::Sync {
                repo,
                releases,
                wiki,
                discussions,
            } => git_sync(cli.config.as_deref(), &repo, releases, wiki, discussions).await,
            GitCommand::List => git_list(cli.config.as_deref()).await,
        },
        Command::Ia { command } => match command {
            IaCommand::Item {
                identifier,
                collection,
                files,
                tags,
                dry_run,
            } => {
                ia_item_cmd(
                    cli.config.as_deref(),
                    identifier,
                    collection,
                    files,
                    tags,
                    dry_run,
                )
                .await
            }
            IaCommand::Thumbs { after, limit } => {
                ia_thumbs_cmd(cli.config.as_deref(), after, limit).await
            }
            IaCommand::Cdx {
                pattern,
                from,
                to,
                match_type,
                collapse,
                limit,
                max_captures,
            } => {
                ia_cdx_cmd(
                    cli.config.as_deref(),
                    pattern,
                    from,
                    to,
                    match_type,
                    collapse,
                    limit,
                    max_captures,
                )
                .await
            }
        },
        Command::Crawl { command } => match command {
            CrawlCommand::Add {
                seed,
                name,
                kind,
                match_kind,
                max_pages,
                max_depth,
                max_bytes,
                max_duration,
                include,
                exclude,
                schedule,
                same_host,
            } => {
                crawl_add(
                    cli.config.as_deref(),
                    CrawlAddArgs {
                        seed,
                        name,
                        kind,
                        match_kind,
                        max_pages,
                        max_depth,
                        max_bytes,
                        max_duration,
                        include,
                        exclude,
                        schedule,
                        same_host,
                    },
                )
                .await
            }
            CrawlCommand::Run {
                seed_id,
                foreground,
                dry_run,
            } => crawl_run(cli.config.as_deref(), &seed_id, foreground, dry_run).await,
            CrawlCommand::Status { seed } => crawl_status(cli.config.as_deref(), seed).await,
            CrawlCommand::Pause { seed_id } => {
                crawl_set_paused(cli.config.as_deref(), &seed_id, true).await
            }
            CrawlCommand::Resume { seed_id } => {
                crawl_set_paused(cli.config.as_deref(), &seed_id, false).await
            }
            CrawlCommand::ExportWarc { run_id, out } => {
                crawl_export(cli.config.as_deref(), &run_id, &out).await
            }
            CrawlCommand::ListUrls { run_id, state } => {
                crawl_list_urls(cli.config.as_deref(), &run_id, state).await
            }
        },
        Command::Warc { command } => match command {
            WarcCommand::Import {
                file,
                collection,
                tags,
            } => warc_import_cmd(cli.config.as_deref(), file, collection, tags).await,
        },
        Command::Export { command } => match command {
            ExportCommand::Bagit {
                collection,
                item,
                out,
            } => {
                export_cmd(
                    cli.config.as_deref(),
                    ExportKind::Bagit,
                    collection,
                    item,
                    out,
                )
                .await
            }
            ExportCommand::Jsonl {
                collection,
                item,
                out,
            } => {
                export_cmd(
                    cli.config.as_deref(),
                    ExportKind::Jsonl,
                    collection,
                    item,
                    out,
                )
                .await
            }
        },
    }
}

#[derive(Debug, Clone, Copy)]
enum ExportKind {
    Bagit,
    Jsonl,
}

fn init_tracing() {
    let filter = EnvFilter::try_from_env("LW_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));
    use tracing_subscriber::prelude::*;
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(true))
        .with(localwayback_admin::logs::LogLayer::global())
        .try_init();
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    Config::load(path).map_err(|err| anyhow!("{err}"))
}

fn warn_legacy_sqlite(config: &Config) {
    if !config.database.url.starts_with("postgres") {
        return;
    }
    let legacy = config.storage.data_dir.join("localwayback.db");
    if std::fs::metadata(&legacy).is_ok_and(|meta| meta.len() > 0) {
        warn!(
            path = %legacy.display(),
            "found an existing SQLite database, but this process is using PostgreSQL. \
             Set database.url to a sqlite:// URL or run `localwayback serve --sqlite` to keep it."
        );
    }
}

fn prepare_dirs(config: &Config) -> Result<()> {
    for sub in [
        "",
        "tmp",
        "derived",
        "quarantine",
        "logs",
        "backups",
        "exports",
    ] {
        let dir = if sub.is_empty() {
            config.storage.data_dir.clone()
        } else {
            config.storage.data_dir.join(sub)
        };
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create data directory {}", dir.display()))?;
    }
    Ok(())
}

async fn connect_database(config: &Config) -> Result<sqlx::AnyPool> {
    db::connect(&config.database).await.map_err(|err| {
        if config.database.url.starts_with("postgres") {
            anyhow!(
                "{err}\nPostgreSQL is the default database. Start it and check \
                 database.url, or run `localwayback serve --sqlite` for a local SQLite instance."
            )
        } else {
            anyhow!("{err}")
        }
    })
}

async fn open_pool(config: &Config) -> Result<sqlx::AnyPool> {
    let pool = connect_database(config).await?;
    db::migrate(&pool).await?;
    db::ensure_instance_meta(&pool).await?;
    Ok(pool)
}

async fn build_router(
    config: &Config,
    pool: &sqlx::AnyPool,
    queue: Option<Arc<JobQueue>>,
) -> Result<Arc<StorageRouter>> {
    let enqueuer = queue.map(|queue| queue as Arc<dyn localwayback_core::jobs::JobEnqueuer>);
    let router = StorageRouter::new(&config.storage, pool.clone(), enqueuer)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    Ok(Arc::new(router))
}

async fn serve(
    config_path: Option<&Path>,
    bind_override: Option<String>,
    role: Role,
    sqlite: bool,
) -> Result<()> {
    let mut config = load_config(config_path)?;
    if sqlite {
        let db_path = config.storage.data_dir.join("localwayback.db");
        config.database.url = format!("sqlite://{}", db_path.display());
    } else {
        warn_legacy_sqlite(&config);
    }
    if let Some(bind) = bind_override {
        config.server.bind = bind;
        config
            .validate()
            .map_err(|err| anyhow!("invalid --bind override: {err}"))?;
    }
    localwayback_core::notify::configure(&config.notifications);
    let addr = config.bind_addr().map_err(|err| anyhow!("{err}"))?;
    prepare_dirs(&config)?;

    let pool = open_pool(&config).await?;
    let queue = Arc::new(JobQueue::new(
        pool.clone(),
        format!(
            "{}-{}",
            std::process::id(),
            localwayback_core::ids::new_id()
        ),
        Duration::from_secs(60),
    ));

    let router = build_router(&config, &pool, Some(queue.clone())).await?;

    // Best-effort startup probe: a broken tier must not prevent boot (§6.3).
    for report in router.probe_tiers().await {
        if report.healthy {
            info!(
                tier = %report.tier,
                latency_ms = report.latency_ms,
                used_bytes = report.used_bytes,
                "tier healthy"
            );
        } else {
            warn!(
                tier = %report.tier,
                error = report.error.as_deref().unwrap_or("unknown"),
                "tier unhealthy; replicas on it will not serve reads"
            );
        }
    }

    if !config.auth.enabled {
        warn!(
            "auth.enabled = false: single-operator mode, every caller acts as admin; \
             config validation only allows this on a loopback bind"
        );
    }
    let ingest = IngestService::new(
        pool.clone(),
        router.clone(),
        &config.storage.data_dir,
        config.uploads.clone(),
    )
    .map_err(|err| anyhow!("{err}"))?;
    match ingest.sweep_stale_warc_temps().await {
        Ok(0) => {}
        Ok(removed) => info!(removed, "removed stale WARC temp files"),
        Err(err) => warn!(error = %err, "could not sweep stale WARC temp files"),
    }
    gate::warn_if_unacknowledged(&pool, &config).await;
    let torrent_service = Arc::new(TorrentService::new(pool.clone(), ingest.clone()));
    let dht_service = Arc::new(DhtService::new(
        pool.clone(),
        torrent_service,
        config.torrents.clone(),
    ));
    let previews = build_preview_service(&config.preview, &config.storage.data_dir)
        .map_err(|err| anyhow!("preview configuration: {err}"))?;

    let mut registry = JobRegistry::new();
    register_storage_jobs(&mut registry, router.clone());
    register_admin_jobs(&mut registry, router.clone());
    localwayback_parity::register_parity_jobs(
        &mut registry,
        Arc::new(localwayback_parity::ParityService::new(
            config.parity.clone(),
            router.clone(),
        )),
    );
    register_ingest_jobs(&mut registry, ingest.clone());
    let git = Arc::new(GitService::new(
        pool.clone(),
        router.clone(),
        config.storage.data_dir.clone(),
        GitSettings::from_config(&config),
    ));
    register_git_jobs(&mut registry, git);
    let ia = IaService::from_ingest(ingest.clone()).map_err(|err| anyhow!("{err}"))?;
    ia.set_previews_enabled(previews.is_some());
    register_ia_jobs(&mut registry, ia);
    let crawl = localwayback_crawl::CrawlService::new(
        pool.clone(),
        Arc::new(config.clone()),
        Some(ingest.clone()),
        config.storage.data_dir.clone(),
        None,
        Some(queue.clone()),
    )
    .map_err(|err| anyhow!("{err}"))?;
    match crawl.frontier().reset_on_startup().await {
        Ok(0) => {}
        Ok(count) => warn!(count, "reset interrupted crawl frontier rows to queued"),
        Err(err) => warn!(error = %err, "could not reset crawl frontier rows"),
    }
    localwayback_crawl::register_crawl_jobs(&mut registry, crawl.clone());
    let export_service = ExportService::new(
        pool.clone(),
        router.clone(),
        config.storage.data_dir.clone(),
    );
    localwayback_export::register_export_jobs(&mut registry, export_service);
    register_dht_jobs(&mut registry, dht_service);
    if let Some(previews) = &previews {
        registry.insert(BlobGcHandler::with_purger(
            router.clone(),
            PreviewPurger::new(previews.clone()),
        ));
        register_preview_jobs(
            &mut registry,
            previews.clone(),
            pool.clone(),
            router.clone(),
        );
        register_capture_thumb_job(&mut registry, previews.clone(), router.clone());
    }
    let registry = Arc::new(registry);

    let mut per_kind = std::collections::HashMap::new();
    per_kind.insert("tier_replicate".to_string(), config.server.workers.max(1));
    per_kind.insert("blob_heal".to_string(), 2usize);
    per_kind.insert("scrub_blobs".to_string(), 1usize);
    per_kind.insert("blob_gc".to_string(), 1usize);
    per_kind.insert("upload_sweep".to_string(), 1usize);
    per_kind.insert("preview_render".to_string(), 1usize);
    per_kind.insert(localwayback_ia::CAPTURE_THUMB.to_string(), 1usize);
    per_kind.insert("tier_migrate".to_string(), 1usize);
    per_kind.insert(GIT_REPO_SYNC.to_string(), 1usize);
    per_kind.insert(GIT_THREAD_SYNC.to_string(), 1usize);
    per_kind.insert("ia_item_ingest".to_string(), 1usize);
    per_kind.insert("ia_cdx_ingest".to_string(), 1usize);
    per_kind.insert("warc_index".to_string(), 1usize);
    per_kind.insert("export_build".to_string(), 1usize);
    per_kind.insert(localwayback_crawl::CRAWL_RUN.to_string(), 1usize);
    per_kind.insert(localwayback_crawl::CRAWL_SEED_EXPAND.to_string(), 1usize);
    per_kind.insert(localwayback_crawl::CRAWL_ROBOTS_REFRESH.to_string(), 1usize);
    per_kind.insert(localwayback_parity::PARITY_CREATE.to_string(), 1usize);
    per_kind.insert(localwayback_parity::PARITY_VERIFY.to_string(), 1usize);
    per_kind.insert(localwayback_parity::PARITY_REPAIR.to_string(), 1usize);
    let run_http = role != Role::Worker;
    let run_worker = role != Role::Web;
    let jobs = queue.clone();

    let shutdown = CancellationToken::new();
    let leadership_task = if run_worker {
        let pool = pool.clone();
        let crawl = crawl.clone();
        let retention = config.retention.clone();
        let token = shutdown.clone();
        Some(tokio::spawn(async move {
            let mut waiting = false;
            loop {
                if token.is_cancelled() {
                    break;
                }
                match db::try_scheduler_guard(&pool).await {
                    Ok(Some(guard)) => {
                        if waiting {
                            info!("scheduler leadership acquired");
                        }
                        let scheduler = localwayback_crawl::spawn_scheduler(
                            crawl.clone(),
                            token.clone(),
                            Duration::from_secs(60),
                        );
                        if scheduler.is_some() {
                            info!("crawl scheduler running (checks due watch seeds every 60 s)");
                        }
                        let retention_task =
                            spawn_retention(pool.clone(), retention.clone(), token.clone());
                        token.cancelled().await;
                        if let Some(task) = scheduler {
                            let _ = task.await;
                        }
                        let _ = retention_task.await;
                        if let Err(err) = guard.release().await {
                            warn!(error = %err, "could not release scheduler lock");
                        }
                        break;
                    }
                    Ok(None) => {
                        if !waiting {
                            info!(
                                "another process holds the crawl scheduler lock; retrying in 30 s"
                            );
                            waiting = true;
                        }
                        tokio::select! {
                            _ = token.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "scheduler leadership check failed; retrying in 30 s");
                        tokio::select! {
                            _ = token.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    let (runner_shutdown, runner_task) = if run_worker {
        let runner = Arc::new(JobRunner::new(
            queue,
            registry,
            RunnerConfig {
                global_concurrency: config.server.workers,
                tick: Duration::from_millis(100),
                per_kind,
            },
        ));
        let token = runner.shutdown_token();
        let task = tokio::spawn(async move {
            if let Err(err) = Arc::clone(&runner).run().await {
                warn!(error = %err, "job runner stopped with an error");
            }
        });
        (Some(token), Some(task))
    } else {
        (None, None)
    };

    let signal_task = spawn_signal_handler(shutdown.clone());
    let result = if run_http {
        let data_dir = config.storage.data_dir.clone();
        let settings = localwayback_server::ServeSettings::from_config(&config.server);
        let auth_enabled = config.auth.enabled;
        let state = localwayback_server::AppState::new(
            pool,
            router,
            ingest,
            Arc::new(config),
            data_dir,
            auth_enabled,
            Some(jobs),
            previews,
        );
        localwayback_server::serve(state, addr, settings, shutdown.clone())
            .await
            .map_err(|err| anyhow!("{err}"))
    } else {
        info!("worker role: HTTP listener disabled");
        shutdown.cancelled().await;
        Ok(())
    };

    shutdown.cancel();
    if let Some(token) = &runner_shutdown {
        token.cancel();
    }
    signal_task.abort();
    if let Some(task) = runner_task {
        match tokio::time::timeout(Duration::from_secs(35), task).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(error = %err, "job runner task failed"),
            Err(_) => warn!("job runner did not stop within 35s"),
        }
    }
    if let Some(task) = leadership_task {
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }

    result
}

async fn migrate(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = connect_database(&config).await?;
    db::migrate(&pool).await?;
    let applied = db::applied_migrations(&pool).await?;
    let instance = db::ensure_instance_meta(&pool).await?;
    println!("migrations applied: {applied} (instance {instance})");
    Ok(())
}

async fn doctor(config_path: Option<&Path>, fix: bool) -> Result<()> {
    let config = load_config(config_path)?;
    println!("config: ok");
    println!("  bind: {}", config.server.bind);
    if let Some(replay_addr) = config.wayback.replay_bind_addr()
        && let Some(base) = config.wayback.replay_base_url_trimmed()
    {
        println!("  replay: {replay_addr} ({base})");
    }
    println!("  database: {}", config.database.url);
    println!("  data_dir: {}", config.storage.data_dir.display());
    for tier in &config.storage.tiers {
        println!(
            "  tier {}: role={} priority={} {}",
            tier.name,
            tier.role,
            tier.priority,
            tier.describe()
        );
    }

    let pool = connect_database(&config)
        .await
        .context("database connection failed")?;
    db::health(&pool).await.context("database ping failed")?;
    println!("database: ok");

    let applied = db::applied_migrations(&pool).await;
    let total = db::migrator().iter().count();
    match applied {
        Ok(applied) if applied as usize == total => {
            println!("migrations: {applied}/{total} applied");
        }
        Ok(applied) => {
            bail!("migrations: {applied}/{total} applied; run `localwayback migrate`");
        }
        Err(err) => {
            bail!("migrations: not initialised ({err}); run `localwayback migrate`");
        }
    }

    let router = build_router(&config, &pool, None).await?;
    let reports = router.probe_tiers().await;
    let mut unhealthy = 0;
    for report in &reports {
        match (&report.error, report.used_bytes) {
            (None, used) => println!(
                "tier {}: healthy, {} ms, used {}",
                report.tier,
                report.latency_ms,
                used.map(|bytes| bytes.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ),
            (Some(error), _) => {
                unhealthy += 1;
                println!("tier {}: UNHEALTHY ({error})", report.tier);
            }
        }
    }

    let states = replicas::state_counts(&pool).await.unwrap_or_default();
    for (tier, state, count) in states {
        println!("replicas {tier}/{state}: {count}");
    }

    let tier_rows = tiers::list(&pool).await.unwrap_or_default();
    println!("storage tiers registered: {}", tier_rows.len());

    let mut drift = 0u64;
    for tier in &config.storage.tiers {
        let report = localwayback_storage::reconcile_tier(&pool, &router, &tier.name, fix).await?;
        drift = drift
            .saturating_add(report.missing_in_storage)
            .saturating_add(report.mismatched)
            .saturating_add(report.orphans)
            .saturating_add(report.quarantined);
        println!(
            "reconcile {}: db_replicas={} files={} missing={} mismatched={} adopted={} orphans={} quarantined={} errors={}",
            report.tier,
            report.db_replicas,
            report.storage_files,
            report.missing_in_storage,
            report.mismatched,
            report.adopted,
            report.orphans,
            report.quarantined,
            report.errors
        );
    }
    let quarantine_open = localwayback_core::repos::quarantine::count_open(&pool)
        .await
        .unwrap_or(0);
    println!("quarantine open: {quarantine_open}");
    if !fix && drift > 0 {
        bail!("doctor found {drift} storage/DB mismatch(es); rerun with --fix");
    }

    if unhealthy > 0 {
        bail!("{unhealthy} tier(s) unhealthy");
    }
    println!("doctor: ok");
    Ok(())
}

async fn blob_verify(
    config_path: Option<&Path>,
    tier: Option<String>,
    hash: Option<String>,
    limit: i64,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;

    if let Some(hash) = hash {
        let mut checked = 0u64;
        let mut failures = 0u64;
        for runtime in router.tiers() {
            if let Some(filter) = &tier
                && &runtime.config.name != filter
            {
                continue;
            }
            let Some(replica) = replicas::get(&pool, &hash, &runtime.config.name).await? else {
                continue;
            };
            checked += 1;
            let ok = router
                .verify_replica(&hash, &runtime.config.name)
                .await
                .map_err(|err| anyhow!("{err}"))?;
            if ok {
                println!("ok      {hash} {}", runtime.config.name);
            } else {
                failures += 1;
                println!(
                    "FAILED  {hash} {} (state was {})",
                    runtime.config.name, replica.state
                );
            }
        }
        if checked == 0 {
            bail!("no replicas found for blob {hash}");
        }
        if failures > 0 {
            bail!("{failures} of {checked} replicas failed verification");
        }
        println!("verified {checked} replica(s)");
        return Ok(());
    }

    let candidates = replicas::verify_candidates(
        &pool,
        tier.as_deref(),
        if limit > 0 { limit } else { i64::MAX },
    )
    .await?;
    if candidates.is_empty() {
        println!("no present replicas to verify");
        return Ok(());
    }
    let mut failures = 0u64;
    for candidate in &candidates {
        let ok = router
            .verify_replica(&candidate.blob_hash, &candidate.tier)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        if ok {
            println!("ok      {} {}", candidate.blob_hash, candidate.tier);
        } else {
            failures += 1;
            println!(
                "FAILED  {} {} (expected {} bytes)",
                candidate.blob_hash, candidate.tier, candidate.expected_size
            );
        }
    }
    println!(
        "checked {} replica(s), {} failure(s)",
        candidates.len(),
        failures
    );
    if failures > 0 {
        bail!("{failures} replica(s) failed verification");
    }
    Ok(())
}

async fn parity_cmd(config_path: Option<&Path>, command: ParityCommand) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;
    let service = localwayback_parity::ParityService::new(config.parity.clone(), router);

    if !service.enabled() && !matches!(&command, ParityCommand::Status { .. }) {
        bail!(
            "parity is disabled (parity.enabled = false in config.toml); \
             no parity shards are written or repaired"
        );
    }

    match command {
        ParityCommand::Create {
            blob,
            collection,
            dry_run,
        } => {
            let request = localwayback_parity::CreateRequest {
                blob_hash: blob,
                collection,
            };
            if dry_run {
                let plan = service
                    .plan(&request)
                    .await
                    .map_err(|err| anyhow!("{err}"))?;
                println!(
                    "dry run: blob {} ({} bytes)",
                    plan.blob_hash, plan.size_bytes
                );
                println!(
                    "  shards: {} data + {} parity, {} bytes each",
                    plan.data_shards, plan.parity_shards, plan.shard_bytes
                );
                println!("  stored: {} bytes before dedupe", plan.stored_bytes);
                if let Some(id) = &plan.existing_set {
                    println!("  parity already exists: {id}");
                }
                return Ok(());
            }
            let outcome = service
                .create(&request, "admin")
                .await
                .map_err(|err| anyhow!("{err}"))?;
            if outcome.created {
                println!("created parity set {}", outcome.set.id);
            } else {
                println!("parity set {} already exists", outcome.set.id);
            }
            println!("  blob: {}", outcome.set.blob_hash);
            println!("  state: {}", outcome.set.state);
            println!(
                "  shards: {} data + {} parity, {} bytes each",
                outcome.set.data_shards, outcome.set.parity_shards, outcome.set.shard_bytes
            );
            println!("  stored: {} bytes", outcome.stored_bytes);
        }
        ParityCommand::Verify { reference, dry_run } => {
            let report = service
                .verify(&reference, dry_run, "admin")
                .await
                .map_err(|err| anyhow!("{err}"))?;
            println!(
                "set {} · blob {} · {} · {} present, {} lost",
                report.set_id,
                report.blob_hash,
                report.state.as_str(),
                report.present,
                report.lost
            );
            for shard in &report.shards {
                let kind = if shard.is_parity { "parity" } else { "data" };
                let verdict = if shard.present { "ok" } else { "LOST" };
                match &shard.problem {
                    Some(problem) => println!(
                        "  {:<3} {kind:<6} {verdict:<4} {} ({problem})",
                        shard.index, shard.blob_hash
                    ),
                    None => println!(
                        "  {:<3} {kind:<6} {verdict:<4} {}",
                        shard.index, shard.blob_hash
                    ),
                }
            }
            if !report.repairable {
                bail!(
                    "{} shard(s) lost; this set carries parity for at most {}",
                    report.lost,
                    report.parity_shards
                );
            }
            if report.lost > 0 {
                bail!("{} shard(s) lost; run `parity repair`", report.lost);
            }
        }
        ParityCommand::Repair { reference, dry_run } => {
            let report = service
                .repair(&reference, dry_run, "admin")
                .await
                .map_err(|err| anyhow!("{err}"))?;
            if dry_run {
                println!(
                    "dry run: would rebuild {} shard(s) of set {}",
                    report.rebuilt_shards.len(),
                    report.set_id
                );
            } else {
                println!(
                    "repaired set {}: {} shard(s) rebuilt, {} bytes written",
                    report.set_id,
                    report.rebuilt_shards.len(),
                    report.bytes_written
                );
            }
            println!("  state: {}", report.state.as_str());
            println!("  source restored: {}", report.source_restored);
        }
        ParityCommand::Status { limit } => {
            let sets = service
                .status(limit)
                .await
                .map_err(|err| anyhow!("{err}"))?;
            if sets.is_empty() {
                println!("no parity sets");
                return Ok(());
            }
            println!(
                "{:<28} {:<12} {:>4} {:<10} size",
                "set", "state", "shards", "blob"
            );
            for summary in sets {
                println!(
                    "{:<28} {:<12} {:>4} {:<10} {} bytes",
                    summary.id,
                    summary.state,
                    summary.shard_rows,
                    &summary.blob_hash[..summary.blob_hash.len().min(10)],
                    summary.total_bytes
                );
            }
        }
    }
    Ok(())
}

async fn tier_probe(config_path: Option<&Path>, tier: Option<String>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;

    let mut failures = 0;
    if let Some(name) = tier {
        let result = router.probe_tier(&name).await;
        match result {
            Ok(()) => println!("tier {name}: ok"),
            Err(err) => {
                failures += 1;
                println!("tier {name}: FAILED ({err})");
            }
        }
    } else {
        for report in router.probe_tiers().await {
            match &report.error {
                None => println!(
                    "tier {}: ok ({} ms, used {})",
                    report.tier,
                    report.latency_ms,
                    report
                        .used_bytes
                        .map(|b| b.to_string())
                        .unwrap_or_else(|| "unknown".to_string())
                ),
                Some(error) => {
                    failures += 1;
                    println!("tier {}: FAILED ({error})", report.tier);
                }
            }
        }
    }
    if failures > 0 {
        bail!("{failures} tier probe(s) failed");
    }
    Ok(())
}

async fn open_git(config: &Config, pool: &sqlx::AnyPool) -> Result<Arc<GitService>> {
    let router = build_router(config, pool, None).await?;
    Ok(Arc::new(GitService::new(
        pool.clone(),
        router,
        config.storage.data_dir.clone(),
        GitSettings::from_config(config),
    )))
}

async fn git_add(config_path: Option<&Path>, url: &str, source: &str) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let service = open_git(&config, &pool).await?;
    let (repo_id, created) = service
        .add_repository(url, source)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "{} {repo_id} ({url}) under source {source:?}",
        if created {
            "registered"
        } else {
            "already registered"
        }
    );
    let outcome = service
        .sync_repo(&repo_id)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "mirror {} head={} changed={} bytes={}",
        if outcome.changed {
            "snapshot"
        } else {
            "unchanged"
        },
        outcome.head_sha,
        outcome.changed,
        outcome.size_bytes
    );
    if let Err(err) = service.sync_threads(&repo_id, None).await {
        eprintln!("issues/PRs: {err}");
    }
    Ok(())
}

async fn git_sync(
    config_path: Option<&Path>,
    reference: &str,
    releases: bool,
    wiki: bool,
    discussions: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let service = open_git(&config, &pool).await?;
    let repos = git_store::list_repos(&pool)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    let found = repos
        .iter()
        .find(|repo| {
            repo.id == reference
                || format!("{}/{}", repo.owner, repo.name) == reference
                || repo.upstream_url.trim_end_matches(".git") == reference
        })
        .ok_or_else(|| anyhow!("no mirrored repository matches {reference:?}"))?;
    let outcome = service
        .sync_repo(&found.id)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "{} head={} changed={} bytes={}",
        found.name, outcome.head_sha, outcome.changed, outcome.size_bytes
    );
    match service.sync_threads(&found.id, None).await {
        Ok(threads) => println!(
            "issues/PRs fetched={} updated={} vanished={} attachments={}+{} skipped",
            threads.fetched,
            threads.updated,
            threads.vanished,
            threads.attachments_archived,
            threads.attachments_skipped
        ),
        Err(err) => eprintln!("issues/PRs: {err}"),
    }
    if releases {
        match service.sync_releases(&found.id).await {
            Ok(outcome) => println!(
                "releases fetched={} updated={} vanished={} assets={}+{} skipped{}",
                outcome.fetched,
                outcome.updated,
                outcome.vanished,
                outcome.attachments_archived,
                outcome.attachments_skipped,
                if outcome.not_modified {
                    " (not modified)"
                } else {
                    ""
                }
            ),
            Err(err) => eprintln!("releases: {err}"),
        }
    }
    if discussions {
        match service.sync_discussions_with(&found.id, true).await {
            Ok(outcome) => match outcome.skipped {
                Some(reason) => println!("discussions skipped: {reason}"),
                None => println!(
                    "discussions fetched={} updated={} vanished={} attachments={}+{} skipped",
                    outcome.fetched,
                    outcome.updated,
                    outcome.vanished,
                    outcome.attachments_archived,
                    outcome.attachments_skipped
                ),
            },
            Err(err) => eprintln!("discussions: {err}"),
        }
    }
    if wiki {
        match service.sync_wiki(&found.id).await {
            Ok(outcome) => println!(
                "wiki available={} pages={} updated={} vanished={}{}",
                outcome.available,
                outcome.pages,
                outcome.updated,
                outcome.vanished,
                outcome
                    .missing_reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default()
            ),
            Err(err) => eprintln!("wiki: {err}"),
        }
    }
    Ok(())
}

async fn git_list(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    let pool = open_pool(&config).await?;
    let repos = git_store::list_repos(&pool)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    if repos.is_empty() {
        println!("no mirrored repositories");
        return Ok(());
    }
    for repo in repos {
        println!(
            "{}\t{}/{}\t{}\t{}\t{}",
            repo.id,
            repo.owner,
            repo.name,
            repo.last_commit_sha.as_deref().unwrap_or("-"),
            repo.last_fetch_at
                .map(|stamp| stamp.to_string())
                .unwrap_or_else(|| "-".into()),
            repo.source_name
        );
    }
    Ok(())
}

async fn export_cmd(
    config_path: Option<&Path>,
    kind: ExportKind,
    collection: Option<String>,
    item: Option<String>,
    out: PathBuf,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;

    if collection.is_some() && item.is_some() {
        bail!("choose either --collection or --item, not both");
    }
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;
    let service = ExportService::new(
        pool.clone(),
        router.clone(),
        config.storage.data_dir.clone(),
    );

    let requested = match (item, collection) {
        (Some(id), None) => ExportScope::Item { id },
        (None, Some(id)) => ExportScope::Collection { id },
        _ => ExportScope::Archive,
    };
    let scope = service
        .normalize_scope(&requested)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    let format = match kind {
        ExportKind::Bagit => ExportFormat::Bagit,
        ExportKind::Jsonl => ExportFormat::Jsonl,
    };

    let staging = build::staging_dir(
        &config.storage.data_dir,
        &format!("cli-{}", localwayback_core::ids::new_id()),
    );
    if tokio::fs::try_exists(&staging).await.unwrap_or(false) {
        tokio::fs::remove_dir_all(&staging).await?;
    }
    tokio::fs::create_dir_all(&staging).await?;

    let result = build::build_into(
        &pool,
        &router,
        &scope,
        format,
        &staging,
        &BuildOptions::default(),
        None,
    )
    .await;

    let stats = match result {
        Ok(stats) => stats,
        Err(err) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return Err(anyhow!("{err}"));
        }
    };

    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let part = PathBuf::from(format!("{}.part", out.display()));
    let written = {
        let write_result: Result<u64> = async {
            match kind {
                ExportKind::Bagit => {
                    let mut file = tokio::fs::File::create(&part).await?;
                    tar::write_tar(&staging, &mut file).await?;
                    file.flush().await?;
                    Ok(tokio::fs::metadata(&part).await?.len())
                }
                ExportKind::Jsonl => {
                    let source = staging.join("items.jsonl");
                    tokio::fs::copy(&source, &part).await?;
                    Ok(tokio::fs::metadata(&part).await?.len())
                }
            }
        }
        .await;
        match write_result {
            Ok(written) => written,
            Err(err) => {
                let _ = tokio::fs::remove_file(&part).await;
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(err);
            }
        }
    };
    if let Err(err) = tokio::fs::rename(&part, &out).await {
        let _ = tokio::fs::remove_file(&part).await;
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(err.into());
    }
    let _ = tokio::fs::remove_dir_all(&staging).await;

    println!(
        "wrote {} ({} items, {} payload bytes, {} artifact bytes, manifest sha256 {})",
        out.display(),
        stats.items,
        stats.bytes,
        written,
        stats.artifact_sha256
    );
    Ok(())
}

fn config_check(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    println!("config: ok");
    println!(
        "bind: {}",
        config
            .bind_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| config.server.bind.clone())
    );
    println!("database: {}", config.database.url);
    println!("data_dir: {}", config.storage.data_dir.display());
    println!(
        "placement default: write={:?} replicate={:?} mode={}",
        config.storage.placement.default.write,
        config.storage.placement.default.replicate,
        config.storage.placement.default.mode
    );
    for (name, rule) in &config.storage.placement.rules {
        println!(
            "placement {name}: write={:?} replicate={:?} mode={}",
            rule.write, rule.replicate, rule.mode
        );
    }
    for tier in &config.storage.tiers {
        println!(
            "tier {}: role={} priority={} writable={} readable={} {}",
            tier.name,
            tier.role,
            tier.priority,
            tier.writable,
            tier.readable,
            tier.describe()
        );
    }
    Ok(())
}

async fn user_add(config_path: Option<&Path>, username: &str, role: &str) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let role: localwayback_core::domain::UserRole = role
        .parse()
        .map_err(|err: localwayback_core::CoreError| anyhow!("{err}"))?;

    let password = prompt_password("Password")?;
    let confirm = prompt_password("Confirm password")?;
    if password != confirm {
        bail!("passwords do not match");
    }
    let hash = localwayback_auth::hash_password(&password)
        .map_err(|err| anyhow!("{err}"))?
        .into_string();
    let id = users::create(&pool, username, Some(&hash), role.as_str()).await?;
    println!("created user {username} ({}) id={id}", role.as_str());
    println!("password: set. It was never written to disk in plaintext.");
    Ok(())
}

async fn user_passwd(config_path: Option<&Path>, username: &str) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let user = users::get_by_username(&pool, username)
        .await?
        .ok_or_else(|| anyhow!("user {username:?} does not exist"))?;
    let password = prompt_password("New password")?;
    let confirm = prompt_password("Confirm new password")?;
    if password != confirm {
        bail!("passwords do not match");
    }
    let hash = localwayback_auth::hash_password(&password)
        .map_err(|err| anyhow!("{err}"))?
        .into_string();
    users::set_password(&pool, username, &hash).await?;
    localwayback_auth::delete_sessions_for_user(&pool, &user.id).await?;
    println!("password updated for {username}; existing sessions were revoked");
    Ok(())
}

async fn user_list(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let rows = users::list(&pool).await?;
    if rows.is_empty() {
        println!("no users");
        return Ok(());
    }
    println!(
        "{:<26} {:<24} {:<9} {:<8} last_login",
        "id", "username", "role", "disabled"
    );
    for user in rows {
        println!(
            "{:<26} {:<24} {:<9} {:<8} {}",
            user.id,
            user.username,
            user.role,
            if *user.disabled { "yes" } else { "no" },
            user.last_login_at
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string())
        );
    }
    Ok(())
}

async fn user_disable(config_path: Option<&Path>, username: &str) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let user = users::get_by_username(&pool, username)
        .await?
        .ok_or_else(|| anyhow!("user {username:?} does not exist"))?;
    users::set_disabled(&pool, username, true).await?;
    localwayback_auth::delete_sessions_for_user(&pool, &user.id).await?;
    println!("disabled {username}; its sessions were revoked");
    Ok(())
}

async fn token_create(
    config_path: Option<&Path>,
    username: &str,
    name: &str,
    scopes: &str,
    expires_days: Option<u64>,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let user = users::get_by_username(&pool, username)
        .await?
        .ok_or_else(|| anyhow!("user {username:?} does not exist"))?;
    let scopes: Vec<String> = scopes
        .split(',')
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .map(str::to_string)
        .collect();
    let expires_at = expires_days.map(|days| {
        localwayback_core::ids::now_ms().saturating_add(
            i64::try_from(days)
                .unwrap_or(i64::MAX / 86_400_000)
                .saturating_mul(86_400_000),
        )
    });
    let created =
        localwayback_auth::create_token(&pool, &user.id, name, &scopes, expires_at).await?;
    println!("token id: {}", created.id);
    println!("scopes: {}", created.scopes.join(","));
    println!("token (shown once, store it now):");
    println!("{}", created.token);
    Ok(())
}

/// Read a password without echoing it when stdin is a terminal. Piped stdin is
/// accepted so provisioning scripts can avoid argv entirely.
fn prompt_password(label: &str) -> Result<String> {
    use std::io::{IsTerminal, Write};

    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdin.lock(), &mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }

    eprint!("{label}: ");
    std::io::stderr().flush()?;
    let fd = libc::STDIN_FILENO;
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    let restore = unsafe { libc::tcgetattr(fd, &mut term) } == 0;
    let original = term;
    if restore {
        term.c_lflag &= !(libc::ECHO as libc::tcflag_t);
        unsafe {
            libc::tcsetattr(fd, libc::TCSAFLUSH, &term);
        }
    }
    let mut line = String::new();
    let result = std::io::BufRead::read_line(&mut stdin.lock(), &mut line);
    if restore {
        unsafe {
            libc::tcsetattr(fd, libc::TCSAFLUSH, &original);
        }
    }
    eprintln!();
    result?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn spawn_retention(
    pool: sqlx::AnyPool,
    retention: localwayback_core::config::RetentionConfig,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let every = Duration::from_secs(retention.sweep_interval_hours.max(1) * 3_600);
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tick.tick() => {
                    match localwayback_core::retention::sweep(
                        &pool,
                        &retention,
                        localwayback_core::ids::now_ms(),
                    )
                    .await
                    {
                        Ok(report) if report.jobs + report.audit > 0 => {
                            info!(
                                jobs = report.jobs,
                                audit = report.audit,
                                "retention sweep removed rows"
                            );
                        }
                        Ok(_) => {}
                        Err(err) => warn!(error = %err, "retention sweep failed"),
                    }
                }
            }
        }
    })
}

fn spawn_signal_handler(shutdown: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };

        #[cfg(unix)]
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(err) => {
                    warn!(error = %err, "could not install SIGTERM handler");
                    std::future::pending::<()>().await;
                }
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }

        info!("shutdown signal received");
        shutdown.cancel();
    })
}

async fn open_ingest(
    config: &Config,
    pool: &sqlx::AnyPool,
    router: Arc<StorageRouter>,
) -> Result<Arc<IngestService>> {
    IngestService::new(
        pool.clone(),
        router,
        &config.storage.data_dir,
        config.uploads.clone(),
    )
    .map_err(|err| anyhow!("{err}"))
}

fn host_from_input(input: &str) -> String {
    let rest = input.split("://").nth(1).unwrap_or(input);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority
        .split('@')
        .next_back()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase()
}

struct CrawlAddArgs {
    seed: String,
    name: Option<String>,
    kind: String,
    match_kind: String,
    max_pages: Option<u64>,
    max_depth: Option<u32>,
    max_bytes: Option<u64>,
    max_duration: Option<u64>,
    include: Vec<String>,
    exclude: Vec<String>,
    schedule: Option<String>,
    same_host: bool,
}

async fn open_crawl_service(
    config_path: Option<&Path>,
    with_queue: bool,
) -> Result<Arc<CrawlService>> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let queue = with_queue.then(|| {
        Arc::new(JobQueue::new(
            pool.clone(),
            format!(
                "{}-{}",
                std::process::id(),
                localwayback_core::ids::new_id()
            ),
            Duration::from_secs(60),
        ))
    });
    let router = build_router(&config, &pool, queue.clone()).await?;
    let ingest = open_ingest(&config, &pool, router).await?;
    let data_dir = config.storage.data_dir.clone();
    let service = CrawlService::new(pool, Arc::new(config), Some(ingest), data_dir, None, queue)
        .map_err(|err| anyhow!("{err}"))?;
    Ok(service)
}

async fn crawl_add(config_path: Option<&Path>, args: CrawlAddArgs) -> Result<()> {
    let service = open_crawl_service(config_path, false).await?;
    let kind: SeedKind = args
        .kind
        .parse()
        .map_err(|err: localwayback_crawl::CrawlError| anyhow!("{err}"))?;
    let mut entry = SeedEntry::default();
    match kind {
        SeedKind::Url => entry.urls = vec![args.seed.clone()],
        SeedKind::Sitemap => entry.sitemap = Some(args.seed.clone()),
        SeedKind::Feed => entry.feed = Some(args.seed.clone()),
        SeedKind::IaCdx => entry.query = Some(args.seed.clone()),
        SeedKind::Warc => entry.warc_item_id = Some(args.seed.clone()),
        SeedKind::Manifest | SeedKind::LocalList => entry.file = Some(args.seed.clone()),
    }
    let host = host_from_input(&args.seed);
    let match_kind = match args.match_kind.as_str() {
        "host" => MatchKind::Host,
        "domain" => MatchKind::Domain,
        "regex" => MatchKind::Regex,
        _ => MatchKind::Prefix,
    };
    let mut scope = Scope {
        match_kind,
        value: match match_kind {
            MatchKind::Prefix => args.seed.clone(),
            _ => host.clone(),
        },
        same_host: args.same_host,
        include: args.include,
        exclude: args.exclude,
        ..Scope::default()
    };
    if let Some(max_pages) = args.max_pages {
        scope.max_pages = max_pages;
    }
    if let Some(max_depth) = args.max_depth {
        scope.max_depth = max_depth;
    }
    if let Some(max_bytes) = args.max_bytes {
        scope.max_bytes = max_bytes;
    }
    if let Some(max_duration) = args.max_duration {
        scope.max_duration_s = max_duration;
    }
    let name = args.name.unwrap_or_else(|| host.clone());
    let id = service
        .add_seed(NewSeed {
            name,
            kind,
            entry,
            scope,
            schedule_cron: args.schedule,
            enabled: true,
        })
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!("seed created: {id}");
    Ok(())
}

async fn crawl_run(
    config_path: Option<&Path>,
    seed_id: &str,
    foreground: bool,
    dry_run: bool,
) -> Result<()> {
    let service = open_crawl_service(config_path, !foreground).await?;
    if dry_run {
        let report = service
            .dry_run(seed_id)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let run_id = service
        .start_run(seed_id)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!("run queued: {run_id}");
    if !foreground {
        println!("the job worker (serve) will expand the seed and fetch the first batch");
        return Ok(());
    }
    let report = service
        .expand_seed(seed_id, &run_id)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "expanded: {} discoverable, {} in scope, {} enqueued",
        report.discoverable, report.within_scope, report.enqueued
    );
    loop {
        let batch = service
            .process_batch(&run_id, None)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        println!(
            "batch: fetched {} · frontier {} · stopped {:?}",
            batch.fetched, batch.frontier_remaining, batch.stopped
        );
        if !batch.needs_more {
            println!(
                "run finished: done={} stopped={:?}",
                batch.done, batch.stopped
            );
            break;
        }
        if batch.retry_after_s > 0 {
            tokio::time::sleep(Duration::from_secs(batch.retry_after_s.min(300))).await;
        }
    }
    Ok(())
}

async fn crawl_status(config_path: Option<&Path>, seed: Option<String>) -> Result<()> {
    let service = open_crawl_service(config_path, false).await?;
    let status = service.status().await.map_err(|err| anyhow!("{err}"))?;
    println!("crawler enabled: {}", status.enabled);
    for seed in status
        .seeds
        .iter()
        .filter(|item| seed.as_deref().is_none_or(|want| item.id.as_str() == want))
    {
        let run = status
            .runs
            .iter()
            .find(|run| run.seed_id.as_deref() == Some(seed.id.as_str()));
        println!(
            "seed {} · {} · {}{}",
            seed.id,
            seed.name,
            seed.kind.as_str(),
            if seed.paused { " · paused" } else { "" }
        );
        if let Some(run) = run {
            println!(
                "  run {}: {} · {} pages · {} bytes · stopped {:?}",
                run.id, run.status, run.pages, run.bytes, run.stopped_reason
            );
        }
    }
    for host in &status.hosts {
        println!(
            "host {} · robots {} · delay {}ms · failures {} · bytes today {}",
            host.host,
            host.robots_status.as_deref().unwrap_or("unknown"),
            host.crawl_delay_ms.unwrap_or(0),
            host.consecutive_failures,
            host.bytes_today
        );
    }
    Ok(())
}

async fn crawl_set_paused(config_path: Option<&Path>, seed_id: &str, paused: bool) -> Result<()> {
    let service = open_crawl_service(config_path, false).await?;
    service
        .set_seed_paused(seed_id, paused)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "seed {seed_id}: {}",
        if paused { "paused" } else { "resumed" }
    );
    Ok(())
}

async fn crawl_export(config_path: Option<&Path>, run_id: &str, out: &Path) -> Result<()> {
    let service = open_crawl_service(config_path, false).await?;
    let bytes = service
        .export_warc(run_id, out)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!("wrote {bytes} bytes to {}", out.display());
    Ok(())
}

async fn crawl_list_urls(
    config_path: Option<&Path>,
    run_id: &str,
    state: Option<String>,
) -> Result<()> {
    let service = open_crawl_service(config_path, false).await?;
    let state = match state.as_deref() {
        Some(value) => Some(
            value
                .parse::<FrontierState>()
                .map_err(|err| anyhow!("{err}"))?,
        ),
        None => None,
    };
    let rows = service
        .list_urls(run_id, state, 10_000)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    for row in rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.state.as_str(),
            row.depth,
            row.url_key,
            row.url
        );
    }
    Ok(())
}

async fn import_dir_cmd(
    config_path: Option<&Path>,
    path: PathBuf,
    collection: Option<String>,
    tags: Option<String>,
    placement: Option<String>,
    pinned: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;
    let service = open_ingest(&config, &pool, router).await?;

    let collection_id = match collection.as_deref() {
        Some(slug) => {
            let found = collections::get_by_slug(&pool, slug)
                .await?
                .ok_or_else(|| anyhow!("collection {slug:?} does not exist"))?;
            Some(found.id)
        }
        None => None,
    };
    let tag_list: Vec<String> = tags
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_string)
        .collect();

    println!("importing {} ...", path.display());
    let report = import_dir(
        &service,
        &path,
        ImportOptions {
            collection_id,
            tags: tag_list,
            placement_key: placement,
            pinned,
            actor: "cli".to_string(),
        },
    )
    .await
    .map_err(|err| anyhow!("{err}"))?;
    println!(
        "files={} imported={} duplicates={} errors={} bytes={}",
        report.files_seen, report.imported, report.duplicates, report.errors, report.bytes
    );
    if report.errors > 0 {
        bail!("{} file(s) failed to import", report.errors);
    }
    Ok(())
}

async fn setup_torrents_cmd(config_path: Option<&Path>, accept_risk: bool) -> Result<()> {
    let config = load_config(config_path)?;
    println!("{TORRENT_WARNING}");
    if !accept_risk {
        bail!(
            "torrent support not acknowledged; re-run with `localwayback setup torrents --accept-risk`"
        );
    }
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let at = gate::acknowledge_torrents(&pool, "cli").await?;
    println!("torrent acknowledgement recorded at {at}");
    println!("set [torrents] enabled = true in config, then restart the server");
    Ok(())
}

async fn setup_dht_cmd(config_path: Option<&Path>, accept_risk: bool) -> Result<()> {
    let config = load_config(config_path)?;
    println!(
        "DHT observation participates in public BitTorrent swarms. It never downloads payloads or seeds. \
         Torrent activity can be illegal depending on where you are and what you archive; only archive \
         material you have the right to keep."
    );
    if !accept_risk {
        bail!("DHT not acknowledged; re-run with `localwayback setup dht --accept-risk`");
    }
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let at = gate::acknowledge_dht(&pool, "cli").await?;
    println!("DHT acknowledgement recorded at {at}");
    println!("set [torrents] dht_enabled = true in config, then restart the server");
    Ok(())
}

async fn torrent_dht_cmd(config_path: Option<&Path>, command: DhtCommand) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let status = gate::status(&pool, &config).await?;
    match command {
        DhtCommand::Start => {
            if !status.effective {
                bail!(
                    "torrent support is disabled; set [torrents] enabled = true and acknowledge at /torrents/setup"
                );
            }
            if !status.dht_effective {
                bail!(
                    "DHT support is disabled; set [torrents] dht_enabled = true and acknowledge at /torrents/setup"
                );
            }
            dht_repo::set_kind_paused(&pool, dht::DHT_CRAWL, false).await?;
            dht_repo::set_kind_paused(&pool, dht::DHT_METADATA_FETCH, false).await?;
            if dht_repo::active_jobs(&pool, dht::DHT_CRAWL, None).await? == 0 {
                let queue = JobQueue::new(
                    pool.clone(),
                    format!("cli-{}", localwayback_core::ids::new_id()),
                    Duration::from_secs(60),
                );
                let id = queue
                    .enqueue(
                        dht::DHT_CRAWL,
                        &serde_json::json!({"batch_size": config.torrents.crawl_batch_size}),
                        5,
                    )
                    .await?;
                println!("queued {id} ({})", dht::DHT_CRAWL);
            } else {
                println!("DHT crawl already queued or running");
            }
        }
        DhtCommand::Stop => {
            dht_repo::set_kind_paused(&pool, dht::DHT_CRAWL, true).await?;
            dht_repo::set_kind_paused(&pool, dht::DHT_METADATA_FETCH, true).await?;
            let cancelled =
                dht_repo::cancel_queued(&pool, &[dht::DHT_CRAWL, dht::DHT_METADATA_FETCH]).await?;
            println!("DHT paused; cancelled {cancelled} queued job(s)");
        }
        DhtCommand::Status => {
            let summary = dht_repo::summary(&pool).await?;
            println!("torrents_enabled: {}", status.effective);
            println!("dht_enabled: {}", status.dht_effective);
            println!("node_id: {}", dht_repo::ensure_node_id(&pool).await?);
            println!("nodes: {} ({} stale)", summary.nodes, summary.stale_nodes);
            println!(
                "discoveries: {} pending={} fetched={} failed={} blocked={} skipped={}",
                summary.discoveries,
                summary.pending,
                summary.fetched,
                summary.failed,
                summary.blocked,
                summary.skipped
            );
            println!("observations: {}", summary.observations);
            println!("blocklist: {}", summary.blocklist);
            println!("queue_depth: {}", summary.queue_depth);
            println!(
                "last_run: {}",
                summary
                    .last_run_at
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "never".to_string())
            );
        }
    }
    Ok(())
}

async fn torrent_blocklist_cmd(
    config_path: Option<&Path>,
    command: BlocklistCommand,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    if !gate::effective_torrents(&pool, &config).await {
        bail!(
            "torrent support is disabled; set [torrents] enabled = true and acknowledge at /torrents/setup"
        );
    }
    match command {
        BlocklistCommand::Add { infohash, reason } => {
            if dht_repo::add_blocklist(&pool, infohash.trim(), Some(&reason), Some("cli")).await? {
                println!("blocked {}", infohash.trim().to_ascii_lowercase());
            } else {
                bail!("invalid SHA-1 infohash; expected 40 hex characters");
            }
        }
        BlocklistCommand::List { limit } => {
            for entry in dht_repo::blocklist(&pool, limit).await? {
                println!(
                    "{} reason={} source={}",
                    entry.sha1_hex,
                    entry.reason.unwrap_or_default(),
                    entry.source.unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

async fn torrent_add_cmd(
    config_path: Option<&Path>,
    file: Option<PathBuf>,
    magnet: Option<String>,
    ia: Option<String>,
) -> Result<()> {
    let choices = [file.is_some(), magnet.is_some(), ia.is_some()]
        .into_iter()
        .filter(|chosen| *chosen)
        .count();
    if choices != 1 {
        bail!("torrent add needs exactly one of <file>, --magnet <uri> or --ia <identifier>");
    }
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    if !gate::effective_torrents(&pool, &config).await {
        bail!(
            "torrent support is disabled; set [torrents] enabled = true and acknowledge at /torrents/setup"
        );
    }
    let router = build_router(&config, &pool, None).await?;
    let ingest = open_ingest(&config, &pool, router).await?;
    let service = TorrentService::new(pool, ingest);

    let result = if let Some(path) = file {
        service.add_file(&path).await?
    } else if let Some(uri) = magnet {
        service.add_magnet(&uri).await?
    } else if let Some(identifier) = ia {
        service.add_ia(&identifier).await?
    } else {
        unreachable!("choice count was checked")
    };

    println!("info_hash: {}", result.info_hash);
    if let Some(v2) = &result.info_hash_v2 {
        println!("info_hash_v2: {v2}");
    }
    println!("name: {}", result.name);
    println!("state: {}", result.state);
    println!("files: {}", result.file_count);
    println!("bytes: {}", result.total_bytes);
    if let Some(blob) = &result.torrent_blob_hash {
        println!("torrent_blob: {blob}");
    }
    if result.deduplicated {
        println!("duplicate: existing info hash; sources and last_seen_at updated");
    }
    Ok(())
}

async fn torrent_show_cmd(config_path: Option<&Path>, infohash: &str) -> Result<()> {
    let config = load_config(config_path)?;
    let pool = open_pool(&config).await?;
    if !gate::effective_torrents(&pool, &config).await {
        bail!(
            "torrent support is disabled; set [torrents] enabled = true and acknowledge at /torrents/setup"
        );
    }
    let Some(detail) = localwayback_torrent::repo::detail(&pool, infohash).await? else {
        bail!("torrent {infohash} is not indexed");
    };
    let t = &detail.torrent;
    println!("name: {}", t.name);
    println!("info_hash: {}", t.info_hash);
    if let Some(v2) = &t.info_hash_v2 {
        println!("info_hash_v2: {v2}");
    }
    println!("state: {}", t.state);
    println!(
        "source: {}{}",
        t.source,
        t.source_ref
            .as_deref()
            .map(|v| format!(" ({v})"))
            .unwrap_or_default()
    );
    println!("download_policy: {}", t.download_policy);
    println!("files: {}", t.file_count);
    println!("bytes: {}", t.total_bytes);
    println!("bytes_held: {}", t.bytes_held);
    if let Some(blob) = &t.torrent_blob_hash {
        println!("torrent_blob: {blob}");
    }
    if let Some(magnet) = &t.magnet {
        println!("magnet: {magnet}");
    }
    for file in &detail.files {
        println!(
            "file {} {} {} {}",
            file.idx, file.state, file.size_bytes, file.path
        );
    }
    for tracker in &detail.trackers {
        println!(
            "tracker {} tier={} {}",
            tracker.kind, tracker.tier, tracker.url
        );
    }
    for webseed in &detail.webseeds {
        println!("webseed {}", webseed.url);
    }
    for source in &detail.sources {
        println!(
            "source_row {} {} policy={}",
            source.kind, source.value, source.policy
        );
    }
    Ok(())
}

async fn reindex(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let indexed = search::reindex(&pool).await?;
    println!("indexed {indexed} item(s)");
    Ok(())
}

async fn upload_sweep(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;
    let service = open_ingest(&config, &pool, router).await?;
    let report = service
        .sweep_uploads()
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "examined={} expired={} removed_files={} errors={}",
        report.examined, report.expired, report.removed_files, report.errors
    );
    Ok(())
}

async fn tier_migrate(
    config_path: Option<&Path>,
    from: String,
    to: String,
    older_than_days: i64,
    limit: i64,
    delete_source: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    if config.storage.tier(&from).is_none() {
        bail!("unknown source tier {from:?}");
    }
    if config.storage.tier(&to).is_none() {
        bail!("unknown target tier {to:?}");
    }
    let pool = open_pool(&config).await?;
    let queue = JobQueue::new(
        pool,
        format!("cli-{}", localwayback_core::ids::new_id()),
        Duration::from_secs(60),
    );
    let payload = serde_json::json!({
        "source_tier": from,
        "target_tier": to,
        "older_than_days": older_than_days,
        "limit": limit,
        "delete_source": delete_source,
    });
    let id = queue.enqueue("tier_migrate", &payload, 10).await?;
    println!("queued tier_migrate job {id}");
    Ok(())
}

async fn open_ia(config: &Config, pool: &sqlx::AnyPool) -> Result<Arc<IaService>> {
    let router = build_router(config, pool, None).await?;
    let ingest = open_ingest(config, pool, router).await?;
    IaService::from_ingest(ingest).map_err(|err| anyhow!("{err}"))
}

fn split_list(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

async fn ia_item_cmd(
    config_path: Option<&Path>,
    identifier: String,
    collection: Option<String>,
    files: Option<String>,
    tags: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let service = open_ia(&config, &pool).await?;
    let request = ItemRequest {
        identifier,
        file_globs: split_list(files.as_deref()),
        collection,
        tags: split_list(tags.as_deref()),
    };
    if dry_run {
        let plan = service
            .plan(&request)
            .await
            .map_err(|err| anyhow!("{err}"))?;
        println!(
            "{} · {} file(s) · {} bytes · {} skipped",
            plan.identifier, plan.file_count, plan.total_bytes, plan.skipped
        );
        for file in &plan.files {
            println!("  {}  {}  {}", file.size, file.checksum, file.name);
        }
        return Ok(());
    }
    let report = service
        .ingest_item(&request)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "identifier={} downloaded={} skipped={} verified={} quarantined={}",
        report.identifier, report.downloaded, report.skipped, report.verified, report.quarantined
    );
    for file in &report.files {
        println!(
            "  {} {} {} {}",
            file.status, file.verification, file.size_bytes, file.filename
        );
    }
    Ok(())
}

async fn ia_thumbs_cmd(
    config_path: Option<&Path>,
    after: Option<String>,
    limit: i64,
) -> Result<()> {
    if !(1..=500).contains(&limit) {
        bail!("--limit must be between 1 and 500");
    }
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let router = build_router(&config, &pool, None).await?;
    let previews = build_preview_service(&config.preview, &config.storage.data_dir)
        .map_err(|err| anyhow!(err))?
        .ok_or_else(|| {
            anyhow!("preview engine is disabled; enable [preview] to render thumbnails")
        })?;
    let report = localwayback_ia::backfill_capture_thumbs_page(
        &previews,
        &router,
        &pool,
        after.as_deref(),
        limit,
    )
    .await
    .map_err(|err| anyhow!("{err}"))?;
    println!(
        "captures thumbnailed: {} (scanned {})",
        report.updated, report.scanned
    );
    println!(
        "last_cursor: {}",
        report.last_cursor.as_deref().unwrap_or("-")
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn ia_cdx_cmd(
    config_path: Option<&Path>,
    pattern: String,
    from: Option<String>,
    to: Option<String>,
    match_type: String,
    collapse: Option<String>,
    limit: u32,
    max_captures: Option<u64>,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let service = open_ia(&config, &pool).await?;
    let report = service
        .ingest_cdx(&CdxRequest {
            url_pattern: pattern,
            from,
            to,
            match_type: Some(match_type),
            collapse,
            limit: Some(limit),
            offset: 0,
            max_captures,
        })
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "rows={} inserted={} payloads={} missing={} rejected={}",
        report.rows, report.inserted, report.payloads, report.missing_payloads, report.rejected
    );
    if let Some(next) = report.next_offset {
        println!("next_offset={next}");
    }
    Ok(())
}

async fn warc_import_cmd(
    config_path: Option<&Path>,
    file: PathBuf,
    collection: Option<String>,
    tags: Option<String>,
) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = open_pool(&config).await?;
    let service = open_ia(&config, &pool).await?;
    let filename = file
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| anyhow!("not a file: {}", file.display()))?;
    let report = service
        .import_warc(
            &file,
            &filename,
            collection.as_deref(),
            &split_list(tags.as_deref()),
        )
        .await
        .map_err(|err| anyhow!("{err}"))?;
    println!(
        "filename={} item={} records={} responses={}",
        report.filename, report.item_id, report.records, report.responses
    );
    Ok(())
}
