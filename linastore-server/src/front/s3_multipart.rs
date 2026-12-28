use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::conveyer::AdmissionError;
use crate::dtos::{Behavior, OrderRequest, Status};
use crate::state::AppState;

const S3_XML_NAMESPACE: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const PART_IO_CHUNK: usize = 64 * 1024;
const BODY_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

type S3Body = BoxBody<Bytes, std::io::Error>;

#[derive(Serialize, Deserialize)]
struct UploadMeta {
    bucket: String,
    key: String,
    created_at: i64,
}

#[derive(Debug)]
struct CompletedPart {
    part_number: u32,
    etag: String,
}

fn boxed_full(body: Bytes) -> S3Body {
    Full::new(body).map_err(|never| match never {}).boxed()
}

fn xml_response(status: StatusCode, body: String) -> Response<S3Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/xml")
        .body(boxed_full(Bytes::from(body)))
        .unwrap()
}

fn error_xml(code: &str, message: &str, resource: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>{}</Code><Message>{}</Message><Resource>{}</Resource></Error>"#,
        escape_xml(code),
        escape_xml(message),
        escape_xml(resource)
    )
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

fn valid_upload_id(upload_id: &str) -> bool {
    !upload_id.is_empty()
        && upload_id.len() <= 128
        && upload_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn upload_dir(state: &AppState, upload_id: &str) -> PathBuf {
    state.multipart_root.join(upload_id)
}

fn part_path(dir: &Path, part_number: u32) -> PathBuf {
    dir.join(format!("part_{:05}", part_number))
}

async fn load_and_verify_meta(
    dir: &Path,
    bucket: &str,
    key: &str,
) -> std::result::Result<(), Response<S3Body>> {
    let meta_path = dir.join("meta.json");
    let raw = match fs::read(&meta_path).await {
        Ok(b) => b,
        Err(_) => {
            return Err(xml_response(
                StatusCode::NOT_FOUND,
                error_xml("NoSuchUpload", "The specified upload does not exist.", key),
            ));
        }
    };
    let meta: UploadMeta = match serde_json::from_slice(&raw) {
        Ok(m) => m,
        Err(_) => {
            return Err(xml_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_xml("InternalError", "Corrupt multipart upload metadata.", key),
            ));
        }
    };
    if meta.bucket != bucket || meta.key != key {
        return Err(xml_response(
            StatusCode::NOT_FOUND,
            error_xml("NoSuchUpload", "The specified upload does not exist.", key),
        ));
    }
    Ok(())
}

/// `POST /{bucket}/{key}?uploads`
pub async fn initiate_multipart(
    state: &Arc<AppState>,
    bucket: &str,
    key: &str,
) -> Response<S3Body> {
    let upload_id = Uuid::new_v4().simple().to_string();
    let dir = upload_dir(state, &upload_id);
    if let Err(e) = fs::create_dir_all(&dir).await {
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", &format!("Failed to create upload dir: {}", e), key),
        );
    }

    let meta = UploadMeta {
        bucket: bucket.to_string(),
        key: key.to_string(),
        created_at: chrono::Utc::now().timestamp(),
    };
    let Ok(bytes) = serde_json::to_vec(&meta) else {
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", "Failed to serialize upload metadata", key),
        );
    };
    if let Err(e) = fs::write(dir.join("meta.json"), bytes).await {
        let _ = fs::remove_dir_all(&dir).await;
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", &format!("Failed to persist upload metadata: {}", e), key),
        );
    }

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><InitiateMultipartUploadResult xmlns="{}"><Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId></InitiateMultipartUploadResult>"#,
        S3_XML_NAMESPACE,
        escape_xml(bucket),
        escape_xml(key),
        escape_xml(&upload_id),
    );
    xml_response(StatusCode::OK, xml)
}

