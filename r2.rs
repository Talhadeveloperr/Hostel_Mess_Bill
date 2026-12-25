//! Uploads generated bills to a Cloudflare R2 bucket (S3-compatible API).
//!
//! Requests are signed with AWS Signature V4 directly (no AWS SDK needed).
//!
//! One new bill version = exactly one request to R2 (a PutObject). The version
//! number is decided by the caller (from the SQLite database), not by asking the
//! bucket, and the URL handed back is computed locally (public URL, or a
//! presigned link), so nothing else is sent to Cloudflare.
//!
//! The upload carries `If-None-Match: *`, so R2 refuses to overwrite an existing
//! version. That can only happen if the database was lost; the upload then simply
//! moves on to the next free version.
//!
//! Layout in the bucket: `messbill/<MONTH>/<ROLL>v<N>.pdf`,
//! e.g. `messbill/NOV_26/23021519-005v1.pdf`.

use std::env;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::messbill::utc_now_parts;

/// Top-level folder of every bill in the bucket.
const KEY_FOLDER: &str = "messbill";

/// Presigned download links are valid for 7 days, the maximum S3/R2 allows.
const PRESIGN_SECONDS: u64 = 7 * 24 * 3600;

pub struct R2 {
    access_key: String,
    secret_key: String,
    bucket: String,
    region: String,
    /// e.g. `https://<account>.r2.cloudflarestorage.com` (no trailing slash)
    endpoint: String,
    /// `host[:port]` part of `endpoint`, used in the Host header and the signature
    host: String,
    /// Optional public base URL of the bucket (custom domain or r2.dev).
    public_url: Option<String>,
    client: reqwest::Client,
}

pub struct Uploaded {
    pub key: String,
    pub version: u32,
    pub url: String,
    /// `Some` when `url` is a presigned link that expires, `None` for a public URL.
    pub url_expires_in: Option<u64>,
    /// How many requests were sent to R2 for this document (1 normally).
    pub requests: u32,
}

impl R2 {
    /// Reads the R2 settings from the environment.
    ///
    /// Returns `Ok(None)` when none of the required variables are set (uploads
    /// disabled) and `Err` when the configuration is incomplete.
    pub fn from_env() -> Result<Option<R2>, String> {
        let var = |k: &str| env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (account, access, secret, bucket) = (
            var("R2_ACCOUNT_ID"),
            var("R2_ACCESS_KEY_ID"),
            var("R2_SECRET_ACCESS_KEY"),
            var("R2_REPORTS_BUCKET"),
        );
        if account.is_none() && access.is_none() && secret.is_none() {
            return Ok(None);
        }
        let missing: Vec<&str> = [
            ("R2_ACCOUNT_ID", &account),
            ("R2_ACCESS_KEY_ID", &access),
            ("R2_SECRET_ACCESS_KEY", &secret),
            ("R2_REPORTS_BUCKET", &bucket),
        ]
        .iter()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| *k)
        .collect();
        if !missing.is_empty() {
            return Err(format!("R2 is partly configured, missing: {}", missing.join(", ")));
        }

        // R2_ENDPOINT only exists so the code can be tested against another S3 server.
        let endpoint = var("R2_ENDPOINT")
            .unwrap_or_else(|| format!("https://{}.r2.cloudflarestorage.com", account.as_deref().unwrap()))
            .trim_end_matches('/')
            .to_string();
        let host = endpoint
            .split_once("://")
            .map_or(endpoint.as_str(), |(_, rest)| rest)
            .to_string();

