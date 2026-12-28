use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use hyper::HeaderMap;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigV4Error {
    AccessDenied(&'static str),
    Expired,
    InvalidRequest(&'static str),
}

/// Pure-Rust HMAC-SHA256 using `sha2::Sha256` (no extra crate required).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_pad = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        k_pad[..32].copy_from_slice(&hashed);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b'/' if !encode_slash => out.push('/'),
            _ => {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(val) = u8::from_str_radix(
                std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                bytes.push(val);
                i += 3;
                continue;
            }
        } else if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse_query_map(query: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if query.is_empty() {
        return map;
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.entry(k).or_default().push(v);
    }
    map
}

fn build_canonical_query(params: &BTreeMap<String, Vec<String>>, skip_sig: bool) -> String {
    let mut parts = Vec::new();
    for (k, vals) in params {
        if skip_sig && k == "X-Amz-Signature" {
            continue;
        }
        let enc_k = aws_uri_encode(k, true);
        let mut sorted_vals = vals.clone();
        sorted_vals.sort();
        for v in sorted_vals {
            parts.push(format!("{}={}", enc_k, aws_uri_encode(&v, true)));
        }
    }
    parts.join("&")
}

fn parse_amz_date(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|ndt| DateTime::from_naive_utc_and_offset(ndt, Utc))
}

fn derive_signing_key(secret: &str, date_stamp: &str, region: &str, service: &str) -> [u8; 32] {
    let k_secret = format!("AWS4{}", secret);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Verify an incoming S3 request when AK/SK is configured (or if it carries a
/// presigned signature).
pub fn verify_s3_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &HeaderMap,
    configured_ak: Option<&str>,
    configured_sk: Option<&str>,
    configured_region: &str,
    now: DateTime<Utc>,
) -> Result<(), SigV4Error> {
    let params = parse_query_map(query);
    let has_presign = params.contains_key("X-Amz-Algorithm");

    let (Some(ak), Some(sk)) = (configured_ak, configured_sk) else {
        if has_presign {
            return Err(SigV4Error::AccessDenied(
                "Presigned URLs require S3 access keys to be configured",
            ));
        }
        return Ok(());
    };

    if has_presign {
        return verify_presigned(method, path, &params, headers, ak, sk, configured_region, now);
    }

    // Also allow standard SigV4 Authorization header if present; if AK/SK is
    // configured and no auth is provided, deny.
    if let Some(auth_val) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        return verify_auth_header(
            method,
            path,
            &params,
            headers,
            auth_val,
            ak,
            sk,
            configured_region,
            now,
        );
    }

    Err(SigV4Error::AccessDenied("Access Denied"))
}

#[allow(clippy::too_many_arguments)]
fn verify_presigned(
    method: &str,
    path: &str,
    params: &BTreeMap<String, Vec<String>>,
    headers: &HeaderMap,
    expected_ak: &str,
    secret_key: &str,
    expected_region: &str,
    now: DateTime<Utc>,
) -> Result<(), SigV4Error> {
    let get_one = |k: &str| -> Option<&str> {
        params.get(k).and_then(|v| v.first()).map(|s| s.as_str())
    };

    let algo = get_one("X-Amz-Algorithm").ok_or(SigV4Error::InvalidRequest("Missing X-Amz-Algorithm"))?;
    if algo != "AWS4-HMAC-SHA256" {
        return Err(SigV4Error::InvalidRequest("Unsupported X-Amz-Algorithm"));
    }

    let cred = get_one("X-Amz-Credential").ok_or(SigV4Error::InvalidRequest("Missing X-Amz-Credential"))?;
    let cred_parts: Vec<&str> = cred.split('/').collect();
    if cred_parts.len() != 5 || cred_parts[3] != "s3" || cred_parts[4] != "aws4_request" {
        return Err(SigV4Error::InvalidRequest("Malformed X-Amz-Credential"));
    }
    let (ak, date_stamp, region) = (cred_parts[0], cred_parts[1], cred_parts[2]);
    if ak != expected_ak || region != expected_region {
        return Err(SigV4Error::AccessDenied("Invalid AccessKeyId or region"));
    }

    let amz_date_str = get_one("X-Amz-Date").ok_or(SigV4Error::InvalidRequest("Missing X-Amz-Date"))?;
    let amz_date = parse_amz_date(amz_date_str)
        .ok_or(SigV4Error::InvalidRequest("Malformed X-Amz-Date"))?;
    if !amz_date_str.starts_with(date_stamp) {
        return Err(SigV4Error::InvalidRequest("Date mismatch in credential"));
    }

    let expires_secs: i64 = get_one("X-Amz-Expires")
        .ok_or(SigV4Error::InvalidRequest("Missing X-Amz-Expires"))?
        .parse()
        .map_err(|_| SigV4Error::InvalidRequest("Malformed X-Amz-Expires"))?;
    if !(1..=604_800).contains(&expires_secs) {
        return Err(SigV4Error::InvalidRequest("X-Amz-Expires out of range"));
    }

    let age = now.signed_duration_since(amz_date).num_seconds();
    if age > expires_secs || age < -300 {
        return Err(SigV4Error::Expired);
    }

    let signed_headers_str = get_one("X-Amz-SignedHeaders")
        .ok_or(SigV4Error::InvalidRequest("Missing X-Amz-SignedHeaders"))?;
    let provided_sig = get_one("X-Amz-Signature")
        .ok_or(SigV4Error::InvalidRequest("Missing X-Amz-Signature"))?;

    let mut canonical_headers = String::new();
    for h in signed_headers_str.split(';') {
        let h_low = h.trim().to_ascii_lowercase();
        let val = headers
            .get(h_low.as_str())
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim())
            .unwrap_or("");
        canonical_headers.push_str(&format!("{}:{}\n", h_low, val));
    }

    let canonical_uri = aws_uri_encode(path, false);
    let canonical_query = build_canonical_query(params, true);
    let canonical_req = format!(
        "{}\n{}\n{}\n{}\n{}\nUNSIGNED-PAYLOAD",
        method,
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers_str,
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date_str,
        scope,
        sha256_hex(canonical_req.as_bytes()),
    );
    let signing_key = derive_signing_key(secret_key, date_stamp, region, "s3");
    let expected_sig = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    if !constant_time_eq(
        expected_sig.as_bytes(),
        provided_sig.to_ascii_lowercase().as_bytes(),
    ) {
        return Err(SigV4Error::AccessDenied("SignatureDoesNotMatch"));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_auth_header(
    method: &str,
    path: &str,
    params: &BTreeMap<String, Vec<String>>,
    headers: &HeaderMap,
    auth_header: &str,
    expected_ak: &str,
    secret_key: &str,
    expected_region: &str,
    now: DateTime<Utc>,
) -> Result<(), SigV4Error> {
    let rest = auth_header
        .strip_prefix("AWS4-HMAC-SHA256 ")
        .ok_or(SigV4Error::InvalidRequest("Unsupported Authorization scheme"))?;

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;
    for item in rest.split(',') {
        let item = item.trim();
        if let Some(v) = item.strip_prefix("Credential=") {
            credential = Some(v);
        } else if let Some(v) = item.strip_prefix("SignedHeaders=") {
            signed_headers = Some(v);
        } else if let Some(v) = item.strip_prefix("Signature=") {
            signature = Some(v);
        }
    }

    let cred = credential.ok_or(SigV4Error::InvalidRequest("Missing Credential"))?;
    let signed_headers_str = signed_headers.ok_or(SigV4Error::InvalidRequest("Missing SignedHeaders"))?;
    let provided_sig = signature.ok_or(SigV4Error::InvalidRequest("Missing Signature"))?;

    let cred_parts: Vec<&str> = cred.split('/').collect();
    if cred_parts.len() != 5 || cred_parts[3] != "s3" || cred_parts[4] != "aws4_request" {
        return Err(SigV4Error::InvalidRequest("Malformed Credential"));
    }
    let (ak, date_stamp, region) = (cred_parts[0], cred_parts[1], cred_parts[2]);
    if ak != expected_ak || region != expected_region {
        return Err(SigV4Error::AccessDenied("Invalid AccessKeyId or region"));
    }

    let amz_date_str = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or(SigV4Error::InvalidRequest("Missing x-amz-date header"))?;
    let amz_date = parse_amz_date(amz_date_str)
        .ok_or(SigV4Error::InvalidRequest("Malformed x-amz-date header"))?;
    let age = now.signed_duration_since(amz_date).num_seconds().abs();
    if age > 900 {
        return Err(SigV4Error::Expired);
    }

    let payload_hash = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("UNSIGNED-PAYLOAD");

    let mut canonical_headers = String::new();
    for h in signed_headers_str.split(';') {
        let h_low = h.trim().to_ascii_lowercase();
        let val = headers
            .get(h_low.as_str())
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim())
            .unwrap_or("");
        canonical_headers.push_str(&format!("{}:{}\n", h_low, val));
    }

    let canonical_uri = aws_uri_encode(path, false);
    let canonical_query = build_canonical_query(params, false);
    let canonical_req = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method,
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers_str,
        payload_hash,
    );

    let scope = format!("{}/{}/s3/aws4_request", date_stamp, region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date_str,
        scope,
        sha256_hex(canonical_req.as_bytes()),
    );
    let signing_key = derive_signing_key(secret_key, date_stamp, region, "s3");
    let expected_sig = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    if !constant_time_eq(
        expected_sig.as_bytes(),
        provided_sig.to_ascii_lowercase().as_bytes(),
    ) {
        return Err(SigV4Error::AccessDenied("SignatureDoesNotMatch"));
    }

    Ok(())
}

