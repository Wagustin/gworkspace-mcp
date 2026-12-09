use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Method;
use serde_json::Value;

use crate::auth::Auth;
use crate::error::{Error, Result};

const MAX_RETRY_ATTEMPTS: usize = 3;
const JSON_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    Gmail,
    GmailUpload,
    Calendar,
    Drive,
    Docs,
    Sheets,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub oauth_token: String,
    pub gmail: String,
    pub gmail_upload: String,
    pub calendar: String,
    pub drive: String,
    pub docs: String,
    pub sheets: String,
}

impl Endpoints {
    pub fn google() -> Self {
        Self {
            oauth_token: "https://oauth2.googleapis.com/token".to_string(),
            gmail: "https://gmail.googleapis.com/gmail/v1".to_string(),
            gmail_upload: "https://gmail.googleapis.com/upload/gmail/v1".to_string(),
            calendar: "https://www.googleapis.com/calendar/v3".to_string(),
            drive: "https://www.googleapis.com/drive/v3".to_string(),
            docs: "https://docs.googleapis.com/v1".to_string(),
            sheets: "https://sheets.googleapis.com/v4".to_string(),
        }
    }

    pub fn mock(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            oauth_token: format!("{base}/oauth/token"),
            gmail: format!("{base}/gmail/v1"),
            gmail_upload: format!("{base}/upload/gmail/v1"),
            calendar: format!("{base}/calendar/v3"),
            drive: format!("{base}/drive/v3"),
            docs: format!("{base}/docs/v1"),
            sheets: format!("{base}/sheets/v4"),
        }
    }

    pub fn from_env() -> Self {
        #[cfg(feature = "mock-endpoints")]
        if let Ok(base) = std::env::var("GWMCP_API_BASE") {
            let trimmed = base.trim();
            if !trimmed.is_empty() {
                return Self::mock(trimmed);
            }
        }
        Self::google()
    }

    pub fn base_for(&self, api: Api) -> &str {
        match api {
            Api::Gmail => &self.gmail,
            Api::GmailUpload => &self.gmail_upload,
            Api::Calendar => &self.calendar,
            Api::Drive => &self.drive,
            Api::Docs => &self.docs,
            Api::Sheets => &self.sheets,
        }
    }

    pub fn url(&self, api: Api, path: &str) -> String {
        let base = self.base_for(api).trim_end_matches('/');
        let path = path.trim_start_matches('/');
        format!("{base}/{path}")
    }
}

#[derive(Debug, Clone)]
pub struct GoogleClient {
    http: reqwest::Client,
    auth: Arc<Auth>,
    endpoints: Endpoints,
    upload_timeout: Duration,
}

