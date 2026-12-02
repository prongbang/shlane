//! HTTP/1.1 server and request routing built on `std::net::TcpListener`.

use super::queue::{ExecutionContext, QueueFullError, RunQueue};
use super::types::{
    CreateRunRequest, ErrorResponse, HealthResponse, LaneInfo, LanesResponse, ParamInfo,
    RunsListResponse, TriggerRequest,
};
use super::ServeOptions;
use crate::config::loader::{self, Discovered};
use crate::config::model::Lane;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

/// Maximum allowed HTTP request header section size (8 KiB).
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Maximum allowed HTTP request body size (64 KiB).
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Read and write timeout applied to each accepted client socket.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Start the `TcpListener` HTTP/1.1 server and worker thread, blocking until the server stops.
pub fn serve(opts: ServeOptions) -> Result<(), String> {
    let bind_addr = format_bind_addr(&opts.host, opts.port);
    let listener =
        TcpListener::bind(&bind_addr).map_err(|e| format!("failed to bind {bind_addr}: {e}"))?;

    let ctx = ExecutionContext {
        file: opts.file,
        cwd: opts.cwd,
        profile: opts.profile,
    };

    let queue = RunQueue::new(opts.max_queue, opts.max_history);
    let _worker = queue.spawn_worker(ctx.clone());

    eprintln!("shlane serve listening on http://{bind_addr}");

    for incoming in listener.incoming() {
        match incoming {
            Ok(mut stream) => handle_connection(&mut stream, &queue, &ctx),
            Err(err) => {
                eprintln!("warning: failed to accept connection: {err}");
            }
        }
    }

    Ok(())
}

fn format_bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

struct HttpRequest {
    method: String,
    target: String,
    body: Vec<u8>,
}

struct JsonReply {
    status: u16,
    body: String,
}

impl JsonReply {
    fn json<T: Serialize>(status: u16, payload: &T) -> Self {
        let body = serde_json::to_string(payload)
            .unwrap_or_else(|_| r#"{"error":"serialization error","code":500}"#.to_string());
        Self { status, body }
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(
            status,
            &ErrorResponse {
                error: message.into(),
                code: status,
            },
        )
    }

    fn write_to(&self, stream: &mut TcpStream) -> std::io::Result<()> {
        let reason = reason_phrase(self.status);
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            reason,
            self.body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(self.body.as_bytes())?;
        stream.flush()
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    }
}

fn handle_connection(stream: &mut TcpStream, queue: &RunQueue, ctx: &ExecutionContext) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let reply = match read_http_request(stream) {
        Ok(request) => route_request(&request, queue, ctx),
        Err(err_reply) => err_reply,
    };

    let _ = reply.write_to(stream);
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, i + 4));
        }
        if buf[i..].starts_with(b"\n\n") {
            return Some((i, i + 2));
        }
    }
    None
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, JsonReply> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];

    let (header_end, body_start) = loop {
        if let Some(pos) = find_header_end(&buf) {
            if pos.0 > MAX_HEADER_BYTES {
                return Err(JsonReply::error(
                    431,
                    format!("request headers exceed maximum of {MAX_HEADER_BYTES} bytes"),
                ));
            }
            break pos;
        }

        if buf.len() > MAX_HEADER_BYTES {
            return Err(JsonReply::error(
                431,
                format!("request headers exceed maximum of {MAX_HEADER_BYTES} bytes"),
            ));
        }

        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(JsonReply::error(400, "empty HTTP request"));
                }
                return Err(JsonReply::error(400, "incomplete HTTP headers"));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(ref err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(JsonReply::error(
                    400,
                    format!("failed to read request: {err}"),
                ));
            }
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| JsonReply::error(400, "request headers must be valid UTF-8"))?;

    let mut lines = header_str.split('\n').map(|line| line.trim_end_matches('\r'));
    let request_line = lines
        .next()
        .filter(|l| !l.is_empty())
        .ok_or_else(|| JsonReply::error(400, "missing HTTP request line"))?;

    let mut parts = request_line.split_ascii_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| JsonReply::error(400, "malformed HTTP request line"))?;
    let target = parts
        .next()
        .ok_or_else(|| JsonReply::error(400, "malformed HTTP request line"))?;
    let version = parts
        .next()
        .ok_or_else(|| JsonReply::error(400, "malformed HTTP request line"))?;

    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(JsonReply::error(400, "malformed HTTP request line"));
    }

    let mut content_length: Option<usize> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((raw_name, raw_value)) = line.split_once(':') else {
            return Err(JsonReply::error(400, "malformed HTTP header"));
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty() {
            return Err(JsonReply::error(400, "empty HTTP header name"));
        }

        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            return Err(JsonReply::error(
                501,
                "chunked transfer-encoding is not implemented",
            ));
        }

        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value
                .parse::<usize>()
                .map_err(|_| JsonReply::error(400, "invalid Content-Length header"))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(JsonReply::error(400, "conflicting Content-Length headers"));
                }
            }
            if parsed > MAX_BODY_BYTES {
                return Err(JsonReply::error(
                    413,
                    format!("request body exceeds maximum of {MAX_BODY_BYTES} bytes"),
                ));
            }
            content_length = Some(parsed);
        }
    }

    let body = match content_length {
        None | Some(0) => Vec::new(),
        Some(expected_len) => {
            let already_read = &buf[body_start..];
            let mut body = Vec::with_capacity(expected_len);
            if already_read.len() >= expected_len {
                body.extend_from_slice(&already_read[..expected_len]);
            } else {
                body.extend_from_slice(already_read);
                let start = body.len();
                body.resize(expected_len, 0);
                if let Err(err) = stream.read_exact(&mut body[start..]) {
                    return Err(JsonReply::error(
                        400,
                        format!("failed to read request body: {err}"),
                    ));
                }
            }
            body
        }
    };

    Ok(HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        body,
    })
}

