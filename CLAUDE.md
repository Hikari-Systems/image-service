# CLAUDE.md — image-service-rs

Guidance for AI assistants working on this codebase.

---

## What this service does

Accepts image uploads, stores originals in S3, transcodes them to multiple size variants via ImageMagick, and serves signed CloudFront URLs for delivery. Metadata is stored in PostgreSQL (JSONB); a dev-only JSON-file backend exists for local runs (refused unless `imageMetadata.allowLocalDisk` is true). `/api` is guarded by `X-Api-Key` (`server.apiKey`; empty = open with a warning) except the browser-facing `GET /api/image/r/{id}/{size}` redirect. This is a Rust/actix-web rewrite of the original TypeScript/Express service and must remain a drop-in replacement.

---

## Codebase map

```
src/
  main.rs                  — startup: config load, backend init, migrations, server bind
  config.rs                — AppConfig and all sub-structs; custom 3-layer loader
  state.rs                 — AppState struct (concrete, not dyn-based)
  routes/
    mod.rs                 — registers image + category route sets on ServiceConfig
    image.rs               — upload, get, redirect, signed URL, transcode endpoints
    category.rs            — GET /api/category/list
  models/
    image.rs               — ImageRecord, ImageDescriptor, ScaledImage, ImageBackend trait
    image_db.rs            — PostgreSQL backend (sqlx runtime queries, JSONB)
    image_file.rs          — DEV-ONLY local-disk backend (JSON files), gated by allowLocalDisk
  services/
    s3.rs                  — S3Service: wraps aws-sdk-s3, reads file to bytes before upload
    cloudfront.rs          — CloudfrontService: RSA-SHA1 PKCS1v15 signed URL generation
    imagemagick.rs         — ImageMagickService: spawns `magick` as a subprocess
    downloader.rs          — DownloaderService: reqwest-based image fetcher
    svg_sanitiser.rs       — is_markup, sanitise_svg: rebuilds an SVG from an allowlist (quick-xml)
  helpers/
    transcode.rs           — process_image, transcode_image, scale_one, full_transcode
static/
  index.html               — test upload page (embedded via include_str! at compile time)
migrations/
  *.sql                    — sqlx migrations, run automatically on startup when db backend active
config.json                — default config values baked into the image
```

---

## Critical implementation decisions

### Config loading (`config.rs`)
**Do not use the `config` crate.** It normalises JSON keys to lowercase, which breaks `camelCase` field names like `bucketName`, `accessKeyId`, `caCertFile`. The custom loader in `AppConfig::load()` uses `serde_json::Value` for layering and `deep_merge()` for the sandbox override, then deserialises in one step.

Config priority (lowest → highest):
1. `config.json` in the working directory
2. `/sandbox/config.json` — always checked; silently ignored if absent; contains secrets/env-specific overrides
3. Env vars with `__` separator, exact camelCase path segments (e.g. `s3__bucketName=foo`)

### AppState (`state.rs`)
`AppState` is a **concrete struct**, not `web::Data<dyn Trait>`. The `Arc<dyn ImageBackend>` field is the only dynamic dispatch used; all other services are concrete. `web::Data<AppState>` extraction in handlers requires `AppState: !Sized` guard — concrete struct avoids this issue.

### Route registration (`routes/image.rs`)
Routes are registered directly on `web::ServiceConfig`, **never inside `web::scope("")`**. An empty scope matches all paths and swallows 404s, preventing other routes from matching.

Route order matters: `POST /api/image/{id}/transcode` must be registered **before** `POST /api/image/{category}` to prevent the `{category}` wildcard from consuming `transcode` as a category name.

### S3 uploads (`services/s3.rs`)
Files are read into memory with `tokio::fs::read()` before constructing `ByteStream`. Using `ByteStream::from_path()` with `behavior_version_latest()` causes silent hangs on PNG uploads — the SDK's streaming checksum computation deadlocks on certain file types/sizes.

### ImageMagick resizing (`helpers/transcode.rs`)
Size variants are processed **sequentially**, not via `join_all`. Parallel S3 uploads from concurrent ImageMagick outputs caused the third upload to hang indefinitely due to AWS SDK HTTP connection pool state.