impl GoogleClient {
    pub fn new(auth: Arc<Auth>, endpoints: Endpoints) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            auth,
            endpoints,
            upload_timeout: UPLOAD_REQUEST_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_upload_timeout(mut self, timeout: Duration) -> Self {
        self.upload_timeout = timeout;
        self
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn execute_request(
        &self,
        method: Method,
        api: Api,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        request_timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let url = self.endpoints.url(api, path);
        let mut token = self
            .auth
            .access_token_at(&self.endpoints.oauth_token)
            .await?;
        let max_attempts = if is_retryable_method(&method) {
            MAX_RETRY_ATTEMPTS
        } else {
            1
        };

        let mut attempt = 0usize;
        let mut auth_refreshed = false;
        loop {
            let mut req = self.http.request(method.clone(), &url).bearer_auth(&token);
            if let Some(timeout) = request_timeout {
                req = req.timeout(timeout);
            }
            if !query.is_empty() {
                req = req.query(query);
            }
            if let Some(json_body) = body {
                req = req.json(json_body);
            }

            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return Ok(resp);
                    }
                    let err_body = resp.text().await.unwrap_or_default();
                    if status == reqwest::StatusCode::UNAUTHORIZED
                        && !auth_refreshed
                        && self.auth.invalidate_access_token(&token).await
                    {
                        auth_refreshed = true;
                        token = self
                            .auth
                            .access_token_at(&self.endpoints.oauth_token)
                            .await?;
                        continue;
                    }
                    if is_retryable_status(status) && attempt + 1 < max_attempts {
                        tokio::time::sleep(backoff_duration(attempt)).await;
                        attempt += 1;
                        continue;
                    }
                    let message = extract_api_error_message(status, &err_body);
                    return Err(Error::Api {
                        status: status.as_u16(),
                        message,
                    });
                }
                Err(err) => {
                    if is_retryable_reqwest_error(&err) && attempt + 1 < max_attempts {
                        tokio::time::sleep(backoff_duration(attempt)).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(Error::Io(std::io::Error::other(err)));
                }
            }
        }
    }

    pub async fn get_json(&self, api: Api, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.send_json(Method::GET, api, path, query, None).await
    }

    pub async fn send_json(
        &self,
        method: Method,
        api: Api,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let resp = self
            .execute_request(method, api, path, query, body, Some(JSON_REQUEST_TIMEOUT))
            .await?;
        parse_json_response(resp).await
    }

    pub async fn get_text(&self, api: Api, path: &str, query: &[(&str, String)]) -> Result<String> {
        let resp = self
            .execute_request(
                Method::GET,
                api,
                path,
                query,
                None,
                Some(JSON_REQUEST_TIMEOUT),
            )
            .await?;
        resp.text()
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))
    }

    pub async fn download(
        &self,
        api: Api,
        path: &str,
        query: &[(&str, String)],
        dest: &mut File,
        on_chunk: &mut (dyn FnMut(&[u8]) + Send),
    ) -> Result<u64> {
        let resp = self
            .execute_request(Method::GET, api, path, query, None, None)
            .await?;
        let mut file = dest.try_clone()?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let writer_handle = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            while let Some(chunk) = rx.blocking_recv() {
                file.write_all(AsRef::<[u8]>::as_ref(&chunk))?;
            }
            file.flush()?;
            Ok(())
        });

        let mut stream = resp.bytes_stream();
        let mut total: u64 = 0;
        let mut stream_err: Option<Error> = None;
        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    on_chunk(&chunk);
                    total += chunk.len() as u64;
                    if tx.send(chunk).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    stream_err = Some(Error::Io(std::io::Error::other(e)));
                    break;
                }
            }
        }
        drop(tx);

        let write_res = writer_handle.await.map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "Download writer task failed: {e}"
            )))
        })?;

        if let Some(err) = stream_err {
            return Err(err);
        }
        write_res?;
        Ok(total)
    }

    pub async fn upload_related(
        &self,
        api: Api,
        path: &str,
        query: &[(&str, String)],
        metadata: &Value,
        media_content_type: &str,
        media_bytes: &[u8],
    ) -> Result<Value> {
        let url = self.endpoints.url(api, path);
        let mut token = self
            .auth
            .access_token_at(&self.endpoints.oauth_token)
            .await?;

        let mut effective_query: Vec<(&str, String)> = query.to_vec();
        if !effective_query.iter().any(|(k, _)| *k == "uploadType") {
            effective_query.push(("uploadType", "multipart".to_string()));
        }

        let boundary = format!("gwmcp-related-{}", random_hex(16));
        let meta_json = serde_json::to_string(metadata)
            .map_err(|e| Error::User(format!("Failed to serialize upload metadata: {e}")))?;

        let mut body = Vec::with_capacity(256 + meta_json.len() + media_bytes.len());
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
        body.extend_from_slice(meta_json.as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(format!("Content-Type: {media_content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(media_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        // Uploads use POST and must never be retried on 408/429/5xx, except a single
        // retry after refreshing an expired access token on HTTP 401.
        let mut auth_refreshed = false;
        loop {
            let resp = self
                .http
                .post(&url)
                .timeout(self.upload_timeout)
                .bearer_auth(&token)
                .query(&effective_query)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/related; boundary={boundary}"),
                )
                .body(body.clone())
                .send()
                .await
                .map_err(|e| Error::Io(std::io::Error::other(e)))?;

            let status = resp.status();
            if status.is_success() {
                return parse_json_response(resp).await;
            }
            let err_body = resp.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::UNAUTHORIZED
                && !auth_refreshed
                && self.auth.invalidate_access_token(&token).await
            {
                auth_refreshed = true;
                token = self
                    .auth
                    .access_token_at(&self.endpoints.oauth_token)
                    .await?;
                continue;
            }
            let message = extract_api_error_message(status, &err_body);
            return Err(Error::Api {
                status: status.as_u16(),
                message,
            });
        }
    }
}

async fn parse_json_response(resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|e| Error::Api {
        status: status.as_u16(),
        message: format!("Invalid JSON response: {e}"),
    })
}

