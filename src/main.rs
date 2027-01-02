mod config;
mod helpers;
mod models;
mod routes;
mod services;
mod state;
mod traced;

use actix_web::{middleware, web, App, HttpResponse};
use anyhow::{Context, Result};
use std::sync::Arc;
use tracing::info;

use config::{AppConfig, MetadataStorage};
use models::image::ImageBackend;
use models::image_db::DbBackend;
use models::image_file::FileBackend;
use services::cloudfront::CloudfrontService;
use services::downloader::DownloaderService;
use services::imagemagick::ImageMagickService;
use services::s3::S3Service;
use state::AppState;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    hs_utils::healthcheck::check_subcommand(
        AppConfig::load().map(|c| c.server.port).unwrap_or(3000),
    );

    if let Err(e) = run().await {
        eprintln!("Fatal error: {:#}", e);
        std::process::exit(1);
    }
    Ok(())
}

/// `argv[1] == "transcode-sweep"` → `Some((batch, max_load))`, from the optional
/// positional `argv[2]` (image count) and `argv[3]` (load-average ceiling).
/// Returns `None` for a normal server start.
///
/// `max_load` is a **command-line** argument rather than config on purpose: it is a
/// property of *when this particular invocation runs*, not of the service. The cron
/// entry that fires every minute wants a ceiling; an operator draining a backlog by
/// hand does not, and should not have to edit config to say so. Absent means no
/// check at all, which keeps the plain `transcode-sweep` behaviour untouched.
///
/// Parsed rather than handed to a CLI crate because this is the second subcommand
/// in the binary and the first (`healthcheck`) is argv-matched too — a dependency
/// would be more machinery than the feature.
fn transcode_sweep_subcommand() -> Option<(Option<u32>, Option<f64>)> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("transcode-sweep") {
        return None;
    }
    // A value that is present but unparseable is a typo in a cron line, and
    // silently treating it as "no ceiling" would disable the throttle exactly
    // where it was asked for. Say so; still run, because refusing to sweep over a
    // malformed argument is the worse failure.
    let batch = parse_arg_or_warn(args.next(), "batch size");
    let max_load = parse_arg_or_warn(args.next(), "load-average ceiling");
    Some((batch, max_load))
}

fn parse_arg_or_warn<T: std::str::FromStr>(raw: Option<String>, what: &str) -> Option<T> {
    let raw = raw?;
    match raw.parse() {
        Ok(v) => Some(v),
        Err(_) => {
            tracing::warn!("transcode-sweep: ignoring unparseable {what} {raw:?}");
            None
        }
    }
}

