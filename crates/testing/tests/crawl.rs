//! Crawls of a small fake site, from "capture this" to replayable captures.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use localwayback_core::config::CrawlConfig;
use localwayback_core::domain::PlacementMode;
use localwayback_crawl::service::SeedEntry;
use localwayback_crawl::{
    CaptureReach, CrawlRun, CrawlService, FetchOutcome, FetchRequest, HopResponse, HttpFetcher,
    NewSeed, RunStatus, Scope, SeedKind, WatchSchedule, repo,
};
use localwayback_ingest::IngestService;
use localwayback_testing::harness::{TestEnv, test_env_with};
use parking_lot::Mutex;

type Page = (u16, &'static str, String);

/// Serves `pages`, answers `304` to a matching `If-None-Match`, and logs calls.
#[derive(Default)]
struct Site {
    pages: Mutex<HashMap<String, Page>>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl Site {
    fn put(&self, url: &str, mime: &'static str, body: impl Into<String>) {
        self.pages
            .lock()
            .insert(url.to_string(), (200, mime, body.into()));
    }

    fn fetched(&self, url: &str) -> usize {
        self.calls.lock().iter().filter(|(u, _)| u == url).count()
    }
}

#[async_trait]
impl HttpFetcher for Site {
    async fn fetch(&self, request: FetchRequest) -> localwayback_crawl::Result<FetchOutcome> {
        let cookie = request
            .headers
            .iter()
            .find(|(name, _)| name == "Cookie")
            .map(|(_, value)| value.clone());
        self.calls.lock().push((request.url.clone(), cookie));
        let (status, mime, body) = self
            .pages
            .lock()
            .get(&request.url)
            .cloned()
            .unwrap_or_else(|| (404, "text/html", "missing".to_string()));
        let etag = format!("\"{}\"", blake3::hash(body.as_bytes()).to_hex());
        let fresh = status == 200 && request.if_none_match.as_deref() == Some(etag.as_str());
        let count = self.calls.lock().len();
        Ok(FetchOutcome {
            final_url: request.url.clone(),
            hops: vec![HopResponse {
                url: request.url,
                status: if fresh { 304 } else { status },
                reason: String::new(),
                headers: vec![
                    ("content-type".to_string(), mime.to_string()),
                    ("etag".to_string(), etag),
                    ("set-cookie".to_string(), format!("visit={count}; Path=/")),
                ],
                body: if fresh { Vec::new() } else { body.into_bytes() },
                truncated: false,
                redirect_to: None,
                remote_ip: None,
                elapsed_ms: 1,
                secure: true,
                request_headers: Vec::new(),
            }],
        })
    }
}

async fn crawler(site: &Arc<Site>) -> (TestEnv, Arc<CrawlService>) {
    let env = test_env_with(&["hot"], PlacementMode::DirectToTier, |config| {
        config.crawl = CrawlConfig {
            enabled: true,
            ..CrawlConfig::default()
        };
    })
    .await;
    let ingest = IngestService::new(
        env.pool.clone(),
        env.router.clone(),
        &env.config.storage.data_dir,
        env.config.uploads.clone(),
    )
    .expect("ingest");
    // The politeness delay is at least 250 ms in a real configuration; these
    // tests answer every request themselves.
    let mut config = env.config.clone();
    config.crawl.default_delay_ms = 0;
    let service = CrawlService::new(
        env.pool.clone(),
        Arc::new(config),
        Some(ingest),
        env.config.storage.data_dir.clone(),
        Some(site.clone()),
        None,
    )
    .expect("crawler");
    (env, service)
}

/// Expand and run every batch, as the background jobs do.
async fn finish(env: &TestEnv, service: &CrawlService, run_id: &str) -> CrawlRun {
    let run = repo::get_run(&env.pool, run_id).await.unwrap().unwrap();
    let seed_id = run.seed_id.expect("seed");
    if let Err(err) = service.expand_seed(&seed_id, run_id).await {
        service.fail_run(run_id, &err.to_string()).await;
    }
    for _ in 0..20 {
        if service
            .process_batch(run_id, None)
            .await
            .expect("batch")
            .done
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    repo::get_run(&env.pool, run_id).await.unwrap().unwrap()
}

async fn captured(env: &TestEnv) -> Vec<String> {
    localwayback_core::db::query_scalar(
        "SELECT DISTINCT original_url FROM web_captures WHERE status = 200 ORDER BY original_url",
    )
    .fetch_all(&env.pool)
    .await
    .expect("captures")
}

const PAGE: &str = "https://example.org/blog/post";

fn blog() -> Arc<Site> {
    let site = Arc::new(Site::default());
    site.put(
        PAGE,
        "text/html",
        r#"<link rel=stylesheet href="/a.css"><IMG SRC="https://cdn.example.net/p.png">
           <a href="/blog/post/next">next</a><a href="/other">other</a>"#,
    );
    site.put(
        "https://example.org/a.css",
        "text/css",
        "@import '/b.css'; p { background: url(bg.png) }",
    );
    site.put("https://example.org/b.css", "text/css", "p { color: red }");
    site.put("https://example.org/bg.png", "image/png", "bg");
    site.put("https://cdn.example.net/p.png", "image/png", "p");
    site.put("https://example.org/blog/post/next", "text/html", "next");
    site.put("https://example.org/other", "text/html", "other");
    site
}

#[tokio::test]
async fn capturing_one_page_brings_its_styles_and_pictures_and_nothing_else() {
    let site = blog();
    let (env, service) = crawler(&site).await;
    let run_id = service
        .queue_url_capture(PAGE, None, CaptureReach::Page)
        .await
        .unwrap()
        .run_id
        .unwrap();
    let run = finish(&env, &service, &run_id).await;
    assert_eq!(run.status, RunStatus::Done, "{:?}", run.stopped_reason);
    assert_eq!(
        captured(&env).await,
        [
            "https://cdn.example.net/p.png",
            "https://example.org/a.css",
            "https://example.org/b.css",
            "https://example.org/bg.png",
            PAGE,
        ]
    );
    let counters = run.counters();
    assert_eq!((counters.pages_done, counters.assets_done), (1, 4));
}

#[tokio::test]
async fn cookies_are_replaced_and_stay_with_their_host() {
    let site = blog();
    let (env, service) = crawler(&site).await;
    let out = service
        .queue_url_capture(PAGE, None, CaptureReach::Page)
        .await
        .unwrap();
    finish(&env, &service, &out.run_id.unwrap()).await;
    for (url, cookie) in site.calls.lock().iter() {
        let count = cookie.as_deref().map_or(0, |c| c.matches("visit=").count());
        assert!(count <= 1, "{url} was sent {cookie:?}");
        assert!(!url.contains("cdn.") || count == 0, "{url}: {cookie:?}");
    }
}

#[tokio::test]
async fn the_page_limit_leaves_complete_pages() {
    let site = blog();
    for index in 0..5 {
        let url = format!("https://example.org/p{index}");
        site.put(&url, "text/html", format!("<img src='/p{index}.png'>"));
        site.put(&format!("{url}.png"), "image/png", url.clone());
    }
    let links: String = (0..5).map(|i| format!("<a href='/p{i}'>x</a>")).collect();
    site.put("https://example.org/", "text/html", links);
    let (env, service) = crawler(&site).await;
    let seed = service
        .add_seed(NewSeed {
            name: "site".to_string(),
            kind: SeedKind::Url,
            entry: SeedEntry {
                url: Some("https://example.org/".to_string()),
                ..SeedEntry::default()
            },
            scope: Scope {
                value: "https://example.org/".to_string(),
                max_pages: 3,
                ..Scope::default()
            },
            schedule_cron: None,
            enabled: true,
        })
        .await
        .unwrap();
    let run_id = service.start_run(&seed).await.unwrap();
    let run = finish(&env, &service, &run_id).await;
    assert_eq!(run.stopped_reason.as_deref(), Some("budget_pages"));
    assert_eq!(run.counters().pages_done, 3);
    let urls = captured(&env).await;
    assert_eq!(urls.len(), 5, "two pages, each with its picture: {urls:?}");
}

#[tokio::test]
async fn an_unchanged_front_page_still_leads_to_new_pages() {
    let site = blog();
    site.put(
        "https://example.org/",
        "text/html",
        "<a href='/news'>news</a>",
    );
    site.put("https://example.org/news", "text/html", "old");
    let (env, service) = crawler(&site).await;
    let first = service
        .queue_url_capture(
            "https://example.org/",
            Some(WatchSchedule::Daily),
            CaptureReach::Page,
        )
        .await
        .unwrap();
    finish(&env, &service, &first.run_id.unwrap()).await;

    site.put(
        "https://example.org/news",
        "text/html",
        "<a href='/fresh'>fresh</a>",
    );
    site.put("https://example.org/fresh", "text/html", "fresh");
    let again = service.start_run(&first.seed_id).await.unwrap();
    let run = finish(&env, &service, &again).await;
    assert_eq!(
        run.counters().not_modified,
        1,
        "the front page is unchanged"
    );
    assert!(
        captured(&env)
            .await
            .contains(&"https://example.org/fresh".to_string())
    );

    // A scheduled run the same day downloads nothing, but still looks for links.
    let news = site.fetched("https://example.org/news");
    site.put("https://example.org/late", "text/html", "late");
    let due = service
        .run_due_schedules_at(localwayback_core::ids::now_ms() + 86_400_000)
        .await
        .unwrap();
    let run = finish(&env, &service, &due[0].run_id).await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(run.counters().skipped_revisit, 3);
    assert_eq!(site.fetched("https://example.org/news"), news);
}

#[tokio::test]
async fn a_link_on_every_page_is_not_mistaken_for_a_trap() {
    let site = Arc::new(Site::default());
    let links: String = (0..120).map(|i| format!("<a href='/p{i}'>x</a>")).collect();
    site.put("https://example.org/", "text/html", links);
    for index in 0..120 {
        site.put(
            &format!("https://example.org/p{index}"),
            "text/html",
            format!("<a href='/about'>about</a> {index}"),
        );
    }
    site.put("https://example.org/about", "text/html", "about");
    let (env, service) = crawler(&site).await;
    let seed = site_seed(&service, SeedKind::Url, "https://example.org/").await;
    for round in 1..=2 {
        let run_id = service.start_run(&seed).await.unwrap();
        finish(&env, &service, &run_id).await;
        assert_eq!(site.fetched("https://example.org/about"), round);
    }
}

async fn site_seed(service: &CrawlService, kind: SeedKind, url: &str) -> String {
    let mut entry = SeedEntry::default();
    match kind {
        SeedKind::Sitemap => entry.sitemap = Some(url.to_string()),
        SeedKind::Feed => entry.feed = Some(url.to_string()),
        _ => entry.url = Some(url.to_string()),
    }
    service
        .add_seed(NewSeed {
            name: "seed".to_string(),
            kind,
            entry,
            // What the Crawler screen has always stored.
            scope: Scope {
                value: url.to_string(),
                ..Scope::default()
            },
            schedule_cron: None,
            enabled: true,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn sitemap_and_feed_seeds_fetch_the_pages_they_list() {
    let site = blog();
    let sitemap = "https://example.org/sitemap.xml";
    let feed = "https://example.org/feed.xml";
    site.put(
        sitemap,
        "application/xml",
        format!("<urlset><url><loc> {PAGE} </loc></url></urlset>"),
    );
    site.put(
        feed,
        "application/xml",
        "<rss><item><link>https://example.org/other</link></item></rss>",
    );
    let (env, service) = crawler(&site).await;
    for (kind, url) in [(SeedKind::Sitemap, sitemap), (SeedKind::Feed, feed)] {
        let seed = site_seed(&service, kind, url).await;
        assert!(service.dry_run(&seed).await.unwrap().within_scope >= 1);
        let run_id = service.start_run(&seed).await.unwrap();
        let run = finish(&env, &service, &run_id).await;
        assert_eq!(run.status, RunStatus::Done, "{kind}");
        assert!(run.counters().pages_done >= 1, "{kind}");
    }
    assert!(captured(&env).await.contains(&PAGE.to_string()));
}

#[tokio::test]
async fn a_dead_sitemap_fails_the_run_and_does_not_block_the_site() {
    let site = blog();
    let (env, service) = crawler(&site).await;
    let url = "https://example.org/gone.xml";
    let seed = site_seed(&service, SeedKind::Sitemap, url).await;
    let run_id = service.start_run(&seed).await.unwrap();
    let run = finish(&env, &service, &run_id).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.counters().error.unwrap().contains("404"));
    service.start_run(&seed).await.expect("can be run again");
}

#[tokio::test]
async fn a_run_whose_job_died_is_closed() {
    let site = blog();
    let (env, service) = crawler(&site).await;
    let seed = site_seed(&service, SeedKind::Url, PAGE).await;
    let run_id = service.start_run(&seed).await.unwrap();
    let job = env
        .queue
        .enqueue("crawl_run", &serde_json::json!({}), 0)
        .await
        .unwrap();
    repo::set_run_job(&env.pool, &run_id, &job).await.unwrap();
    assert_eq!(service.reap_orphaned_runs().await.unwrap(), 0);
    env.queue.fail(&job, "disk full").await.unwrap();
    assert_eq!(service.reap_orphaned_runs().await.unwrap(), 1);
    let run = repo::get_run(&env.pool, &run_id).await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.counters().error.as_deref(), Some("disk full"));
}

/// Two writers that read first used to fail with "database is locked".
#[tokio::test]
async fn parallel_claims_and_writes_do_not_lock_each_other_out() {
    let site = blog();
    let (env, service) = crawler(&site).await;
    let seed = site_seed(&service, SeedKind::Url, PAGE).await;
    let run_id = service.start_run(&seed).await.unwrap();
    let mut tasks = Vec::new();
    for worker in 0..4 {
        let (pool, run_id) = (env.pool.clone(), run_id.clone());
        tasks.push(tokio::spawn(async move {
            for index in 0..25 {
                let url = format!("https://example.org/{worker}/{index}");
                repo::enqueue_many(
                    &pool,
                    &run_id,
                    &[repo::EnqueueUrl {
                        url_key: url.clone(),
                        url,
                        depth: 0,
                        parent_url: None,
                        priority: 0,
                    }],
                )
                .await?;
                repo::claim_batch(&pool, &run_id, 1).await?;
            }
            Ok::<_, localwayback_core::CoreError>(())
        }));
    }
    for task in tasks {
        task.await.unwrap().expect("no lock error");
    }
}