fn is_retryable_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE
    )
}

pub(crate) fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    let code = status.as_u16();
    code == 408 || code == 429 || status.is_server_error()
}

pub(crate) fn is_retryable_reqwest_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_request()
}

pub(crate) fn backoff_duration(attempt: usize) -> Duration {
    let shift = (attempt as u32).min(10);
    let base_ms = 100u64.saturating_mul(1u64 << shift);
    let jitter = jitter_ms(base_ms / 2);
    Duration::from_millis(base_ms.saturating_add(jitter))
}

fn jitter_ms(max_exclusive: u64) -> u64 {
    if max_exclusive == 0 {
        return 0;
    }
    let mut buf = [0u8; 8];
    if getrandom::getrandom(&mut buf).is_ok() {
        u64::from_le_bytes(buf) % max_exclusive
    } else {
        0
    }
}

fn random_hex(num_bytes: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = vec![0u8; num_bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        return "0".repeat(num_bytes * 2);
    }
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn extract_api_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return msg.to_string();
        }
        if let Some(desc) = val
            .get("error_description")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return desc.to_string();
        }
        if let Some(err_str) = val
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return err_str.to_string();
        }
        if let Some(msg) = val
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return msg.to_string();
        }
    }
    let trimmed = body.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    status
        .canonical_reason()
        .unwrap_or("HTTP error")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Seek, SeekFrom};
    use tempfile::NamedTempFile;
    use wiremock::matchers::{body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_client(server: &MockServer) -> GoogleClient {
        let auth = Arc::new(Auth::static_token("test-access-token"));
        GoogleClient::new(auth, Endpoints::mock(&server.uri()))
    }

    #[test]
    fn endpoints_google_and_mock_urls() {
        let g = Endpoints::google();
        assert_eq!(g.oauth_token, "https://oauth2.googleapis.com/token");
        assert_eq!(g.gmail, "https://gmail.googleapis.com/gmail/v1");
        assert_eq!(
            g.gmail_upload,
            "https://gmail.googleapis.com/upload/gmail/v1"
        );
        assert_eq!(g.calendar, "https://www.googleapis.com/calendar/v3");
        assert_eq!(g.drive, "https://www.googleapis.com/drive/v3");
        assert_eq!(g.docs, "https://docs.googleapis.com/v1");
        assert_eq!(g.sheets, "https://sheets.googleapis.com/v4");

        let m = Endpoints::mock("http://127.0.0.1:8080/");
        assert_eq!(m.oauth_token, "http://127.0.0.1:8080/oauth/token");
        assert_eq!(
            m.url(Api::Docs, "/documents/123"),
            "http://127.0.0.1:8080/docs/v1/documents/123"
        );
        assert_eq!(
            m.url(Api::GmailUpload, "users/me/drafts"),
            "http://127.0.0.1:8080/upload/gmail/v1/users/me/drafts"
        );
    }

    #[tokio::test]
    async fn get_json_with_repeated_query_params_and_bearer_auth() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(header("authorization", "Bearer test-access-token"))
            .and(query_param("format", "metadata"))
            .and(query_param("metadataHeaders", "Message-Id"))
            .and(query_param("metadataHeaders", "Subject"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-1",
                "threadId": "thr-1"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let query = [
            ("format", "metadata".to_string()),
            ("metadataHeaders", "Message-Id".to_string()),
            ("metadataHeaders", "Subject".to_string()),
        ];
        let val = client
            .get_json(Api::Gmail, "users/me/messages/msg-1", &query)
            .await
            .expect("get_json succeeds");
        assert_eq!(val["id"], "msg-1");
        assert_eq!(val["threadId"], "thr-1");
    }

    #[tokio::test]
    async fn get_json_retries_on_503_and_429_up_to_3_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f1" })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let val = client
            .get_json(Api::Drive, "files/f1", &[])
            .await
            .expect("retries recover on 3rd attempt");
        assert_eq!(val["id"], "f1");
    }

    #[tokio::test]
    async fn get_json_stops_after_3_attempts_and_maps_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f2"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "error": { "code": 429, "message": "Rate Limit Exceeded" }
            })))
            .expect(3)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let err = client
            .get_json(Api::Drive, "files/f2", &[])
            .await
            .expect_err("429 exhausts 3 attempts");
        assert_eq!(err.code(), Some(429));
        assert!(
            matches!(err, Error::Api { status: 429, ref message } if message == "Rate Limit Exceeded")
        );
    }

    #[tokio::test]
    async fn post_and_patch_are_never_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/docs/v1/documents/d1:batchUpdate"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({
                "error": { "code": 503, "message": "Backend Error" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/calendar/v3/calendars/primary/events/e1"))
            .respond_with(ResponseTemplate::new(500).set_body_json(json!({
                "error": { "code": 500, "message": "Internal Error" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let body = json!({ "requests": [] });

        let post_err = client
            .send_json(
                Method::POST,
                Api::Docs,
                "documents/d1:batchUpdate",
                &[],
                Some(&body),
            )
            .await
            .expect_err("POST fails without retry");
        assert_eq!(post_err.code(), Some(503));

        let patch_err = client
            .send_json(
                Method::PATCH,
                Api::Calendar,
                "calendars/primary/events/e1",
                &[],
                Some(&body),
            )
            .await
            .expect_err("PATCH fails without retry");
        assert_eq!(patch_err.code(), Some(500));
    }

    #[tokio::test]
    async fn delete_204_empty_body_returns_null_and_retries_put() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/calendar/v3/calendars/primary/events/e1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/s1/values/A1"))
            .respond_with(ResponseTemplate::new(408))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/sheets/v4/spreadsheets/s1/values/A1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "updatedCells": 1 })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let deleted = client
            .send_json(
                Method::DELETE,
                Api::Calendar,
                "calendars/primary/events/e1",
                &[],
                None,
            )
            .await
            .expect("204 DELETE returns Ok(Null)");
        assert_eq!(deleted, Value::Null);

        let put_res = client
            .send_json(
                Method::PUT,
                Api::Sheets,
                "spreadsheets/s1/values/A1",
                &[],
                Some(&json!({ "values": [["x"]] })),
            )
            .await
            .expect("PUT retries on 408");
        assert_eq!(put_res["updatedCells"], 1);
    }

    #[tokio::test]
    async fn get_text_and_404_mapping() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc-1/export"))
            .and(query_param("mimeType", "text/markdown"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Hello\nWorld"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/missing/export"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "code": 404, "message": "File not found: missing." }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let text = client
            .get_text(
                Api::Drive,
                "files/doc-1/export",
                &[("mimeType", "text/markdown".to_string())],
            )
            .await
            .expect("get_text succeeds");
        assert_eq!(text, "# Hello\nWorld");

        let err = client
            .get_text(Api::Drive, "files/missing/export", &[])
            .await
            .expect_err("404 maps to Error::Api");
        assert_eq!(err.code(), Some(404));
        assert!(
            matches!(err, Error::Api { status: 404, ref message } if message == "File not found: missing.")
        );
    }

    #[tokio::test]
    async fn download_streams_to_file_and_callback() {
        let server = MockServer::start().await;
        let payload = "Hello, streaming world!\nLine 2.\n";
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-dl"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_string(payload))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let mut tmp = NamedTempFile::new().expect("create temp file");
        let mut captured = Vec::new();
        let written = client
            .download(
                Api::Drive,
                "files/f-dl",
                &[("alt", "media".to_string())],
                tmp.as_file_mut(),
                &mut |chunk| captured.extend_from_slice(chunk),
            )
            .await
            .expect("download succeeds");

        assert_eq!(written, payload.len() as u64);
        assert_eq!(captured, payload.as_bytes());

        tmp.as_file_mut().seek(SeekFrom::Start(0)).expect("seek");
        let mut on_disk = String::new();
        tmp.as_file_mut()
            .read_to_string(&mut on_disk)
            .expect("read back");
        assert_eq!(on_disk, payload);
    }

    #[tokio::test]
    async fn upload_related_sends_multipart_related_and_never_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/gmail/v1/users/me/drafts"))
            .and(query_param("uploadType", "multipart"))
            .and(header("authorization", "Bearer test-access-token"))
            .and(body_string_contains(
                "Content-Type: application/json; charset=UTF-8",
            ))
            .and(body_string_contains("Content-Type: message/rfc822"))
            .and(body_string_contains("Subject: Hello"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "draft-1",
                "message": { "id": "msg-9", "threadId": "thr-9" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = test_client(&server);
        let metadata = json!({ "message": { "threadId": "thr-9" } });
        let raw_mime = b"To: user@example.com\r\nSubject: Hello\r\n\r\nBody";
        let resp = client
            .upload_related(
                Api::GmailUpload,
                "users/me/drafts",
                &[],
                &metadata,
                "message/rfc822",
                raw_mime,
            )
            .await
            .expect("upload_related succeeds");

        assert_eq!(resp["id"], "draft-1");
        assert_eq!(resp["message"]["id"], "msg-9");
    }

    #[tokio::test]
    async fn send_json_and_upload_related_refresh_and_retry_once_on_401() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "expired-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-401"))
            .and(header("authorization", "Bearer expired-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Invalid Credentials" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f-401"))
            .and(header("authorization", "Bearer fresh-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "f-401" })))
            .expect(1)
            .mount(&server)
            .await;

        let endpoints = Endpoints::mock(&server.uri());
        let auth = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-401",
            endpoints.oauth_token.clone(),
        ));
        let client = GoogleClient::new(auth, endpoints);

        let val = client
            .get_json(Api::Drive, "files/f-401", &[])
            .await
            .expect("401 triggers refresh and retry");
        assert_eq!(val["id"], "f-401");

        // Now test upload_related 401 retry once with a second refresh.
        let server2 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "old-up-tok",
                "expires_in": 3600
            })))
            .up_to_n_times(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "new-up-tok",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/gmail/v1/users/me/drafts"))
            .and(header("authorization", "Bearer old-up-tok"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": { "code": 401, "message": "Expired" }
            })))
            .expect(1)
            .mount(&server2)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/gmail/v1/users/me/drafts"))
            .and(header("authorization", "Bearer new-up-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "draft-401" })))
            .expect(1)
            .mount(&server2)
            .await;

        let endpoints2 = Endpoints::mock(&server2.uri());
        let auth2 = Arc::new(Auth::from_refresh_credentials(
            "cid",
            "csec",
            "rt-up",
            endpoints2.oauth_token.clone(),
        ));
        let client2 = GoogleClient::new(auth2, endpoints2);
        let up = client2
            .upload_related(
                Api::GmailUpload,
                "users/me/drafts",
                &[],
                &json!({}),
                "message/rfc822",
                b"Subject: Hi\r\n\r\nBody",
            )
            .await
            .expect("upload_related retries once after 401 refresh");
        assert_eq!(up["id"], "draft-401");
    }

    #[tokio::test]
    async fn upload_related_uses_300s_upload_timeout_instead_of_json_timeout() {
        assert_eq!(UPLOAD_REQUEST_TIMEOUT, Duration::from_secs(300));
        assert!(UPLOAD_REQUEST_TIMEOUT > JSON_REQUEST_TIMEOUT);

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/gmail/v1/users/me/drafts"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "id": "draft-slow" }))
                    .set_delay(Duration::from_millis(150)),
            )
            .mount(&server)
            .await;

        let default_client = test_client(&server);
        assert_eq!(default_client.upload_timeout, Duration::from_secs(300));

        let err = default_client
            .clone()
            .with_upload_timeout(Duration::from_millis(40))
            .upload_related(
                Api::GmailUpload,
                "users/me/drafts",
                &[],
                &json!({}),
                "message/rfc822",
                b"Subject: Slow\r\n\r\nBody",
            )
            .await
            .expect_err("short upload timeout should abort slow upload");
        assert!(matches!(err, Error::Io(_)));

        let resp = default_client
            .with_upload_timeout(Duration::from_millis(500))
            .upload_related(
                Api::GmailUpload,
                "users/me/drafts",
                &[],
                &json!({}),
                "message/rfc822",
                b"Subject: Slow\r\n\r\nBody",
            )
            .await
            .expect("sufficient upload timeout succeeds");
        assert_eq!(resp["id"], "draft-slow");
    }
}