async fn run() -> Result<()> {
    let cfg = AppConfig::load().context("Failed to load application config")?;

    // Held for all of `run`: dropping it flushes the exporters, which
    // `flush_otel` does under a deadline once the server (or a sweep) is done.
    let otel = hs_utils::otel::init(&cfg.log.level, &cfg.otel)?;

    info!("image-service starting on port {}", cfg.server.port);

    if cfg.server.api_key.trim().is_empty() {
        tracing::warn!("server.apiKey is empty: /api is unauthenticated");
    }

    // Refuses to start on `storage: "file"` unless `allowLocalDisk` opts in.
    let storage = cfg.image_metadata.resolve_storage()?;
    let backend: Arc<dyn ImageBackend> = match storage {
        MetadataStorage::Db => {
            info!("Using PostgreSQL backend, running migrations…");
            let pool = hs_utils::db::build_pool(&cfg.db).await?;
            run_migrations(&pool).await?;
            Arc::new(DbBackend::new(pool))
        }
        MetadataStorage::DevLocalDisk => {
            tracing::warn!(
                "DEV ONLY: image metadata is stored as JSON files on local disk at {} \
                 (imageMetadata.storage=\"file\", allowLocalDisk=true). It is lost when \
                 the container goes and is not shared between replicas. Never deploy this.",
                cfg.image_metadata.parent_path
            );
            Arc::new(FileBackend::new(cfg.image_metadata.parent_path.clone()))
        }
    };

    let cf_service = CloudfrontService::new(&cfg.cloudfront)
        .context("Failed to initialise CloudFront service")?;

    info!("S3 bucket: {}", cfg.s3.bucket_name);

    let app_state = web::Data::new(AppState {
        s3: S3Service::new(&cfg.s3),
        cf: cf_service,
        magick: ImageMagickService::new(&cfg),
        downloader: DownloaderService::new(),
        backend,
        config: cfg.clone(),
    });

    // `server transcode-sweep [n]` — run one pass and exit, instead of serving.
    //
    // The same shape as the `healthcheck` subcommand, and for the same reason:
    // it needs the service's own config, credentials and ImageMagick, so a
    // shell script cannot stand in for it. Two things it buys that the in-process
    // loop does not:
    //
    //   * an **external** scheduler can drive the sweep (a systemd timer, a cron
    //     entry, a one-shot container) with `transcodeSweep.enabled` left false —
    //     useful when you want the backlog cleared on a schedule you control
    //     rather than on every replica independently;
    //   * a **manual** trigger, to drain a backlog or check the claim behaves,
    //     without waiting out an interval or restarting anything.
    //
    // It takes the same lease as the loop does, so running it by hand while the
    // loop is also on is safe — the two cannot pick the same image.
    if let Some((n, max_load)) = transcode_sweep_subcommand() {
        let result = services::sweeper::run_once(&app_state, n, max_load).await;
        flush_otel(otel).await;
        return result;
    }

    // The background pass that completes deferred variants. Gated here rather
    // than inside the loop so the "it will do nothing" case is one line at
    // startup instead of silence: only the Postgres backend can claim an image
    // exclusively, and on the file backend every replica would transcode every
    // image — worse than not sweeping at all.
    if cfg.resize.transcode_sweep.is_enabled() {
        if storage == MetadataStorage::Db {
            services::sweeper::spawn(app_state.clone().into_inner());
        } else {
            tracing::warn!(
                "transcode sweep is enabled but imageMetadata.storage is {:?}; \
                 only the db backend can claim an image exclusively, so the sweep \
                 is disabled — set storage to \"db\" to use it",
                cfg.image_metadata.storage
            );
        }
    }

    let port = cfg.server.port;
    let api_key = cfg.server.api_key.clone();

    let result = hs_utils::server::run(port, move || {
        App::new()
            // Outermost: a server span per request, named by route template,
            // continuing the caller's traceparent.
            .wrap(hs_utils::otel::actix_trace())
            // /healthcheck is polled constantly by the load balancer — keep it
            // out of the request log.
            .wrap(middleware::Logger::default().exclude("/healthcheck"))
            .app_data(app_state.clone())
            .configure(|c| configure_app(c, api_key.clone()))
    })
    .await;

    flush_otel(otel).await;
    result
}

/// How long shutdown waits for the exporters to flush before giving up on
/// whatever spans are still buffered (an unreachable Collector would otherwise
/// hold the process past its stop timeout).
const OTEL_FLUSH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Drop the otel guard (which flushes traces and metrics) under a deadline.
async fn flush_otel(otel: hs_utils::otel::OtelGuard) {
    let started = std::time::Instant::now();
    let flushed = tokio::time::timeout(
        OTEL_FLUSH_DEADLINE,
        tokio::task::spawn_blocking(move || drop(otel)),
    )
    .await;
    // `warn!` on the timeout arm: spans were dropped, a degraded shutdown.
    if flushed.is_err() {
        tracing::warn!(
            shutdown.otel_flush_ms = started.elapsed().as_millis(),
            "the otel flush hit its deadline and spans were dropped"
        );
    } else {
        tracing::info!(
            shutdown.otel_flush_ms = started.elapsed().as_millis(),
            "otel flushed"
        );
    }
}

