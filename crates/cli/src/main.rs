//! `localwayback` command-line interface.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use localwayback_core::config::Config;
use localwayback_core::db;
use localwayback_core::jobs::{JobQueue, JobRegistry, JobRunner, RunnerConfig};
use localwayback_core::repos::{replicas, tiers};
use localwayback_storage::StorageRouter;
use localwayback_storage::jobs::register_storage_jobs;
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

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP server, job workers and scheduler.
    Serve {
        /// Override `server.bind` (e.g. 127.0.0.1:8420).
        #[arg(long)]
        bind: Option<String>,
    },
    /// Apply database migrations.
    Migrate,
    /// Check configuration, database, migrations and tier health.
    Doctor,
    /// Blob maintenance.
    Blob {
        #[command(subcommand)]
        command: BlobCommand,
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
}

#[derive(Debug, Subcommand)]
enum BlobCommand {
    /// Recompute stored digests and update replica state.
    Verify {
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        hash: Option<String>,
        #[arg(long, default_value_t = 100)]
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
        Command::Serve { bind } => serve(cli.config.as_deref(), bind).await,
        Command::Migrate => migrate(cli.config.as_deref()).await,
        Command::Doctor => doctor(cli.config.as_deref()).await,
        Command::Blob {
            command: BlobCommand::Verify { tier, hash, limit },
        } => blob_verify(cli.config.as_deref(), tier, hash, limit).await,
        Command::Tier {
            command: TierCommand::Probe { tier },
        } => tier_probe(cli.config.as_deref(), tier).await,
        Command::Config {
            command: ConfigCommand::Check,
        } => config_check(cli.config.as_deref()),
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_env("LW_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    Config::load(path).map_err(|err| anyhow!("{err}"))
}

fn prepare_dirs(config: &Config) -> Result<()> {
    for sub in ["", "tmp", "derived", "quarantine", "logs", "backups"] {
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

async fn open_pool(config: &Config) -> Result<sqlx::SqlitePool> {
    let pool = db::connect(&config.database).await?;
    db::migrate(&pool).await?;
    db::ensure_instance_meta(&pool).await?;
    Ok(pool)
}

async fn build_router(
    config: &Config,
    pool: &sqlx::SqlitePool,
    queue: Option<Arc<JobQueue>>,
) -> Result<Arc<StorageRouter>> {
    let enqueuer = queue.map(|queue| queue as Arc<dyn localwayback_core::jobs::JobEnqueuer>);
    let router = StorageRouter::new(&config.storage, pool.clone(), enqueuer)
        .await
        .map_err(|err| anyhow!("{err}"))?;
    Ok(Arc::new(router))
}

async fn serve(config_path: Option<&Path>, bind_override: Option<String>) -> Result<()> {
    let mut config = load_config(config_path)?;
    if let Some(bind) = bind_override {
        config.server.bind = bind;
        config
            .validate()
            .map_err(|err| anyhow!("invalid --bind override: {err}"))?;
    }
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

    let mut registry = JobRegistry::new();
    register_storage_jobs(&mut registry, router.clone());
    let registry = Arc::new(registry);

    let mut per_kind = std::collections::HashMap::new();
    per_kind.insert("tier_replicate".to_string(), config.server.workers.max(1));
    per_kind.insert("blob_heal".to_string(), 2usize);
    let runner = Arc::new(JobRunner::new(
        queue,
        registry,
        RunnerConfig {
            global_concurrency: config.server.workers,
            tick: Duration::from_millis(100),
            per_kind,
        },
    ));

    let shutdown = CancellationToken::new();
    let runner_shutdown = runner.shutdown_token();
    let runner_task = tokio::spawn(async move {
        if let Err(err) = Arc::clone(&runner).run().await {
            warn!(error = %err, "job runner stopped with an error");
        }
    });

    let signal_task = spawn_signal_handler(shutdown.clone());
    let state = localwayback_server::AppState::new(pool, router);
    let settings = localwayback_server::ServeSettings::from_config(&config.server);

    let result = localwayback_server::serve(state, addr, settings, shutdown.clone()).await;

    shutdown.cancel();
    runner_shutdown.cancel();
    signal_task.abort();
    match tokio::time::timeout(Duration::from_secs(35), runner_task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!(error = %err, "job runner task failed"),
        Err(_) => warn!("job runner did not stop within 35s"),
    }

    result.map_err(|err| anyhow!("{err}"))
}

async fn migrate(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    prepare_dirs(&config)?;
    let pool = db::connect(&config.database).await?;
    db::migrate(&pool).await?;
    let applied = db::applied_migrations(&pool).await?;
    let instance = db::ensure_instance_meta(&pool).await?;
    println!("migrations applied: {applied} (instance {instance})");
    Ok(())
}

async fn doctor(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    println!("config: ok");
    println!("  bind: {}", config.server.bind);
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

    let pool = db::connect(&config.database)
        .await
        .context("database connection failed")?;
    db::health(&pool).await.context("database ping failed")?;
    println!("database: ok");

    let applied = db::applied_migrations(&pool).await;
    let total = db::MIGRATOR.iter().count();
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

    let candidates = replicas::verify_candidates(&pool, tier.as_deref(), limit.max(1)).await?;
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
