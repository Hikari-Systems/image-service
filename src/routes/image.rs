use actix_multipart::Multipart;
use actix_web::{web, HttpResponse};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use tempfile::Builder as TempBuilder;
use tracing::{debug, error};
use uuid::Uuid;

use crate::helpers::transcode::{
    extension_from_path, full_transcode, get_image_descriptor_with_download_url, process_image,
    ResizeSelection, SvgRefused, ORIGINAL_KEY,
};
use crate::models::image::{ImageRecord, ScaledImage};
use crate::state::AppState;

/// The browser-facing route, registered at its full path outside the keyed `/api`
/// scope: `GET /api/image/r/{id}/{size}` is a 302 meant for `<img src>`, and a
/// browser cannot attach `X-Api-Key`. It must be registered before that scope.
pub fn configure_public(cfg: &mut web::ServiceConfig) {
    cfg.route("/api/image/r/{id}/{size}", web::get().to(get_redirect));
}

/// The keyed routes, relative to the `/api` scope `main.rs` mounts them under.
pub fn configure(cfg: &mut web::ServiceConfig) {
    // Transcode must come before /{id} to avoid being swallowed by the wildcard segment.
    // The batch lookup is registered first too: no current pattern can match
    // `/image/s/batch` as a POST, but it must stay that way if one is added.
    cfg.route("/image/s/batch", web::post().to(get_signed_urls_batch))
        .route("/image/{id}/transcode", web::post().to(transcode_handler))
        .route("/image/s/{id}/{size}", web::get().to(get_signed_url))
        .route("/image/{id}", web::get().to(get_image))
        .route("/image/{category}", web::post().to(upload_image));
}

/// GET /api/image/:id — return image descriptor JSON with a pre-signed original URL.
async fn get_image(path: web::Path<String>, state: web::Data<AppState>) -> HttpResponse {
    let id = path.into_inner();
    debug!("Get by id: {}", id);
    match state.backend.get(&id).await {
        Err(e) => {
            error!("Error getting image id={}: {}", id, e);
            HttpResponse::InternalServerError().finish()
        }
        Ok(record) => match get_image_descriptor_with_download_url(record, &state).await {
            Err(e) => {
                error!("Error building descriptor for id={}: {}", id, e);
                HttpResponse::InternalServerError().finish()
            }
            Ok(None) => HttpResponse::NotFound().body("Not found"),
            Ok(Some(desc)) => HttpResponse::Ok().json(desc),
        },
    }
}

/// GET /api/image/r/:id/:size — redirect to the signed CloudFront URL for the requested size.
async fn get_redirect(
    path: web::Path<(String, String)>,
    state: web::Data<AppState>,
) -> HttpResponse {
    let (id, size) = path.into_inner();
    debug!("Get redirect for image {} size {}", id, size);

    match resolve_image_url(&id, &size, &state).await {
        Err(e) => {
            error!("Error getting image id={}: {}", id, e);
            HttpResponse::InternalServerError().finish()
        }
        Ok(None) => HttpResponse::NotFound().body(format!("Image not found: {}", id)),
        Ok(Some(url)) => HttpResponse::Found()
            .append_header(("Location", url))
            .finish(),
    }
}

/// GET /api/image/s/:id/:size — return JSON `{"url": "..."}` for the requested size.
async fn get_signed_url(
    path: web::Path<(String, String)>,
    state: web::Data<AppState>,
) -> HttpResponse {
    let (id, size) = path.into_inner();
    debug!("Get signed url for image {} size {}", id, size);

    match resolve_image_url(&id, &size, &state).await {
        Err(e) => {
            error!("Error getting image id={}: {}", id, e);
            HttpResponse::InternalServerError().finish()
        }
        Ok(None) => HttpResponse::NotFound().body(format!("Image not found: {}", id)),
        Ok(Some(url)) => HttpResponse::Ok().json(serde_json::json!({ "url": url })),
    }
}

/// Look up one image and resolve its URL at `size`.
/// Returns None if the image record doesn't exist.
async fn resolve_image_url(
    id: &str,
    size: &str,
    state: &AppState,
) -> anyhow::Result<Option<String>> {
    let Some(image) = state.backend.get(id).await? else {
        debug!("Image not found: {}", id);
        return Ok(None);
    };

    match url_for_record(&image, size, state)? {
        Some(url) => Ok(Some(url)),
        None => Err(anyhow::anyhow!("No usable image data for image {}", id)),
    }
}

