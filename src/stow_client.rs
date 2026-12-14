use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::Serialize;

use crate::api::encode_multipart_related;

static STOW_BOUNDARY_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StowDestinationTarget {
    pub original: String,
    pub http_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StowPushResult {
    pub target_url: String,
    pub status_code: u16,
    pub instances_sent: usize,
    pub response_body: Option<serde_json::Value>,
}

/// Returns `true` when `raw` uses an HTTP/HTTPS or STOW-RS URI scheme (`stow://`, `stows://`, `http://`, `https://`).
pub fn is_stow_destination_uri(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.starts_with("stow://")
        || lower.starts_with("stows://")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
}

/// Parses and normalizes a STOW-RS destination URI (`stow://` -> `http://`, `stows://` -> `https://`).
pub fn parse_stow_destination_uri(raw: &str) -> Result<StowDestinationTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!(
            "invalid STOW-RS destination URI {raw:?}: expected stow://, stows://, http://, or https://"
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let normalized = if lower.starts_with("stow://") {
        format!("http://{}", &trimmed["stow://".len()..])
    } else if lower.starts_with("stows://") {
        format!("https://{}", &trimmed["stows://".len()..])
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        trimmed.to_string()
    } else {
        return Err(format!(
            "invalid STOW-RS destination URI {raw:?}: unsupported scheme"
        ));
    };

    let parsed = reqwest::Url::parse(&normalized)
        .map_err(|e| format!("invalid STOW-RS destination URL {raw:?}: {e}"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("invalid STOW-RS destination URL {raw:?}: missing host"));
    }

    Ok(StowDestinationTarget {
        original: trimmed.to_string(),
        http_url: parsed.to_string(),
    })
}

/// Pushes DICOM Part-10 instances to a DICOMweb STOW-RS endpoint using `multipart/related; type="application/dicom"`.
pub async fn send_stow_rs_part10_batch(
    target_url: &str,
    part10_files: &[&[u8]],
    bearer_token: Option<&str>,
    timeout: Duration,
) -> Result<StowPushResult, String> {
    if part10_files.is_empty() {
        return Err("no DICOM Part-10 instances provided for STOW-RS push".to_string());
    }

    let target = parse_stow_destination_uri(target_url)?;
    let seq = STOW_BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boundary = format!("tomo-stow-boundary-{nanos:x}-{seq}");

    let parts: Vec<(&str, &[u8])> = part10_files
        .iter()
        .map(|&bytes| ("application/dicom", bytes))
        .collect();
    let body = encode_multipart_related(&boundary, &parts);

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| format!("failed creating HTTP client for STOW-RS push: {e}"))?;

    let mut req = client
        .post(&target.http_url)
        .header(
            CONTENT_TYPE,
            format!("multipart/related; type=\"application/dicom\"; boundary={boundary}"),
        )
        .header(ACCEPT, "application/dicom+json, application/json")
        .body(body);

    if let Some(tok) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("STOW-RS request to {} failed: {e}", target.http_url))?;
    let status = resp.status();
    let resp_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("failed reading STOW-RS response from {}: {e}", target.http_url))?;

    let response_body = if resp_bytes.is_empty() {
        None
    } else {
        serde_json::from_slice::<serde_json::Value>(&resp_bytes).ok()
    };

    if !status.is_success() {
        let snippet = String::from_utf8_lossy(&resp_bytes);
        return Err(format!(
            "STOW-RS endpoint {} returned HTTP {}: {}",
            target.http_url,
            status.as_u16(),
            snippet.chars().take(512).collect::<String>()
        ));
    }

    Ok(StowPushResult {
        target_url: target.http_url,
        status_code: status.as_u16(),
        instances_sent: part10_files.len(),
        response_body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::split_multipart_related;

    #[test]
    fn stow_uri_detection_and_normalization() {
        assert!(is_stow_destination_uri("stow://pacs.local:8090/dicomweb/studies"));
        assert!(is_stow_destination_uri("stows://pacs.example.org/dicomweb/studies"));
        assert!(is_stow_destination_uri("https://pacs.example.org/studies"));
        assert!(!is_stow_destination_uri("pacs.example.org:11112"));
        assert!(!is_stow_destination_uri("tls://pacs.example.org:2762"));

        let parsed = parse_stow_destination_uri("stow://127.0.0.1:8090/dicomweb/studies")
            .expect("valid stow uri");
        assert_eq!(parsed.http_url, "http://127.0.0.1:8090/dicomweb/studies");

        let parsed_tls =
            parse_stow_destination_uri("stows://vna.example.org/rs/studies").expect("valid stows");
        assert_eq!(parsed_tls.http_url, "https://vna.example.org/rs/studies");

        assert!(parse_stow_destination_uri("stow://").is_err());
        assert!(parse_stow_destination_uri("ftp://example.org/a").is_err());
    }

    #[test]
    fn multipart_related_round_trip_preserves_dicom_payloads() {
        let p1 = b"DICOM_PART10_ONE";
        let p2 = b"DICOM_PART10_TWO";
        let boundary = "tomo-test-boundary";
        let encoded = encode_multipart_related(
            boundary,
            &[("application/dicom", p1), ("application/dicom", p2)],
        );
        let decoded = split_multipart_related(&encoded, boundary);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].as_ref(), p1);
        assert_eq!(decoded[1].as_ref(), p2);
    }
}