/// Helper to generate a standard AWS SigV4 Presigned URL query string.
pub fn presign_query(
    method: &str,
    path: &str,
    host: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    now: DateTime<Utc>,
    expires_secs: u64,
) -> String {
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{}/{}/s3/aws4_request", date_stamp, region);
    let cred = format!("{}/{}", access_key, scope);

    let mut params = BTreeMap::new();
    params.insert("X-Amz-Algorithm".to_string(), vec!["AWS4-HMAC-SHA256".to_string()]);
    params.insert("X-Amz-Credential".to_string(), vec![cred]);
    params.insert("X-Amz-Date".to_string(), vec![amz_date.clone()]);
    params.insert("X-Amz-Expires".to_string(), vec![expires_secs.to_string()]);
    params.insert("X-Amz-SignedHeaders".to_string(), vec!["host".to_string()]);

    let canonical_uri = aws_uri_encode(path, false);
    let canonical_query = build_canonical_query(&params, true);
    let canonical_headers = format!("host:{}\n", host.trim());
    let canonical_req = format!(
        "{}\n{}\n{}\n{}\nhost\nUNSIGNED-PAYLOAD",
        method, canonical_uri, canonical_query, canonical_headers
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        sha256_hex(canonical_req.as_bytes()),
    );
    let signing_key = derive_signing_key(secret_key, &date_stamp, region, "s3");
    let sig = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    format!("{}&X-Amz-Signature={}", canonical_query, sig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use hyper::header::HOST;

    #[test]
    fn presigned_url_valid_and_tamper_rejected() {
        let now = DateTime::parse_from_rfc3339("2026-12-28T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let query = presign_query(
            "GET",
            "/mybucket/hello.txt",
            "127.0.0.1:8087",
            "test-ak",
            "test-sk",
            "us-east-1",
            now,
            300,
        );

        let mut headers = HeaderMap::new();
        headers.insert(HOST, "127.0.0.1:8087".parse().unwrap());

        assert!(
            verify_s3_request(
                "GET",
                "/mybucket/hello.txt",
                &query,
                &headers,
                Some("test-ak"),
                Some("test-sk"),
                "us-east-1",
                now + ChronoDuration::seconds(60),
            )
            .is_ok()
        );

        // Tampered path must fail
        assert_eq!(
            verify_s3_request(
                "GET",
                "/mybucket/other.txt",
                &query,
                &headers,
                Some("test-ak"),
                Some("test-sk"),
                "us-east-1",
                now,
            ),
            Err(SigV4Error::AccessDenied("SignatureDoesNotMatch"))
        );

        // Expired request must fail
        assert_eq!(
            verify_s3_request(
                "GET",
                "/mybucket/hello.txt",
                &query,
                &headers,
                Some("test-ak"),
                Some("test-sk"),
                "us-east-1",
                now + ChronoDuration::seconds(301),
            ),
            Err(SigV4Error::Expired)
        );
    }

    #[test]
    fn open_mode_allows_unsigned_but_rejects_presign_without_keys() {
        let now = Utc::now();
        let headers = HeaderMap::new();
        assert!(
            verify_s3_request("GET", "/b/k", "", &headers, None, None, "us-east-1", now).is_ok()
        );
        assert!(
            verify_s3_request(
                "GET",
                "/b/k",
                "X-Amz-Algorithm=AWS4-HMAC-SHA256",
                &headers,
                None,
                None,
                "us-east-1",
                now,
            )
            .is_err()
        );
    }
}