fn route_request(request: &HttpRequest, queue: &RunQueue, ctx: &ExecutionContext) -> JsonReply {
    let method = request.method.as_str();
    let raw_url = request.target.as_str();
    let path = raw_url.split('?').next().unwrap_or(raw_url);

    match path {
        "/health" => match method {
            "GET" => handle_health(queue),
            _ => JsonReply::error(405, "method not allowed; use GET /health"),
        },
        "/lanes" => match method {
            "GET" => handle_list_lanes(ctx),
            _ => JsonReply::error(405, "method not allowed; use GET /lanes"),
        },
        "/runs" => match method {
            "GET" => JsonReply::json(
                200,
                &RunsListResponse {
                    runs: queue.list_runs(),
                },
            ),
            "POST" => handle_create_run(&request.body, queue, ctx),
            _ => JsonReply::error(405, "method not allowed; use GET or POST /runs"),
        },
        _ => {
            if let Some(lane_name) = parse_lane_trigger_path(path) {
                match method {
                    "POST" => handle_trigger_lane(&request.body, lane_name, queue, ctx),
                    _ => JsonReply::error(405, "method not allowed; use POST /lanes/{name}/trigger"),
                }
            } else if let Some(run_id) = parse_run_detail_path(path) {
                match method {
                    "GET" => match queue.get_run(run_id) {
                        Some(detail) => JsonReply::json(200, &detail),
                        None => JsonReply::error(404, format!("run '{run_id}' not found")),
                    },
                    _ => JsonReply::error(405, "method not allowed; use GET /runs/{id}"),
                }
            } else {
                JsonReply::error(404, format!("route '{path}' not found"))
            }
        }
    }
}

fn parse_lane_trigger_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/lanes/")?;
    let name = rest.strip_suffix("/trigger")?;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(name)
}

fn parse_run_detail_path(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/runs/")?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    Some(id)
}

fn handle_health(queue: &RunQueue) -> JsonReply {
    let (queued, running) = queue.stats();
    JsonReply::json(
        200,
        &HealthResponse {
            status: "ok",
            version: env!("CARGO_PKG_VERSION"),
            queued,
            running,
        },
    )
}

fn load_config(ctx: &ExecutionContext) -> Result<Discovered, String> {
    let res = match ctx.file.as_deref() {
        Some(path) => loader::open(path),
        None => loader::discover(&ctx.cwd),
    };
    res.map_err(|e| e.to_string())
}

