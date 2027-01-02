// Fixtures for image-service.yml: scanned, never compiled.

fn log_urls() {
    // ruleid: signed-url-logged
    debug!("Signed CF URL for {}: url={}", s3_path, signed);
    // ruleid: signed-url-logged
    info!("fetching {dl_url}");
    // ok: signed-url-logged
    debug!("Signed CF URL for {}: expires={}", s3_path, expires_at);
    // ok: signed-url-logged
    debug!("Downloading {} → {:?}", shown, dest);
}

fn scratch() -> Result<TempPath> {
    // ruleid: scratch-file-kept
    let (_, path) = TempBuilder::new().suffix(ext).tempfile()?.keep()?;
    // ok: scratch-file-kept
    let path = TempBuilder::new().suffix(ext).tempfile()?.into_temp_path();
    Ok(path)
}

async fn upload(from: &Path) {
    // ruleid: s3-body-streamed-from-file
    let body = ByteStream::from_path(from).await?;
    // ok: s3-body-streamed-from-file
    let body = ByteStream::from(tokio::fs::read(from).await?);
}

async fn sizes(keys: &[String]) {
    // ruleid: sizes-made-in-parallel
    let scaled = join_all(keys.iter().map(|k| scale_one(k))).await;
    // ok: sizes-made-in-parallel
    for key in keys {
        scaled.push(scale_one(key).await?);
    }
}

fn updated(scaled: Vec<ScaledImage>, resized_files: Vec<ScaledImage>) {
    let record = ImageRecord {
        // ruleid: partial-transcode-replaces-sizes
        resized_files: Some(scaled),
    };
    let record = ImageRecord {
        // ok: partial-transcode-replaces-sizes
        resized_files: Some(resized_files),
    };
}

fn suffix(file_name: &str) {
    // ruleid: temp-suffix-from-client
    let tmp = TempBuilder::new().suffix(file_name).tempfile();
    // ruleid: temp-suffix-from-client
    let ext = file_name.rsplit('.').next();
    // ok: temp-suffix-from-client
    let ext = extension_from_path(file_name);
    // ok: temp-suffix-from-client
    let tmp = TempBuilder::new().suffix(&ext).tempfile();
}