Temp files the service writes by name (ImageMagick output, sanitised SVG, a downloaded source) are `TempPath`s: hold one until the upload is done, and dropping it deletes the file, on an error too. Don't `.keep()` them. Upload temp files (`NamedTempFile` in the route handler) auto-delete on drop.

`extension_from_path()` keeps only known image extensions. The file name comes from the client and ImageMagick chooses its decoder by extension, so `.msl` or `.mvg` would run an upload as a script. Anything else becomes `.bin`, which ImageMagick reads by content. To accept another format, add its extension there.

### Uploads are limited and checked before they are stored
`upload.maxBytes` (64 MiB) is counted in `upload_image` as the bytes arrive; over it is a 413. It applies to the `image` field
only: other fields are read and dropped.

`checked_source()` in `helpers/transcode.rs` is the only way to make a `Source`, which is what gets stored and transcoded.
Anything declared as SVG, or whose content starts with `<`, is sanitised and stored as `.svg` / `image/svg+xml`, or refused
with `SvgRefused` (a 422). It goes by content because the client chooses the name and the type, and a browser opens
`text/xml` as a document too. Keep new write paths on `checked_source`.

The sanitiser (`services/svg_sanitiser.rs`) writes out only what it knows. It must keep what drawing programs export (`<style>`,
gradients, every presentation attribute): the size variants are made from its output. To allow another element, add it to
`ELEMENTS` with a test that shows it can't run or load anything.

### CloudFront signing (`services/cloudfront.rs`)
A signed URL is a credential until it expires: never log one.

Uses `rsa` crate with `rsa::pkcs1v15::SigningKey<sha1::Sha1>`. PKCS1v15 with SHA-1 is required by CloudFront — RSA-PSS or SHA-256 will not work. The private key is loaded from either `cloudfront.privateKey` (inline PEM) or `cloudfront.privateKeyFile` (path to PEM file).

`cf_base64()` applies CloudFront's modified base64 alphabet (per AWS docs): `+` → `-`, `/` → `~`, `=` → `_`. Note: this is NOT standard URL-safe base64 (`/`→`_`, `=`→`~`) — the `/` and `=` mappings are the opposite of what you'd expect.

### sqlx queries (`models/image_db.rs`)
Use **runtime queries** (`query_as::<_, Row>(sql).bind(value)`) not compile-time macros (`query_as!`). The macro requires `DATABASE_URL` at compile time, which breaks Docker builds without a live database.

### Static file serving
`static/index.html` is embedded via `include_str!("../static/index.html")` and served from a handler. Do not use `actix-files` for this — the relative path `./static` resolves incorrectly in the container's working directory.

### TLS / OpenSSL
`reqwest` is configured with `default-features = false, features = ["rustls-tls", ...]`. This avoids the `openssl`/`pkg-config` dependency which is not available in the build stage. All TLS goes through `rustls`.

---

## Running tests

```
cargo test
cargo test --test architecture   # architecture guards only
cargo clippy --all-targets --all-features -- -D warnings
```

## Architecture guards

**Archetype: data service, MEDIA variant.** It owns the image metadata
(Postgres via sqlx when `imageMetadata.storage` is `"db"`, schema in
`migrations/` applied at startup with `sqlx::migrate!`; JSON files when it is
`"file"`) and presents REST operations on images. As a media service it also
moves bytes: one named fetch module, one named storage module, one named
process module. No sessions, no user identity (API-key auth only), no GraphQL.
Controllers and MCP servers enforce different rules; see the `hs-rust-archunit`
skill.

`tests/architecture.rs` uses ArchUnitRust (`archunit` dev-dependency). The
Dockerfile runs it, so a violation fails the image build. It enforces:

- **Layers:** `routes/**` (actix-web REST) and `services/sweeper.rs` (the
  transcode sweep job) → `helpers/**` (media pipeline) → `state.rs` →
  `services/*` adapters (s3, downloader, imagemagick, cloudfront, svg_sanitiser)
  → `traced.rs`/`config.rs`; `models/**` (entities: `ImageBackend` + db/file
  impls) at the bottom, depending on nothing. `config.rs` is a leaf of typed
  sections injected via constructors/`AppState`. `main.rs` is the composition
  root and sits outside every layer. No cycles.