        Ok(Some(R2 {
            access_key: access.unwrap(),
            secret_key: secret.unwrap(),
            bucket: bucket.unwrap(),
            region: var("R2_REGION").unwrap_or_else(|| "auto".to_string()),
            endpoint,
            host,
            public_url: var("R2_PUBLIC_URL").map(|u| u.trim_end_matches('/').to_string()),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|e| format!("cannot create HTTP client: {e}"))?,
        }))
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Uploads `pdf` as `first_version` of this student's bill for the month, or the
    /// next free version if that one already exists in the bucket.
    pub async fn upload_version(
        &self,
        month: &str,
        roll_no: &str,
        first_version: u32,
        pdf: Vec<u8>,
    ) -> Result<Uploaded, String> {
        let student = format!("{KEY_FOLDER}/{}/{}", safe_segment(month), safe_segment(roll_no));

        let mut version = first_version;
        let mut requests = 0;
        let key = loop {
            let key = format!("{student}v{version}.pdf");
            requests += 1;
            match self.put_new(&key, pdf.clone()).await? {
                PutResult::Created => break key,
                PutResult::AlreadyExists => version += 1,
            }
        };

        let (url, url_expires_in) = self.url_for(&key);
        Ok(Uploaded { key, version, url, url_expires_in, requests })
    }

    /// Link to an uploaded document, computed locally (no request to R2): the public
    /// URL if `R2_PUBLIC_URL` is set, otherwise a presigned link and its lifetime in seconds.
    pub fn url_for(&self, key: &str) -> (String, Option<u64>) {
        match &self.public_url {
            Some(base) => (format!("{base}/{}", uri_encode(key, false)), None),
            None => (self.presigned_get(key), Some(PRESIGN_SECONDS)),
        }
    }

    /// PutObject that never replaces an existing object.
    async fn put_new(&self, key: &str, data: Vec<u8>) -> Result<PutResult, String> {
        let (status, body) = self
            .request("PUT", key, data, &[("content-type", "application/pdf"), ("if-none-match", "*")])
            .await?;
        match status {
            s if s.is_success() => Ok(PutResult::Created),
            reqwest::StatusCode::PRECONDITION_FAILED => Ok(PutResult::AlreadyExists),
            s => {
                let snippet: String = body.chars().take(300).collect();
                Err(format!("R2 answered {s}: {snippet}"))
            }
        }
    }

    /// Sends one signed request and returns the status and body.
    async fn request(
        &self,
        method: &str,
        key: &str,
        body: Vec<u8>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(reqwest::StatusCode, String), String> {
        let path = self.path(key);
        let payload_hash = hex(&Sha256::digest(&body));
        let (amz_date, date) = timestamps();

        let mut headers: Vec<(&str, String)> = vec![
            ("host", self.host.clone()),
            ("x-amz-content-sha256", payload_hash.clone()),
            ("x-amz-date", amz_date.clone()),
        ];
        headers.extend(extra_headers.iter().map(|(k, v)| (*k, v.to_string())));
        let authorization = self.authorization(method, &path, &[], &headers, &payload_hash, &amz_date, &date);

        let url = format!("{}{}", self.endpoint, path);
        let mut req = self.client.request(method.parse().unwrap(), &url).header("authorization", authorization);
        for (name, value) in &headers {
            if *name != "host" {
                req = req.header(*name, value);
            }
        }
        let resp = req
            .body(body)
            .send()
            .await
            .map_err(|e| format!("R2 request failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, text))
    }

    /// `/bucket` or `/bucket/key` (path-style addressing), URI-encoded.
    fn path(&self, key: &str) -> String {
        if key.is_empty() {
            format!("/{}", uri_encode(&self.bucket, false))
        } else {
            format!("/{}/{}", uri_encode(&self.bucket, false), uri_encode(key, false))
        }
    }

    /// Value of the `Authorization` header for a request with the given headers.
    #[allow(clippy::too_many_arguments)]
    fn authorization(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        headers: &[(&str, String)],
        payload_hash: &str,
        amz_date: &str,
        date: &str,
    ) -> String {
        let mut sorted: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.trim())).collect();
        sorted.sort();
        let canonical_headers: String = sorted.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed_headers = sorted.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(";");

        let canonical_request = format!(
            "{method}\n{path}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            canonical_query(query)
        );
        let signature = self.signature(&canonical_request, amz_date, date);
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{date}/{}/s3/aws4_request, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key, self.region
        )
    }

    /// Presigned GET link for `key`, valid for `PRESIGN_SECONDS`.
    fn presigned_get(&self, key: &str) -> String {
        let (amz_date, date) = timestamps();
        self.presigned_get_at(key, &amz_date, &date, PRESIGN_SECONDS)
    }

    fn presigned_get_at(&self, key: &str, amz_date: &str, date: &str, expires: u64) -> String {
        let path = self.path(key);
        let query = vec![
            ("X-Amz-Algorithm".to_string(), "AWS4-HMAC-SHA256".to_string()),
            ("X-Amz-Credential".to_string(), format!("{}/{date}/{}/s3/aws4_request", self.access_key, self.region)),
            ("X-Amz-Date".to_string(), amz_date.to_string()),
            ("X-Amz-Expires".to_string(), expires.to_string()),
            ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
        ];
        let canonical_request = format!(
            "GET\n{path}\n{}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            canonical_query(&query),
            self.host
        );
        let signature = self.signature(&canonical_request, amz_date, date);
        format!(
            "{}{path}{}&X-Amz-Signature={signature}",
            self.endpoint,
            query_string(&query)
        )
    }

    fn signature(&self, canonical_request: &str, amz_date: &str, date: &str) -> String {
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex(&Sha256::digest(canonical_request.as_bytes()))
        );
        let k_date = hmac(format!("AWS4{}", self.secret_key).as_bytes(), date.as_bytes());
        let k_region = hmac(&k_date, self.region.as_bytes());
        let k_service = hmac(&k_region, b"s3");
        let k_signing = hmac(&k_service, b"aws4_request");
        hex(&hmac(&k_signing, string_to_sign.as_bytes()))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Keeps `[A-Za-z0-9_-]`, replaces everything else (so values from the request
/// can never add folders or odd characters to the object key).
pub fn safe_segment(s: &str) -> String {
    let cleaned: String = s
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// (`20260226T041300Z`, `20260226`)
fn timestamps() -> (String, String) {
    let (y, mo, d, h, mi, s) = utc_now_parts();
    (format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z"), format!("{y:04}{mo:02}{d:02}"))
}

/// RFC 3986 percent-encoding as AWS requires it; `/` is kept when `encode_slash` is false.
fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Query parameters encoded and sorted by name, as the canonical request needs.
fn canonical_query(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> =
        query.iter().map(|(k, v)| (uri_encode(k, true), uri_encode(v, true))).collect();
    pairs.sort();
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// `?a=b&c=d` (or empty) for appending to a URL.
fn query_string(query: &[(String, String)]) -> String {
    if query.is_empty() {
        String::new()
    } else {
        format!("?{}", canonical_query(query))
    }
}

enum PutResult {
    Created,
    AlreadyExists,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Credentials and example from the AWS docs, "Authenticating Requests: Using Query
    /// Parameters (AWS Signature Version 4)": GET /test.txt on examplebucket.
    fn aws_docs_client() -> R2 {
        R2 {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            bucket: "examplebucket".into(),
            region: "us-east-1".into(),
            endpoint: "https://examplebucket.s3.amazonaws.com".into(),
            host: "examplebucket.s3.amazonaws.com".into(),
            public_url: None,
            client: reqwest::Client::new(),
        }
    }

    #[test]
    fn signature_matches_the_aws_documentation_example() {
        // Same canonical request as in the docs (virtual-hosted style, path "/test.txt").
        let c = aws_docs_client();
        let canonical = "GET\n/test.txt\nX-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\nhost:examplebucket.s3.amazonaws.com\n\nhost\nUNSIGNED-PAYLOAD";
        assert_eq!(
            c.signature(canonical, "20130524T000000Z", "20130524"),
            "aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn encoding() {
        assert_eq!(uri_encode("messbill/NOV_26/23021519-005v1.pdf", false), "messbill/NOV_26/23021519-005v1.pdf");
        assert_eq!(uri_encode("a b/c", true), "a%20b%2Fc");
    }

    #[test]
    fn object_keys_cannot_escape_the_month_folder() {
        assert_eq!(safe_segment("../../etc"), "______etc");
        assert_eq!(safe_segment("NOV_26"), "NOV_26");
        assert_eq!(safe_segment("23021519-005"), "23021519-005");
        assert_eq!(safe_segment("  "), "_");
    }
}