/// Every route, and which of them need `X-Api-Key`.
///
/// Open: `/healthcheck` (the Docker/LB probe sends no key), the `/test` upload page,
/// and the browser-facing `GET /api/image/r/{id}/{size}` redirect (`<img src>` cannot
/// send a header). Everything else under `/api` is behind
/// [`hs_utils::middleware::ApiKey`]; an empty key lets all of it through (warned at
/// startup), so the code can ship before the fleet secret holds a key.
fn configure_app(cfg: &mut web::ServiceConfig, api_key: String) {
    cfg.route(
        "/healthcheck",
        web::get().to(|| async { HttpResponse::Ok().body("OK") }),
    )
    // Before the scope, so the redirect matches here rather than inside it.
    .configure(routes::configure_public)
    // A non-empty scope, so it doesn't swallow 404s the way web::scope("") would.
    .service(
        web::scope("/api")
            .wrap(hs_utils::middleware::ApiKey(api_key))
            .configure(routes::configure),
    )
    .route("/test", web::get().to(test_page))
    .route("/test/", web::get().to(test_page));
}

async fn test_page() -> HttpResponse {
    static HTML: &str = include_str!("../static/index.html");
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(HTML)
}

async fn run_migrations(pool: &sqlx::PgPool) -> Result<()> {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .context("Failed to run database migrations")?;
    info!("Database migrations completed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test};

    /// Real routes over a throwaway dev-disk backend (empty, so lookups 404) and
    /// unsigned CloudFront. Nothing here reaches S3 or Postgres.
    fn state(dir: &std::path::Path) -> web::Data<AppState> {
        state_with(AppConfig::default(), dir)
    }

    fn state_with(cfg: AppConfig, dir: &std::path::Path) -> web::Data<AppState> {
        web::Data::new(AppState {
            s3: S3Service::new(&cfg.s3),
            cf: CloudfrontService::new(&cfg.cloudfront).unwrap(),
            magick: ImageMagickService::new(&cfg),
            downloader: DownloaderService::new(),
            backend: Arc::new(FileBackend::new(dir.display().to_string())),
            config: cfg,
        })
    }

    async fn status(api_key: &str, path: &str, sent_key: Option<&str>) -> StatusCode {
        let dir = tempfile::tempdir().unwrap();
        let key = api_key.to_string();
        let app = test::init_service(
            App::new()
                .app_data(state(dir.path()))
                .configure(move |c| configure_app(c, key.clone())),
        )
        .await;
        let mut req = test::TestRequest::get().uri(path);
        if let Some(k) = sent_key {
            req = req.insert_header(("X-Api-Key", k));
        }
        test::call_service(&app, req.to_request()).await.status()
    }

    const LIST: &str = "/api/category/list";
    const IMAGE: &str = "/api/image/00000000-0000-4000-8000-000000000000";

    #[actix_web::test]
    async fn a_configured_key_is_required_on_api_routes() {
        assert_eq!(status("k3y", LIST, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status("k3y", LIST, Some("wrong")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status("k3y", IMAGE, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status("k3y", LIST, Some("k3y")).await, StatusCode::OK);
        assert_eq!(
            status("k3y", IMAGE, Some("k3y")).await,
            StatusCode::NOT_FOUND
        );
    }

    #[actix_web::test]
    async fn an_empty_key_leaves_api_open() {
        assert_eq!(status("", LIST, None).await, StatusCode::OK);
        assert_eq!(status("", IMAGE, None).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn health_test_page_and_browser_redirect_stay_open() {
        assert_eq!(status("k3y", "/healthcheck", None).await, StatusCode::OK);
        assert_eq!(status("k3y", "/test", None).await, StatusCode::OK);
        // Reaches the handler (404: no such image) rather than the key check.
        let redirect = "/api/image/r/00000000-0000-4000-8000-000000000000/small";
        assert_eq!(status("k3y", redirect, None).await, StatusCode::NOT_FOUND);
    }

    // ---- POST /api/image/s/batch ----

    use models::image::{ImageRecord, ScaledImage};
    use serde_json::{json, Value};

    const BATCH: &str = "/api/image/s/batch";
    /// Has a thumbnail and an original.
    const FULL: &str = "11111111-1111-4111-8111-111111111111";
    /// Original only.
    const ORIG_ONLY: &str = "22222222-2222-4222-8222-222222222222";
    /// Downloaded source only.
    const DL_ONLY: &str = "33333333-3333-4333-8333-333333333333";
    /// A record with no usable path at all.
    const EMPTY: &str = "44444444-4444-4444-8444-444444444444";
    const MISSING: &str = "55555555-5555-4555-8555-555555555555";

    fn record(id: &str, thumb: bool, orig: bool, dl: bool) -> ImageRecord {
        ImageRecord {
            id: Some(id.parse().unwrap()),
            category: Some("photo".to_string()),
            resized_files: thumb.then(|| {
                vec![ScaledImage {
                    size: "auctionThumbnail".to_string(),
                    s3_path: format!("{id}-thumb.jpg"),
                }]
            }),
            original_s3_path: orig.then(|| format!("{id}-orig.jpg")),
            downloaded_s3_path: dl.then(|| format!("{id}-dl.jpg")),
            ..Default::default()
        }
    }

    /// State over a dev-disk backend seeded with the records above. Unsigned
    /// CloudFront with an empty base URL, so a path `p` resolves to `/p`.
    async fn seeded_state(dir: &std::path::Path) -> web::Data<AppState> {
        let st = state(dir);
        for r in [
            record(FULL, true, true, true),
            record(ORIG_ONLY, false, true, true),
            record(DL_ONLY, false, false, true),
            record(EMPTY, false, false, false),
        ] {
            st.backend.upsert(r).await.unwrap();
        }
        st
    }

    /// The keyed app (key `k3y`) over [`seeded_state`].
    macro_rules! seeded_app {
        ($dir:expr) => {
            test::init_service(
                App::new()
                    .app_data(seeded_state($dir).await)
                    .configure(|c| configure_app(c, "k3y".to_string())),
            )
            .await
        };
    }

    fn batch_req(body: Value) -> test::TestRequest {
        test::TestRequest::post()
            .uri(BATCH)
            .insert_header(("X-Api-Key", "k3y"))
            .set_json(body)
    }

    fn entries(pairs: &[(&str, &str)]) -> Value {
        json!({ "requests": pairs.iter().map(|(id, size)| json!({"id": id, "size": size})).collect::<Vec<_>>() })
    }

    /// `POST /api/image/s/batch` reaches the batch handler, not the
    /// `POST /api/image/{category}` upload (which would answer a JSON body with a
    /// 400 multipart error), and sits behind the API key like its GET sibling.
    #[actix_web::test]
    async fn batch_route_reaches_the_batch_handler_not_upload() {
        let dir = tempfile::tempdir().unwrap();
        let app = seeded_app!(dir.path());

        let resp =
            test::call_service(&app, batch_req(json!({ "requests": [] })).to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(body, json!({ "urls": [] }));

        let unkeyed = test::TestRequest::post()
            .uri(BATCH)
            .set_json(json!({ "requests": [] }))
            .to_request();
        assert_eq!(
            test::call_service(&app, unkeyed).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    /// Order and length follow the request; missing, malformed and path-less
    /// entries are null without failing the rest; a repeated id resolves twice.
    #[actix_web::test]
    async fn a_mixed_batch_keeps_order_and_nulls_the_bad_entries() {
        let dir = tempfile::tempdir().unwrap();
        let app = seeded_app!(dir.path());

        let resp = test::call_service(
            &app,
            batch_req(entries(&[
                (FULL, "auctionThumbnail"),
                (MISSING, "auctionThumbnail"),
                ("not-a-uuid", "auctionThumbnail"),
                (EMPTY, "auctionThumbnail"),
                (FULL, "auctionThumbnail"),
                (ORIG_ONLY, "auctionThumbnail"),
            ]))
            .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(
            body,
            json!({ "urls": [
                format!("/{FULL}-thumb.jpg"),
                null,
                null,
                null,
                format!("/{FULL}-thumb.jpg"),
                format!("/{ORIG_ONLY}-orig.jpg"),
            ]})
        );
    }

    /// Each entry falls back exactly as `GET /api/image/s/{id}/{size}` does:
    /// exact size, then original, then downloaded. Checked against that route.
    #[actix_web::test]
    async fn batch_size_fallback_matches_the_single_route() {
        let dir = tempfile::tempdir().unwrap();
        let app = seeded_app!(dir.path());

        let pairs = [
            (FULL, "auctionThumbnail"),
            (FULL, "auctionLarge"),
            (ORIG_ONLY, "auctionThumbnail"),
            (DL_ONLY, "auctionThumbnail"),
        ];
        let resp = test::call_service(&app, batch_req(entries(&pairs)).to_request()).await;
        let body: Value = test::read_body_json(resp).await;
        let urls = body["urls"].as_array().unwrap();
        assert_eq!(
            urls,
            &vec![
                json!(format!("/{FULL}-thumb.jpg")),
                json!(format!("/{FULL}-orig.jpg")),
                json!(format!("/{ORIG_ONLY}-orig.jpg")),
                json!(format!("/{DL_ONLY}-dl.jpg")),
            ]
        );

        for ((id, size), batch_url) in pairs.iter().zip(urls) {
            let req = test::TestRequest::get()
                .uri(&format!("/api/image/s/{id}/{size}"))
                .insert_header(("X-Api-Key", "k3y"))
                .to_request();
            let single: Value = test::call_and_read_body_json(&app, req).await;
            assert_eq!(&single["url"], batch_url, "{id} {size}");
        }
    }

    #[actix_web::test]
    async fn a_batch_over_the_limit_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let app = seeded_app!(dir.path());
        let max = routes::image::MAX_BATCH_URLS;

        let at_limit = vec![(FULL, "auctionThumbnail"); max];
        let resp = test::call_service(&app, batch_req(entries(&at_limit)).to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(body["urls"].as_array().unwrap().len(), max);

        let over = vec![(FULL, "auctionThumbnail"); max + 1];
        let resp = test::call_service(&app, batch_req(entries(&over)).to_request()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let msg = String::from_utf8(test::read_body(resp).await.to_vec()).unwrap();
        assert!(msg.contains("maximum 500"), "{msg}");
    }

    // ---- POST /api/image/{category} ----

    /// What the stand-in bucket was sent: key, content type and body.
    type Puts = std::sync::Mutex<Vec<[String; 3]>>;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn put_object(
        req: actix_web::HttpRequest,
        body: web::Bytes,
        puts: web::Data<Puts>,
    ) -> HttpResponse {
        let mime = req
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let body = String::from_utf8_lossy(&body).into_owned();
        puts.lock()
            .unwrap()
            .push([req.path().to_string(), mime, body]);
        HttpResponse::Ok().finish()
    }

    /// Post one file over a real socket to a service whose limit is 1,000,000 bytes. Returns the
    /// status, the response body and what reached the bucket.
    async fn upload(name: &str, mime: &str, file: &[u8]) -> (u16, String, Vec<[String; 3]>) {
        let puts = web::Data::new(Puts::default());
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.upload.max_bytes = 1_000_000;
        cfg.resize.processing = "deferred".into();

        let bucket = {
            let puts = puts.clone();
            // nosemgrep: direct-http-server -- a stand-in bucket on a free port, for a test
            actix_web::HttpServer::new(move || {
                App::new()
                    .app_data(puts.clone())
                    .app_data(web::PayloadConfig::new(2_000_000))
                    .default_service(web::to(put_object))
            })
        }
        .workers(1)
        .bind("127.0.0.1:0")
        .unwrap();
        cfg.s3.endpoint_url = format!("http://{}", bucket.addrs()[0]);
        cfg.s3.bucket_name = "b".into();
        cfg.s3.region = "us-east-1".into();

        let st = state_with(cfg, dir.path());
        // nosemgrep: direct-http-server -- on a free port, for a test
        let service = actix_web::HttpServer::new(move || {
            App::new()
                .app_data(st.clone())
                .configure(|c| configure_app(c, String::new()))
        })
        .workers(1)
        .bind("127.0.0.1:0")
        .unwrap();
        let address = service.addrs()[0];

        let (bucket, service) = (bucket.run(), service.run());
        let handles = [bucket.handle(), service.handle()];
        actix_web::rt::spawn(bucket);
        actix_web::rt::spawn(service);

        let mut body = format!(
            "--X\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{name}\"\r\n\
             Content-Type: {mime}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(file);
        body.extend_from_slice(b"\r\n--X--\r\n");
        let head = format!(
            "POST /api/image/photo HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Content-Type: multipart/form-data; boundary=X\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let (mut from, mut to) = tokio::net::TcpStream::connect(address)
            .await
            .unwrap()
            .into_split();
        let mut answer = Vec::new();
        // A refused upload may be cut off while it's being sent, so a write error is no failure.
        let (_, read) = tokio::join!(
            async {
                to.write_all(head.as_bytes()).await?;
                to.write_all(&body).await
            },
            from.read_to_end(&mut answer)
        );
        let answer = String::from_utf8(answer).unwrap();
        let (head, text) = answer
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("no answer: {read:?} {answer:?}"));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        for handle in handles {
            handle.stop(false).await;
        }
        let stored = std::mem::take(&mut *puts.lock().unwrap());
        (status, text.to_string(), stored)
    }

    /// Scratch files with an extension no other test uses.
    fn scratch_files(extension: &str) -> usize {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == extension))
            .count()
    }

    #[actix_web::test]
    async fn an_upload_over_the_limit_is_a_413_and_leaves_nothing() {
        let before = scratch_files("jxl");
        let (status, _, stored) = upload("a.jxl", "image/jxl", &vec![1; 1_000_000]).await;
        assert_eq!((status, stored.len()), (201, 1), "at the limit");

        let (status, body, stored) = upload("a.jxl", "image/jxl", &vec![1; 1_000_001]).await;
        assert_eq!(status, 413);
        assert_eq!(body, "The image is larger than the 1000000 byte limit");
        assert!(stored.is_empty());
        assert_eq!(scratch_files("jxl"), before);

        // Far over it: the client still gets its answer, not a broken connection.
        let (status, _, stored) = upload("a.jxl", "image/jxl", &vec![1; 20_000_000]).await;
        assert_eq!((status, stored.len()), (413, 0));
    }

    /// However it is labelled: the browser goes by the declared type.
    #[actix_web::test]
    async fn an_svg_is_stored_sanitised_however_it_is_labelled() {
        let dirty =
            b"<?xml version='1.0'?><svg onload='alert(1)'><script>alert(1)</script><g/></svg>";
        for (name, mime) in [
            ("a.svg", "image/svg+xml"),
            ("a.svg", "application/octet-stream"),
            ("a.jpg", "image/svg+xml; charset=utf-8"),
            ("a.png", "text/xml"),
            ("a", "text/html"),
        ] {
            let (status, _, stored) = upload(name, mime, dirty).await;
            assert_eq!(status, 201, "{name} {mime}");
            let [[key, stored_mime, body]] = &stored[..] else {
                panic!("{stored:?}");
            };
            assert!(key.ends_with(".svg"), "{key}");
            assert_eq!(stored_mime, "image/svg+xml");
            assert!(!body.contains("alert"), "{body}");
            assert!(body.contains("<g/></svg>"), "{body}");
        }
    }

    #[actix_web::test]
    async fn markup_that_cannot_be_sanitised_is_refused() {
        for (name, file) in [
            ("a.svg", &b"<svg><g></svg>"[..]),
            ("a.svg", b"\x89PNG not an svg"),
            ("a.png", b"<html><script>alert(1)</script></html>"),
        ] {
            let (status, body, stored) = upload(name, "image/png", file).await;
            assert_eq!((status, stored.len()), (422, 0), "{name}");
            assert!(body.contains("SVG"), "{body}");
        }
    }

    #[actix_web::test]
    async fn other_images_are_stored_byte_for_byte() {
        let (status, _, stored) = upload("a.JPG", "image/jpeg", b"\xFF\xD8\xFF not <svg>").await;
        assert_eq!(status, 201);
        assert!(stored[0][0].ends_with(".JPG"));
        assert_eq!(stored[0][1], "image/jpeg");
        assert!(stored[0][2].ends_with(" not <svg>"));
    }
}