/// The best available URL for an image record at a requested size, shared by the
/// single and batch lookups so they can never disagree. Falls back through the
/// exact resized size, then `originalS3Path`, then `downloadedS3Path` (each signed),
/// then a non-empty `sourceUrl` as-is. Returns None if the record has none of them;
/// an error only if signing fails.
fn url_for_record(
    image: &ImageRecord,
    size: &str,
    state: &AppState,
) -> anyhow::Result<Option<String>> {
    // 1. Try the exact requested size
    let scaled: Vec<&ScaledImage> = image
        .resized_files
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|x| x.size == size)
        .collect();

    if let Some(sc) = scaled.first() {
        debug!("Resized version found for size {} in {:?}", size, image.id);
        let signed = state.cf.get_signed_url(&sc.s3_path)?;
        return Ok(Some(signed));
    }

    // 2. Fall back to originalS3Path
    if let Some(ref orig) = image.original_s3_path {
        debug!(
            "No resized version for size {} – serving original for {:?}",
            size, image.id
        );
        let signed = state.cf.get_signed_url(orig)?;
        return Ok(Some(signed));
    }

    // 3. Fall back to downloadedS3Path
    if let Some(ref dl) = image.downloaded_s3_path {
        debug!(
            "No processed version for size {} – serving downloaded for {:?}",
            size, image.id
        );
        let signed = state.cf.get_signed_url(dl)?;
        return Ok(Some(signed));
    }

    // 4. Fall back to sourceUrl
    if let Some(ref src) = image.source_url {
        if !src.is_empty() {
            debug!(
                "No downloaded version – serving source URL for {:?}",
                image.id
            );
            return Ok(Some(src.clone()));
        }
    }

    Ok(None)
}

/// The most entries one batch request may ask for.
pub const MAX_BATCH_URLS: usize = 500;

#[derive(Debug, Deserialize)]
struct BatchUrlRequest {
    requests: Vec<BatchUrlEntry>,
}

#[derive(Debug, Deserialize)]
struct BatchUrlEntry {
    id: String,
    size: String,
}

#[derive(Debug, Serialize)]
struct BatchUrlResponse {
    urls: Vec<Option<String>>,
}

/// POST /api/image/s/batch — resolve many image URLs in one request.
///
/// Body `{"requests":[{"id","size"},...]}`; response `{"urls":[...]}` in the same
/// order and length, each entry resolved exactly as `GET /api/image/s/:id/:size`
/// would. An entry is null when its id is not a UUID, does not exist, has no usable
/// path, or fails to sign; one bad entry never fails the batch. All distinct ids are
/// fetched in a single backend call.
async fn get_signed_urls_batch(
    body: web::Json<BatchUrlRequest>,
    state: web::Data<AppState>,
) -> HttpResponse {
    let requests = body.into_inner().requests;
    if requests.len() > MAX_BATCH_URLS {
        return HttpResponse::BadRequest().body(format!(
            "Too many requests in batch: {} (maximum {})",
            requests.len(),
            MAX_BATCH_URLS
        ));
    }
    debug!("Get signed urls for a batch of {}", requests.len());

    let parsed: Vec<Option<Uuid>> = requests.iter().map(|r| r.id.parse().ok()).collect();
    let unique: Vec<Uuid> = parsed
        .iter()
        .flatten()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let records: HashMap<Uuid, ImageRecord> = match state.backend.get_many(&unique).await {
        Ok(found) => found
            .into_iter()
            .filter_map(|r| r.id.map(|id| (id, r)))
            .collect(),
        Err(e) => {
            error!("Error getting {} images for batch: {}", unique.len(), e);
            return HttpResponse::InternalServerError().finish();
        }
    };

    let urls = requests
        .iter()
        .zip(&parsed)
        .map(|(req, uuid)| {
            let image = records.get(uuid.as_ref()?)?;
            match url_for_record(image, &req.size, &state) {
                Ok(url) => url,
                Err(e) => {
                    error!(
                        "Error signing url for image id={} size={}: {}",
                        req.id, req.size, e
                    );
                    None
                }
            }
        })
        .collect();

    HttpResponse::Ok().json(BatchUrlResponse { urls })
}

/// Resolve the variant-selection query parameters, rejecting any key the config does
/// not define. Validating up front means a typo is a 400 rather than a 500 raised
/// halfway through, after the source has already been uploaded to S3.
fn selection_from_query(
    force: Option<&String>,
    defer: Option<&String>,
    default_immediate: bool,
    state: &AppState,
) -> Result<ResizeSelection, String> {
    let selection = ResizeSelection::parse(
        force.map(String::as_str),
        defer.map(String::as_str),
        default_immediate,
    );

    for key in selection.requested_keys() {
        if key != ORIGINAL_KEY && state.config.resize.get_size(key).is_none() {
            return Err(format!("Unknown size key: {}", key));
        }
    }

    Ok(selection)
}