- **Crate confinement:** sqlx only in `models/**` and `main.rs`; routes hold no
  SQL text. actix-web only in `routes/**` and `main.rs`; actix-multipart only in
  `routes/**`. MEDIA variant: reqwest only in `services/downloader.rs` (the fetch
  module), the AWS SDK only in `services/s3.rs` (the storage module), process
  spawning only in `services/imagemagick.rs`. hs_utils only in `main.rs`,
  `config.rs`, `traced.rs` and the fetch module. No tokio in routes. Banned:
  axum, async-graphql, rmcp, session/identity (Kratos/Hydra, session stores,
  JWT), other DB/cache crates.
- **12-factor:** env access only in `config.rs`/`main.rs`. No hard-coded URLs in
  routes/models/services/helpers. No shared mutable statics. Only `main.rs`
  binds a port (`hs_utils::server::run`, actix's graceful SIGTERM drain) and
  the OTel guard is flushed under a deadline by `flush_otel`. No `println!`
  outside `main.rs`. No file-logging crates. Filesystem: writes only in the
  MEDIA scratch files (per-request temp files: `routes/image.rs`,
  `helpers/transcode.rs`, `services/{downloader,imagemagick,svg_sanitiser}.rs`)
  and the dev-only local-disk metadata backend; reads additionally in `config.rs`,
  `services/s3.rs` (uploads a scratch file), `services/cloudfront.rs`
  (`privateKeyFile`) and `services/sweeper.rs` (`/proc/loadavg`).
- **Dev-only local disk (HIK-770):** `models/image_file.rs`, the
  `imageMetadata.storage: "file"` backend, is the one module allowed to keep
  metadata on local disk. `ImageMetadataConfig::resolve_storage` refuses it at
  startup unless `imageMetadata.allowLocalDisk` is true (unknown values are
  refused too, never a fallback to disk), the default storage is `"db"`, and
  `dev_local_disk_backend_wired_only_by_root` keeps its construction in
  `main.rs`.
- **API key (HIK-760):** `main.rs::configure_app` mounts `routes::configure`
  under `web::scope("/api").wrap(hs_utils::middleware::ApiKey(..))`; route paths
  inside it are relative (`/image/{id}`). `routes::configure_public` holds the
  routes registered at full path before that scope, outside the key check: only
  `GET /api/image/r/{id}/{size}` (a 302 for `<img src>`).
- **Observability contract:** `hs_utils::otel::init` at startup; every request
  is a server span (`.wrap(hs_utils::otel::actix_trace())`); outbound fetches
  use `.send_traced_opaque()`; every S3 SDK `.send()` is
  `.traced(crate::traced::s3(..))` (a `client_span`); every entity operation is
  a `db.image.<op>` span (`db.system.name` `postgresql` / `filesystem`); the
  media pipeline entry points are `image.*` spans (`image.process`,
  `image.full_transcode`, `image.transcode`, `image.scale`, `image.descriptor`,
  `image.magick.resize`, `image.svg.sanitise`, `image.transcode_sweep.run_once`,
  debug-level `image.transcode_sweep.pass`); each spawned task is `.instrument`ed
  or `.in_current_span()`; `config.json` declares `otel.serviceName`.

If a change trips a guard, fix the design rather than the test. Loosen a rule only
as a deliberate, reviewed decision.

---

## Docker build notes

Three-stage build:
1. `imagemagick` — builds ImageMagick from source, produces a static binary at `/usr/local/bin/magick`
2. `builder` — Rust build stage. Uses stub `src/main.rs` (`fn main() {}`) + `cargo build --release --locked` to cache dependency compilation before copying real source. The stub layer also runs `cargo test --release --locked --no-run` so dev-dependencies (archunit) are cached. Real source is compiled after `find src -name '*.rs' -exec touch {} +` (COPY keeps old mtimes; without the touch cargo ships the stub), then `cargo test --release --locked --test architecture` gates the image on the architecture guards.
3. `runtime` — `debian:bookworm-slim` (not Alpine/musl). Copies binary, ImageMagick, config, migrations, and shared libs.

**Do not attempt static linking with `x86_64-unknown-linux-gnu` + `target-feature=+crt-static`.** Proc-macro crates (`actix-macros`) require the dynamic linker at build time and will fail. Static linking requires musl (`x86_64-unknown-linux-musl` target), which is intentionally avoided here.

**cargo-chef is not worth it** for this single-crate service. The stub `main.rs` pattern achieves the same dependency caching.

---

## Adding a new size variant

1. Add a new entry to `config.json` under `resize`, e.g.:
   ```json
   "xlarge": {
     "width": 800,
     "height": 800,
     "mimeType": "image/jpeg",
     "extension": ".jpg",
     "extraOpts": ""
   }
   ```
2. Add `xlarge` to `resize.sizeKeys` (or to a `scalingSets` entry for a specific category).
3. No code changes needed — `ResizeConfig` uses `#[serde(flatten)]` to capture named size entries.

## Adding a new category

Add an entry to `resize.scalingSets`:
```json
"scalingSets": {
  "avatar": "small,medium",
  "banner": "large,xlarge"
}
```
Upload to `POST /api/image/avatar` to use that size set.

---

## Common gotchas

- Config key names are **case-sensitive**. `bucketname` is not the same as `bucketName`.
- The `/sandbox/config.json` file is the intended mechanism for injecting secrets in production. Never put real credentials in the baked-in `config.json`.
- ImageMagick `memoryLimit` and `mapLimit` are in MiB. Keep them at 256+ to avoid resource contention when processing larger images.
- The `processing` field defaults to `"deferred"` — uploads return immediately without transcoding. Pass `?forceImmediateResize=true` or set `resize.processing` to any non-`"deferred"` value to transcode synchronously.
- `forceImmediateResize` also takes a comma-separated variant list (`?forceImmediateResize=original,small`) meaning "produce exactly these before responding", and `?defer=large` is the denylist form, subtracted from whatever the list and `resize.processing` selected. `defer` wins when a key appears in both. Both are parsed by `ResizeSelection` in `helpers/transcode.rs`; unknown keys are rejected with a `400` in the route handler, before anything is uploaded.
- Because an unrecognised value is now a size key rather than a silent "false", `forceImmediateResize` accepts the usual boolean spellings (`yes`/`y`/`on`/`1`/`all`, `no`/`n`/`off`/`0`/`none`). Previously only the literal `true` counted, so `?forceImmediateResize=yes` quietly meant *deferred*; it now means yes. Keep `is_truthy`/`is_falsey` in sync if the API grows another boolean-ish parameter.
- **`original` is a reserved variant name, not a size key.** It is a named field on `ResizeConfig`, consumed by serde before the `#[serde(flatten)] sizes` map, so `get_size("original")` is always `None`. It must never reach `scale_one`, which would abort the whole transcode. Never add it to `sizeKeys` or a `scalingSets` entry.
- **Partial transcodes merge, they do not replace.** `transcode_image` folds newly produced variants into `to_overwrite.resized_files` by size key and leaves `original_s3_path` untouched unless the original was produced in that pass. Any new write path must preserve this or a follow-up `POST /api/image/{id}/transcode?sizes=…` will erase the earlier pass's work.
- Database migrations run automatically when `imageMetadata.storage = "db"`. The migration table (`_sqlx_migrations`) is idempotent — running against an already-migrated database is safe.

---

## Instrumented calls (hs-utils otel)

Traces and metrics come from hs-utils' `otel` module. All of it is inert until `otel.enabled` is set, so it runs
without a Collector or Honeycomb key. The full reference is hs-utils' `CLAUDE.md`; this repo takes hs-utils 0.56.0 from
crates.io.

**Startup.**
- `let _otel = hs_utils::otel::init(&log_level, &cfg.otel)?;` replaces `logging::init`, with the same level
  string. Call it inside the runtime and hold `_otel` for the whole of `main`; dropping it flushes the
  exporters.
- Add `#[serde(default)] pub otel: hs_utils::otel::OtelConfig` to the config, and ship
  `"otel": { "enabled": "false", "serviceName": "image-service" }` in `config.json`.
- `.wrap(hs_utils::otel::actix_trace())` on the `App`, in place of `.wrap(hs_utils::middleware::timing())`
  (feature `otel-actix`). It names spans by route template and adopts the caller's `traceparent`.
- **A path segment that is a credential** (`/hooks/{token}`, a magic-link token): install a redactor before
  serving, `hs_utils::otel::set_path_redactor(redact_fn)`. The layer records the concrete `url.path` otherwise.
  Replacing a hand-rolled `TraceLayer` that redacted paths means moving its redaction here.

**Outbound HTTP: `.send_traced()`, never `.send()`.**
```rust
use hs_utils::http_client::SendTraced as _;
let resp = state.http.get(&url).header("X-Api-Key", &key).send_traced().await?;
```
- It records the call as a client span with status and duration, with query values redacted.
- With `otel`, it sends `traceparent`, so the service on the other end continues this trace. A bare `.send()` is
  a call no trace can see, and starts an unconnected trace on the far side.
- **A URL that is its own credential** uses `.send_traced_opaque()`, which records only `scheme://host:port`.
  That covers Slack and Discord webhooks, a user-supplied target, and an MCP server URL with a key in it.
- Needs the hs-utils feature `http-client`.
- Once every call is converted, add a `clippy.toml` so new code can't drop out of the trace:
```toml
disallowed-methods = [
    { path = "reqwest::RequestBuilder::send", reason = "use .send_traced() (hs_utils::http_client::SendTraced) so the call is traced and carries traceparent" },
]
```

**Queries.**
- sqlx already logs each statement (target `sqlx::query`, SQL text without bind values).
- For a span per repository call, use `#[tracing::instrument(skip_all, name = "db.<operation>",
  fields(db.system.name = "postgresql"))]`.
- `db.slowqueryms` sets the slow-statement warning (default 1000).

**Name operations, never data.**
- Span names, `client_span`'s system and operation, and metric labels are constants from code.
- No ids, emails, keys, tokens or SQL literals: spans go to a third-party store, and every distinct value is a
  new series there.
- If you need a value, record it as a field in the handler, where a reviewer can see it.

**Metrics need no extra code.** `otel::init` and the layers above report:
- request durations and in-flight requests, by route;
- outbound latency, by host;
- DB pool use;
- process and container CPU, memory, I/O and pressure stall (the container's iowait).

Set `otel__metricsEnabled: "false"` to keep traces only.

## Opengrep rules

`.github/workflows/opengrep.yml` scans pull requests and builds; any finding stops the image being tagged. It covers what
`tests/architecture.rs` can't see: the shape of an expression and where a value flows.

- The shared rules come from hs-utils' `opengrep/`, at the tag of the version in `Cargo.lock`, so bumping hs-utils can bring
  new ones. `.opengrep/classes` lists the classes this service opts into: `api`, `postgres`, `closed-errors`,
  `outbound-paths`.
- `.opengrep/rules/image-service.yml`: signed URLs stay out of the logs, scratch files delete themselves, S3 uploads come from
  memory, sizes are made one at a time, a partial transcode merges, ImageMagick's file suffix is a checked one.
- `.opengrep/applied-migrations` lists the migrations that have run somewhere: add a new file instead of editing one.

With a clone of hs-utils-rs at that tag: `<hs-utils-rs>/opengrep/run.sh test`, then `scan`. For a false positive, put
`// nosemgrep: <rule-id>` on the line or the line above, with the reason.

## Supply chain and coverage

`.github/workflows/guardrails.yml` also gates the tag. It fetches every crate in `Cargo.lock` through Socket Firewall, and runs
the tests with a line-coverage floor (`.coverage-floor`). Raise the floor when coverage rises; never lower it to pass.

## Local traces

The local compose has a collector and Jaeger (<http://localhost:16686>, query API
`/api/traces?service=image-service`). Spans, metrics and logs also go to `dev/out/*.jsonl`. Check a change there.