fn handle_list_lanes(ctx: &ExecutionContext) -> JsonReply {
    let found = match load_config(ctx) {
        Ok(f) => f,
        Err(err) => return JsonReply::error(500, err),
    };

    let lanes = found
        .config
        .lanes
        .iter()
        .filter(|(_, lane)| !lane.private)
        .map(|(name, lane)| LaneInfo {
            name: name.clone(),
            description: lane.description.clone(),
            platform: lane.platform.clone(),
            params: lane
                .params
                .iter()
                .map(|(k, spec)| {
                    (
                        k.clone(),
                        ParamInfo {
                            param_type: spec.param_type.as_str().to_string(),
                            required: spec.required,
                            default: spec.default.clone(),
                            values: spec.values.clone(),
                            description: spec.description.clone(),
                        },
                    )
                })
                .collect(),
        })
        .collect();

    JsonReply::json(200, &LanesResponse { lanes })
}

fn handle_trigger_lane(
    body: &[u8],
    lane_name: &str,
    queue: &RunQueue,
    ctx: &ExecutionContext,
) -> JsonReply {
    let req: TriggerRequest = if body.is_empty() {
        TriggerRequest::default()
    } else {
        match serde_json::from_slice(body) {
            Ok(parsed) => parsed,
            Err(err) => return JsonReply::error(400, format!("invalid JSON body: {err}")),
        }
    };

    trigger_validated(lane_name, &req.params, req.dry_run, queue, ctx)
}

fn handle_create_run(body: &[u8], queue: &RunQueue, ctx: &ExecutionContext) -> JsonReply {
    if body.is_empty() {
        return JsonReply::error(400, "request body is required");
    }

    let req: CreateRunRequest = match serde_json::from_slice(body) {
        Ok(parsed) => parsed,
        Err(err) => return JsonReply::error(400, format!("invalid JSON body: {err}")),
    };

    trigger_validated(&req.lane, &req.params, req.dry_run, queue, ctx)
}

fn trigger_validated(
    lane_name: &str,
    raw_params: &BTreeMap<String, serde_json::Value>,
    dry_run: bool,
    queue: &RunQueue,
    ctx: &ExecutionContext,
) -> JsonReply {
    if lane_name.is_empty() || lane_name.starts_with('-') {
        return JsonReply::error(400, format!("invalid lane name '{lane_name}'"));
    }

    let found = match load_config(ctx) {
        Ok(f) => f,
        Err(err) => return JsonReply::error(500, err),
    };

    let Some(lane) = found.config.lanes.get(lane_name) else {
        return JsonReply::error(404, format!("lane '{lane_name}' not found"));
    };

    if lane.private {
        return JsonReply::error(404, format!("lane '{lane_name}' not found"));
    }

    let params = match validate_params(lane_name, lane, raw_params) {
        Ok(p) => p,
        Err(msg) => return JsonReply::error(400, msg),
    };

    match queue.enqueue(lane_name.to_string(), params, dry_run) {
        Ok(resp) => JsonReply::json(202, &resp),
        Err(QueueFullError) => JsonReply::error(429, "run queue is full"),
    }
}

/// Validates parameter keys, types, allowed values, and required presence.
pub fn validate_params(
    lane_name: &str,
    lane: &Lane,
    raw_params: &BTreeMap<String, serde_json::Value>,
) -> Result<BTreeMap<String, String>, String> {
    let mut validated = BTreeMap::new();

    for (key, value) in raw_params {
        if !is_valid_param_key(key) {
            return Err(format!("invalid parameter key '{key}'"));
        }

        let Some(spec) = lane.params.get(key) else {
            return Err(format!(
                "unknown parameter '{key}' for lane '{lane_name}'"
            ));
        };

        let string_val = json_scalar_to_string(key, value)?;

        if let Err(err) = spec.param_type.check(&string_val) {
            return Err(format!("parameter '{key}': {err}"));
        }

        if let Some(allowed) = &spec.values {
            if !allowed.is_empty() && !allowed.iter().any(|v| v == &string_val) {
                return Err(format!(
                    "parameter '{key}': value '{string_val}' must be one of [{}]",
                    allowed.join(", ")
                ));
            }
        }

        validated.insert(key.clone(), string_val);
    }

    for (name, spec) in &lane.params {
        if spec.required && spec.default.is_none() && !validated.contains_key(name) {
            return Err(format!(
                "missing required parameter '{name}' for lane '{lane_name}'"
            ));
        }
    }

    Ok(validated)
}