/// POST /api/image/:id/transcode — transcode an existing image. Accepts `?sizes=` and
/// `?defer=` to produce a subset; with neither, every variant is produced as before.
async fn transcode_handler(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
    state: web::Data<AppState>,
) -> HttpResponse {
    let id = path.into_inner();

    // This endpoint has always transcoded regardless of `resize.processing`, so an
    // absent `sizes` means everything.
    let selection = match selection_from_query(query.get("sizes"), query.get("defer"), true, &state)
    {
        Ok(s) => s,
        Err(msg) => {
            error!("Transcode rejected for id={}: {}", id, msg);
            return HttpResponse::BadRequest().body(msg);
        }
    };
    debug!(
        "Transcode requested for id={} selection={:?}",
        id, selection
    );

    match state.backend.get(&id).await {
        Err(e) => {
            error!("Error getting image id={}: {}", id, e);
            HttpResponse::InternalServerError().finish()
        }
        Ok(None) => HttpResponse::NotFound().body(format!("Image not found: {}", id)),
        Ok(Some(img)) => {
            if img.downloaded_s3_path.is_none() {
                return HttpResponse::NotFound().finish();
            }
            match full_transcode(img, &selection, &state).await {
                Ok(result) => HttpResponse::Ok().json(result),
                Err(e) => {
                    error!("Error transcoding image id={}: {}", id, e);
                    failure_response(&e)
                }
            }
        }
    }
}

/// POST /api/image/:category — accept a multipart upload, save to S3, optionally transcode.
async fn upload_image(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
    mut payload: Multipart,
    state: web::Data<AppState>,
) -> HttpResponse {
    let category = path.into_inner();

    let default_immediate = state.config.resize.processing.trim() != "deferred";
    let selection = match selection_from_query(
        query.get("forceImmediateResize"),
        query.get("defer"),
        default_immediate,
        &state,
    ) {
        Ok(s) => s,
        Err(msg) => {
            error!("Upload rejected for category={}: {}", category, msg);
            return HttpResponse::BadRequest().body(msg);
        }
    };

    // Read the first multipart field named "image"
    let mut found_file: Option<(tempfile::NamedTempFile, String, String)> = None;

    while let Some(item) = payload.next().await {
        let mut field = match item {
            Ok(f) => f,
            Err(e) => {
                error!("Multipart error: {}", e);
                return HttpResponse::BadRequest().body("Multipart error");
            }
        };

        // Extract field metadata before we consume the stream
        let field_name = field
            .content_disposition()
            .and_then(|cd| cd.get_name())
            .unwrap_or("")
            .to_string();

        if field_name != "image" {
            continue;
        }

        let original_filename = field
            .content_disposition()
            .and_then(|cd| cd.get_filename())
            .unwrap_or("")
            .to_string();

        let content_type = field
            .content_type()
            .map(|m| m.to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let ext = extension_from_path(&original_filename);

        // Write field bytes to a named temp file
        let tmp = match TempBuilder::new().suffix(&ext).tempfile() {
            Ok(t) => t,
            Err(e) => {
                error!("Failed to create temp file: {}", e);
                return HttpResponse::InternalServerError().finish();
            }
        };

        let max_bytes = state.config.upload.max_bytes;
        let mut received: u64 = 0;
        let mut written = tmp;
        while let Some(chunk) = field.next().await {
            let data = match chunk {
                Ok(d) => d,
                Err(e) => {
                    error!("Error reading multipart chunk: {}", e);
                    return HttpResponse::BadRequest().body("Error reading upload");
                }
            };
            received += data.len() as u64;
            if received > max_bytes {
                // Returning drops the temp file, and nothing has gone to S3 yet.
                error!("Upload rejected for category={category}: over {max_bytes} bytes");
                return HttpResponse::PayloadTooLarge().body(format!(
                    "The image is larger than the {max_bytes} byte limit"
                ));
            }
            if let Err(e) = written.write_all(&data) {
                error!("Error writing temp file: {}", e);
                return HttpResponse::InternalServerError().finish();
            }
        }

        found_file = Some((written, content_type, ext));
        break;
    }

    let Some((tmp_file, content_type, ext)) = found_file else {
        error!("No image file supplied");
        return HttpResponse::BadRequest().body("No image file supplied");
    };

    let tmp_path = tmp_file.path().to_path_buf();

    debug!(
        "Image uploaded: path={:?} mime={} selection={:?}",
        tmp_path, content_type, selection
    );

    match process_image(
        &tmp_path,
        &ext,
        &content_type,
        &category,
        None,
        &selection,
        None,
        &state,
    )
    .await
    {
        Ok(record) => {
            // tmp_file drops here, auto-deleting the temp file
            HttpResponse::Created().json(record)
        }
        Err(e) => {
            error!("Error processing uploaded image: {:#}", e);
            failure_response(&e)
        }
    }
}

/// A refused SVG is a 422 that says why; anything else is ours, and a bare 500.
fn failure_response(e: &anyhow::Error) -> HttpResponse {
    match e.downcast_ref::<SvgRefused>() {
        Some(refused) => HttpResponse::UnprocessableEntity().body(refused.reason()),
        None => HttpResponse::InternalServerError().finish(),
    }
}