/// `PUT /{bucket}/{key}?partNumber=N&uploadId=ID`
pub async fn upload_part(
    state: &Arc<AppState>,
    bucket: &str,
    key: &str,
    upload_id: &str,
    part_number: u32,
    mut body: hyper::body::Incoming,
) -> Response<S3Body> {
    if !valid_upload_id(upload_id) || !(1..=10_000).contains(&part_number) {
        return xml_response(
            StatusCode::BAD_REQUEST,
            error_xml("InvalidArgument", "Invalid uploadId or partNumber", key),
        );
    }

    let dir = upload_dir(state, upload_id);
    if let Err(resp) = load_and_verify_meta(&dir, bucket, key).await {
        return resp;
    }

    let final_path = part_path(&dir, part_number);
    let tmp_path = dir.join(format!("part_{:05}.{}.tmp", part_number, Uuid::new_v4().simple()));
    let mut file = match fs::File::create(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            return xml_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_xml("InternalError", &format!("Failed to create part file: {}", e), key),
            );
        }
    };

    let mut hasher = Sha256::new();
    let mut stream_err = false;
    loop {
        match tokio::time::timeout(BODY_CHUNK_TIMEOUT, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    hasher.update(&data);
                    if file.write_all(&data).await.is_err() {
                        stream_err = true;
                        break;
                    }
                }
            }
            Ok(Some(Err(_))) | Err(_) => {
                stream_err = true;
                break;
            }
            Ok(None) => break,
        }
    }

    if stream_err || file.sync_all().await.is_err() {
        drop(file);
        let _ = fs::remove_file(&tmp_path).await;
        return xml_response(
            StatusCode::BAD_REQUEST,
            error_xml("IncompleteBody", "The request body was aborted before completion.", key),
        );
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, &final_path).await {
        let _ = fs::remove_file(&tmp_path).await;
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", &format!("Failed to commit part: {}", e), key),
        );
    }

    let digest = hex::encode(hasher.finalize());
    let etag = &digest[..32];
    let _ = fs::write(dir.join(format!("part_{:05}.etag", part_number)), etag.as_bytes()).await;

    Response::builder()
        .status(StatusCode::OK)
        .header("ETag", format!("\"{}\"", etag))
        .body(boxed_full(Bytes::new()))
        .unwrap()
}

/// `POST /{bucket}/{key}?uploadId=ID`
pub async fn complete_multipart(
    state: &Arc<AppState>,
    bucket: &str,
    key: &str,
    upload_id: &str,
    body: hyper::body::Incoming,
) -> Response<S3Body> {
    if !valid_upload_id(upload_id) {
        return xml_response(
            StatusCode::BAD_REQUEST,
            error_xml("InvalidArgument", "Invalid uploadId", key),
        );
    }

    let dir = upload_dir(state, upload_id);
    if let Err(resp) = load_and_verify_meta(&dir, bucket, key).await {
        return resp;
    }

    let body_bytes = match tokio::time::timeout(BODY_CHUNK_TIMEOUT, body.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        _ => {
            return xml_response(
                StatusCode::BAD_REQUEST,
                error_xml("MalformedXML", "Failed to read CompleteMultipartUpload XML body", key),
            );
        }
    };
    let xml_str = String::from_utf8_lossy(&body_bytes);
    let parts = match parse_complete_parts(&xml_str) {
        Ok(p) if !p.is_empty() => p,
        _ => {
            return xml_response(
                StatusCode::BAD_REQUEST,
                error_xml("MalformedXML", "The XML you provided was not well-formed or had no parts.", key),
            );
        }
    };

    // Validate part ordering and compute total byte size.
    let mut prev_part = 0u32;
    let mut total_size = 0u64;
    let mut part_files = Vec::with_capacity(parts.len());
    let mut combined_etag_hasher = Sha256::new();
    for part in &parts {
        if part.part_number <= prev_part || part.part_number > 10_000 {
            return xml_response(
                StatusCode::BAD_REQUEST,
                error_xml("InvalidPartOrder", "The list of parts was not in ascending order.", key),
            );
        }
        prev_part = part.part_number;
        let path = part_path(&dir, part.part_number);
        let meta = match fs::metadata(&path).await {
            Ok(m) => m,
            Err(_) => {
                return xml_response(
                    StatusCode::BAD_REQUEST,
                    error_xml("InvalidPart", "One or more of the specified parts could not be found.", key),
                );
            }
        };
        if let Ok(stored_etag) = fs::read_to_string(dir.join(format!("part_{:05}.etag", part.part_number))).await {
            let req_etag = part.etag.trim_matches('"');
            if !req_etag.is_empty() && req_etag != stored_etag.trim() {
                return xml_response(
                    StatusCode::BAD_REQUEST,
                    error_xml("InvalidPart", "Part ETag mismatch.", key),
                );
            }
            combined_etag_hasher.update(stored_etag.trim().as_bytes());
        }
        total_size += meta.len();
        part_files.push(path);
    }

    let suggested = Uuid::new_v4().to_string();
    let internal_name = state
        .mapper
        .register(bucket, key, &suggested)
        .await
        .unwrap_or(suggested);

    let _permit = match state.queue.acquire_permit().await {
        Ok(permit) => permit,
        Err(AdmissionError::TimedOut) => {
            return xml_response(
                StatusCode::SERVICE_UNAVAILABLE,
                error_xml("SlowDown", "Please reduce your request rate.", key),
            );
        }
        Err(_) => {
            return xml_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_xml("InternalError", "Failed to acquire processing slot.", key),
            );
        }
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    let (data_tx, order) = OrderRequest::create(
        Behavior::PutFile,
        0,
        Bytes::from(internal_name),
        total_size,
        false,
        reply_tx,
    );

    if state.queue.produce_order(order).await.is_err() {
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", "Failed to enqueue merge job.", key),
        );
    }

    // Stream all parts sequentially into StoreManager::put_stream (auto dedup + compression).
    let mut stream_ok = true;
    'parts: for path in part_files {
        let mut f = match fs::File::open(&path).await {
            Ok(f) => f,
            Err(_) => {
                stream_ok = false;
                break;
            }
        };
        let mut buf = vec![0u8; PART_IO_CHUNK];
        loop {
            match f.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if data_tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                        stream_ok = false;
                        break 'parts;
                    }
                }
                Err(_) => {
                    stream_ok = false;
                    break 'parts;
                }
            }
        }
    }
    drop(data_tx);

    if !stream_ok {
        return xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", "Failed to stream multipart parts.", key),
        );
    }

    match tokio::time::timeout(Duration::from_secs(60), reply_rx).await {
        Ok(Ok(res)) if res.status == Status::Success => {
            let _ = fs::remove_dir_all(&dir).await;
            let final_etag = format!("{}-{}", &hex::encode(combined_etag_hasher.finalize())[..32], parts.len());
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><CompleteMultipartUploadResult xmlns="{}"><Location>/{}/{}</Location><Bucket>{}</Bucket><Key>{}</Key><ETag>"{}"</ETag></CompleteMultipartUploadResult>"#,
                S3_XML_NAMESPACE,
                escape_xml(bucket),
                escape_xml(key),
                escape_xml(bucket),
                escape_xml(key),
                final_etag,
            );
            xml_response(StatusCode::OK, xml)
        }
        _ => xml_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_xml("InternalError", "Failed to complete multipart upload.", key),
        ),
    }
}