/// Matches `^[A-Za-z_][A-Za-z0-9_]*$`.
pub fn is_valid_param_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn json_scalar_to_string(key: &str, value: &serde_json::Value) -> Result<String, String> {
    match value {
        serde_json::Value::String(s) => Ok(s.clone()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        _ => Err(format!(
            "parameter '{key}' must be a string, number, or boolean"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{ParamSpec, ParamType};
    use serde_json::json;
    use std::path::PathBuf;

    fn sample_lane() -> Lane {
        let mut params = BTreeMap::new();
        params.insert(
            "env".to_string(),
            ParamSpec {
                param_type: ParamType::String,
                required: true,
                default: None,
                values: Some(vec!["staging".to_string(), "prod".to_string()]),
                description: None,
            },
        );
        params.insert(
            "retries".to_string(),
            ParamSpec {
                param_type: ParamType::Int,
                required: false,
                default: Some("1".to_string()),
                values: None,
                description: None,
            },
        );
        params.insert(
            "dry".to_string(),
            ParamSpec {
                param_type: ParamType::Bool,
                required: false,
                default: None,
                values: None,
                description: None,
            },
        );
        Lane {
            description: None,
            platform: None,
            private: false,
            params,
            env: BTreeMap::new(),
            before: Vec::new(),
            steps: Vec::new(),
            after: Vec::new(),
            script: None,
        }
    }

    fn send_raw_http_with(
        queue: &RunQueue,
        ctx: &ExecutionContext,
        raw_request: &[u8],
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let req_bytes = raw_request.to_vec();
        let client_handle = std::thread::spawn(move || {
            let mut client = TcpStream::connect(addr).expect("connect");
            client.write_all(&req_bytes).expect("write request");
            let mut response = String::new();
            client.read_to_string(&mut response).expect("read response");
            response
        });

        let (mut server_stream, _) = listener.accept().expect("accept");
        handle_connection(&mut server_stream, queue, ctx);
        drop(server_stream);

        client_handle.join().expect("client thread")
    }

    fn send_raw_http(raw_request: &[u8]) -> String {
        let queue = RunQueue::new(4, 4);
        let ctx = ExecutionContext {
            file: None,
            cwd: PathBuf::from("."),
            profile: None,
        };
        send_raw_http_with(&queue, &ctx, raw_request)
    }

    struct TempConfigFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempConfigFile {
        fn new(yaml: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "shlane-serve-http-test-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            let path = dir.join("shlane.yaml");
            std::fs::write(&path, yaml).expect("write temp shlane.yaml");
            Self { dir, path }
        }

        fn ctx(&self) -> ExecutionContext {
            ExecutionContext {
                file: Some(self.path.clone()),
                cwd: self.dir.clone(),
                profile: None,
            }
        }
    }

    impl Drop for TempConfigFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_config_yaml() -> &'static str {
        r#"lanes:
  build:
    description: Build app
  deploy:
    description: Deploy app
    params:
      env:
        type: string
        required: true
        values: [staging, prod]
      retries:
        type: int
        default: "1"
  secret_lane:
    private: true
"#
    }

    fn http_post(path: &str, body: &str) -> Vec<u8> {
        format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    #[test]
    fn http_get_health_returns_200_json() {
        let resp = send_raw_http(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.contains("Content-Type: application/json\r\n"));
        assert!(resp.contains("Connection: close\r\n"));
        assert!(resp.contains(r#""status":"ok""#));
    }

    #[test]
    fn http_rejects_oversized_headers_with_431() {
        let big_header = format!("GET /health HTTP/1.1\r\nX-Big: {}\r\n\r\n", "a".repeat(8200));
        let resp = send_raw_http(big_header.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"));
        assert!(resp.contains(r#""code":431"#));
    }

    #[test]
    fn http_rejects_chunked_with_501() {
        let resp = send_raw_http(
            b"POST /runs HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 501 Not Implemented\r\n"));
        assert!(resp.contains(r#""code":501"#));
    }

    #[test]
    fn http_rejects_non_numeric_content_length_with_400() {
        let resp = send_raw_http(
            b"POST /runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: nope\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains(r#""code":400"#));
    }

    #[test]
    fn http_rejects_oversized_content_length_with_413() {
        let resp = send_raw_http(
            b"POST /runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65537\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 413 Payload Too Large\r\n"));
        assert!(resp.contains(r#""code":413"#));
    }

    #[test]
    fn http_method_not_allowed_and_not_found() {
        let resp_405 = send_raw_http(b"POST /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_405.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

        let resp_404 = send_raw_http(b"GET /does-not-exist HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_404.starts_with("HTTP/1.1 404 Not Found\r\n"));
    }

    #[test]
    fn http_post_runs_parses_body_in_same_packet() {
        let body = r#"{"lane":""}"#;
        let req = format!(
            "POST /runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = send_raw_http(req.as_bytes());
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains("invalid lane name"));
    }

    #[test]
    fn param_key_validation() {
        assert!(is_valid_param_key("foo"));
        assert!(is_valid_param_key("_bar_1"));
        assert!(is_valid_param_key("A1"));
        assert!(!is_valid_param_key(""));
        assert!(!is_valid_param_key("1abc"));
        assert!(!is_valid_param_key("foo-bar"));
        assert!(!is_valid_param_key("foo=bar"));
    }

    #[test]
    fn validate_params_accepts_valid_and_rejects_invalid() {
        let lane = sample_lane();

        let mut ok_params = BTreeMap::new();
        ok_params.insert("env".to_string(), json!("prod"));
        ok_params.insert("retries".to_string(), json!(3));
        ok_params.insert("dry".to_string(), json!(true));
        let parsed = validate_params("deploy", &lane, &ok_params).expect("valid params");
        assert_eq!(parsed.get("env").map(String::as_str), Some("prod"));
        assert_eq!(parsed.get("retries").map(String::as_str), Some("3"));
        assert_eq!(parsed.get("dry").map(String::as_str), Some("true"));

        // Missing required param
        let empty = BTreeMap::new();
        assert!(validate_params("deploy", &lane, &empty).is_err());

        // Unknown param
        let mut unknown = BTreeMap::new();
        unknown.insert("env".to_string(), json!("prod"));
        unknown.insert("extra".to_string(), json!("1"));
        assert!(validate_params("deploy", &lane, &unknown).is_err());

        // Disallowed enum value
        let mut bad_val = BTreeMap::new();
        bad_val.insert("env".to_string(), json!("dev"));
        assert!(validate_params("deploy", &lane, &bad_val).is_err());

        // Wrong type for int
        let mut bad_int = BTreeMap::new();
        bad_int.insert("env".to_string(), json!("prod"));
        bad_int.insert("retries".to_string(), json!("abc"));
        assert!(validate_params("deploy", &lane, &bad_int).is_err());
    }

    #[test]
    fn path_parsers() {
        assert_eq!(parse_lane_trigger_path("/lanes/build/trigger"), Some("build"));
        assert_eq!(parse_lane_trigger_path("/lanes//trigger"), None);
        assert_eq!(parse_lane_trigger_path("/lanes/a/b/trigger"), None);
        assert_eq!(parse_run_detail_path("/runs/run-1"), Some("run-1"));
        assert_eq!(parse_run_detail_path("/runs/"), None);
        assert_eq!(parse_run_detail_path("/runs/a/b"), None);
    }

    #[test]
    fn format_bind_addr_handles_ipv4_ipv6_and_hostnames() {
        assert_eq!(format_bind_addr("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(format_bind_addr("::1", 8080), "[::1]:8080");
        assert_eq!(format_bind_addr("[::1]", 8080), "[::1]:8080");
        assert_eq!(format_bind_addr("localhost", 9090), "localhost:9090");
    }

    #[test]
    fn http_conflicting_content_length_returns_400() {
        let resp = send_raw_http(
            b"POST /runs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{}",
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains("conflicting Content-Length"));
    }

    #[test]
    fn http_unsupported_methods_return_405() {
        let resp_lanes = send_raw_http(b"POST /lanes HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_lanes.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

        let resp_runs = send_raw_http(b"DELETE /runs HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_runs.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

        let resp_trigger =
            send_raw_http(b"GET /lanes/build/trigger HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_trigger.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

        let resp_run_detail =
            send_raw_http(b"POST /runs/run-1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_run_detail.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
    }

    #[test]
    fn http_get_lanes_lists_public_lanes_and_hides_private() {
        let cfg = TempConfigFile::new(sample_config_yaml());
        let queue = RunQueue::new(4, 4);
        let resp = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            b"GET /lanes HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.contains(r#""name":"build""#));
        assert!(resp.contains(r#""name":"deploy""#));
        assert!(!resp.contains("secret_lane"));
    }

    #[test]
    fn http_get_runs_and_run_detail_found_and_404() {
        let cfg = TempConfigFile::new(sample_config_yaml());
        let queue = RunQueue::new(4, 4);

        let empty_list = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            b"GET /runs HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(empty_list.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(empty_list.contains(r#""runs":[]"#));

        let missing = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            b"GET /runs/run-999 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));

        let triggered = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            &http_post(
                "/lanes/deploy/trigger",
                r#"{"params":{"env":"staging","retries":2},"dry_run":true}"#,
            ),
        );
        assert!(triggered.starts_with("HTTP/1.1 202 Accepted\r\n"));
        assert!(triggered.contains(r#""id":"run-1""#));

        let list_resp = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            b"GET /runs HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(list_resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(list_resp.contains(r#""id":"run-1""#));

        let detail_resp = send_raw_http_with(
            &queue,
            &cfg.ctx(),
            b"GET /runs/run-1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(detail_resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(detail_resp.contains(r#""lane":"deploy""#));
        assert!(detail_resp.contains(r#""status":"queued""#));
        assert!(detail_resp.contains(r#""dry_run":true"#));
    }

    #[test]
    fn http_post_trigger_lane_valid_and_error_cases() {
        let cfg = TempConfigFile::new(sample_config_yaml());
        let queue = RunQueue::new(1, 4);
        let ctx = cfg.ctx();

        // Unknown lane -> 404
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/lanes/missing/trigger", "{}"));
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // Private lane -> 404
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/lanes/secret_lane/trigger", "{}"));
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // Dash-prefixed lane -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/lanes/-bad/trigger", "{}"));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Invalid JSON body -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/lanes/build/trigger", "{not json"));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains("invalid JSON body"));

        // Missing required param -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/lanes/deploy/trigger", "{}"));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains("missing required parameter"));

        // Invalid param key -> 400
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post("/lanes/deploy/trigger", r#"{"params":{"1bad":"prod"}}"#),
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(resp.contains("invalid parameter key"));

        // Invalid param type -> 400
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post(
                "/lanes/deploy/trigger",
                r#"{"params":{"env":"prod","retries":"not_int"}}"#,
            ),
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Invalid param enum value -> 400
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post("/lanes/deploy/trigger", r#"{"params":{"env":"dev"}}"#),
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Valid trigger with empty body on lane without required params -> 202
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            b"POST /lanes/build/trigger HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 202 Accepted\r\n"));

        // Queue full (max_queue = 1) -> 429
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post("/lanes/deploy/trigger", r#"{"params":{"env":"prod"}}"#),
        );
        assert!(resp.starts_with("HTTP/1.1 429 Too Many Requests\r\n"));
        assert!(resp.contains(r#""code":429"#));
    }

    #[test]
    fn http_post_runs_valid_and_error_cases() {
        let cfg = TempConfigFile::new(sample_config_yaml());
        let queue = RunQueue::new(1, 4);
        let ctx = cfg.ctx();

        // Empty body -> 400
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            b"POST /runs HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Invalid JSON -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/runs", "{bad"));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Dash-prefixed lane -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/runs", r#"{"lane":"-flag"}"#));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Unknown lane -> 404
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/runs", r#"{"lane":"unknown"}"#));
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // Private lane -> 404
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post("/runs", r#"{"lane":"secret_lane"}"#),
        );
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"));

        // Missing required param -> 400
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/runs", r#"{"lane":"deploy"}"#));
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));

        // Valid POST /runs -> 202
        let resp = send_raw_http_with(
            &queue,
            &ctx,
            &http_post(
                "/runs",
                r#"{"lane":"deploy","params":{"env":"prod"},"dry_run":false}"#,
            ),
        );
        assert!(resp.starts_with("HTTP/1.1 202 Accepted\r\n"));
        assert!(resp.contains(r#""lane":"deploy""#));

        // Queue full -> 429
        let resp = send_raw_http_with(&queue, &ctx, &http_post("/runs", r#"{"lane":"build"}"#));
        assert!(resp.starts_with("HTTP/1.1 429 Too Many Requests\r\n"));
    }
}