/// `DELETE /{bucket}/{key}?uploadId=ID`
pub async fn abort_multipart(
    state: &Arc<AppState>,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> Response<S3Body> {
    if !valid_upload_id(upload_id) {
        return xml_response(
            StatusCode::BAD_REQUEST,
            error_xml("InvalidArgument", "Invalid uploadId", key),
        );
    }
    let dir = upload_dir(state, upload_id);
    if let Err(resp) = load_and_verify_meta(&dir, bucket, key).await {
        return resp;
    }
    let _ = fs::remove_dir_all(&dir).await;
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(boxed_full(Bytes::new()))
        .unwrap()
}

/// `GET /{bucket}/{key}?uploadId=ID`
pub async fn list_parts(
    state: &Arc<AppState>,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> Response<S3Body> {
    if !valid_upload_id(upload_id) {
        return xml_response(
            StatusCode::BAD_REQUEST,
            error_xml("InvalidArgument", "Invalid uploadId", key),
        );
    }
    let dir = upload_dir(state, upload_id);
    if let Err(resp) = load_and_verify_meta(&dir, bucket, key).await {
        return resp;
    }

    let mut entries = match fs::read_dir(&dir).await {
        Ok(rd) => rd,
        Err(_) => {
            return xml_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_xml("InternalError", "Failed to list parts.", key),
            );
        }
    };

    let mut listed: Vec<(u32, u64, String)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(num_str) = name.strip_prefix("part_") {
            if num_str.len() == 5 && num_str.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(num) = num_str.parse::<u32>() {
                    let size = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
                    let etag = fs::read_to_string(dir.join(format!("part_{:05}.etag", num)))
                        .await
                        .unwrap_or_default();
                    listed.push((num, size, etag.trim().to_string()));
                }
            }
        }
    }
    listed.sort_by_key(|(num, _, _)| *num);

    let mut parts_xml = String::new();
    for (num, size, etag) in &listed {
        parts_xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>\"{}\"</ETag><Size>{}</Size></Part>",
            num, etag, size
        ));
    }
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><ListPartsResult xmlns="{}"><Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>{}</ListPartsResult>"#,
        S3_XML_NAMESPACE,
        escape_xml(bucket),
        escape_xml(key),
        escape_xml(upload_id),
        parts_xml,
    );
    xml_response(StatusCode::OK, xml)
}

fn parse_complete_parts(xml: &str) -> Result<Vec<CompletedPart>, ()> {
    let mut parts = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Part>") {
        let after_start = &rest[start + 6..];
        let Some(end) = after_start.find("</Part>") else {
            return Err(());
        };
        let block = &after_start[..end];
        let num_str = extract_tag(block, "PartNumber").ok_or(())?;
        let part_number = num_str.trim().parse::<u32>().map_err(|_| ())?;
        let etag = extract_tag(block, "ETag").unwrap_or("").trim().to_string();
        parts.push(CompletedPart { part_number, etag });
        rest = &after_start[end + 7..];
    }
    Ok(parts)
}

fn extract_tag<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let s = block.find(&open)? + open.len();
    let e = block[s..].find(&close)?;
    Some(&block[s..s + e])
}
