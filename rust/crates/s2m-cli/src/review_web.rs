//! Loopback-only HTTP review server (`tiny_http`) with per-run random CSRF token
//! and constant-time comparison.
//!
//! Mirrors `src/session2memory/review_web.py`.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::PathBuf;

use anyhow::{anyhow, Result};
use html_escape::encode_double_quoted_attribute;
use html_escape::encode_text;
use rand::RngCore;
use s2m_state::review::{
    approve_review, inspect_review, list_reviews, promote_reviews, reject_review,
    ReviewNotFoundError,
};
use serde_json::{Map, Value};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use url::form_urlencoded;
use url::Url;

use crate::common::{default_session_readers, json_value_display, json_value_str};

pub const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "[::1]"];
pub const CSRF_FIELD: &str = "csrf_token";

#[derive(Debug, Clone)]
pub struct ReviewWebConfig {
    pub output_dir: PathBuf,
    pub date: String,
    pub csrf_token: String,
}

impl ReviewWebConfig {
    pub fn new(output_dir: PathBuf, date: String) -> Self {
        Self {
            output_dir,
            date,
            csrf_token: generate_csrf_token(),
        }
    }

    pub fn with_token(output_dir: PathBuf, date: String, csrf_token: String) -> Self {
        Self {
            output_dir,
            date,
            csrf_token,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebActionResult {
    pub status_code: u16,
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpOutcome {
    pub status_code: u16,
    pub content_type: &'static str,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// Generate a cryptographically random URL-safe CSRF token (32 random bytes -> 64 hex chars).
pub fn generate_csrf_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Constant-time byte comparison to prevent timing side-channels on CSRF tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim().to_ascii_lowercase();
    let stripped = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&normalized);
    matches!(stripped, "127.0.0.1" | "localhost" | "::1")
}

pub fn url_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub fn allowed_hosts(bind_host: &str, port: u16) -> HashSet<String> {
    let mut set = HashSet::new();
    for h in LOOPBACK_HOSTS {
        set.insert(format!("{h}:{port}").to_ascii_lowercase());
    }
    set.insert(format!("{}:{port}", url_host(bind_host)).to_ascii_lowercase());
    set
}

pub fn origin_allowed(
    origin: Option<&str>,
    referer: Option<&str>,
    hosts: &HashSet<String>,
) -> bool {
    let check = |raw: &str| -> bool {
        let Ok(parsed) = Url::parse(raw) else {
            return false;
        };
        if parsed.scheme() != "http" {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let netloc = match parsed.port() {
            Some(p) => format!("{host}:{p}").to_ascii_lowercase(),
            None => host.to_ascii_lowercase(),
        };
        hosts.contains(&netloc)
    };
    if let Some(o) = origin {
        return check(o);
    }
    if let Some(r) = referer {
        return check(r);
    }
    true
}

pub fn token_valid(params: &BTreeMap<String, Vec<String>>, expected: &str) -> bool {
    let supplied = first_param(params, CSRF_FIELD);
    !supplied.is_empty() && constant_time_eq(supplied.as_bytes(), expected.as_bytes())
}

pub fn parse_query_params(raw: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
        map.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    map
}

fn first_param<'a>(params: &'a BTreeMap<String, Vec<String>>, key: &str) -> &'a str {
    params
        .get(key)
        .and_then(|vals| vals.first())
        .map(String::as_str)
        .unwrap_or("")
}

pub fn render_review_page(config: &ReviewWebConfig, selected_id: Option<&str>) -> Result<String> {
    let rows = list_reviews(&config.output_dir, &config.date, None)?;
    let selected = selected_review_id(&rows, selected_id);
    let detail = match selected.as_deref() {
        Some(id) => render_review_detail(config, id),
        None => "<p>No review rows.</p>".to_string(),
    };
    let date_esc = encode_text(&config.date);
    let rows_html = render_review_rows(&rows, selected.as_deref());
    Ok(format!(
        "<!doctype html>\
<html><head>\
<meta charset=\"utf-8\">\
<title>session2memory review {date_esc}</title>\
<style>\
body{{font-family:system-ui,sans-serif;margin:0;display:grid;\
grid-template-columns:38% 62%;height:100vh}}\
main,aside{{padding:16px;overflow:auto}}\
aside{{border-right:1px solid #ddd;background:#f8f8f8}}\
.row{{display:block;padding:10px;margin:0 0 8px;border:1px solid #ddd;\
background:white;color:#111;text-decoration:none}}\
.selected{{border-color:#111}}\
.meta{{color:#666;font-size:12px}}\
pre{{white-space:pre-wrap;background:#f4f4f4;padding:12px;border:1px solid #ddd}}\
button{{margin-right:8px;padding:6px 10px}}\
textarea{{display:block;width:100%;height:70px;margin:8px 0}}\
</style></head><body>\
<aside><h1>Review {date_esc}</h1>{rows_html}</aside>\
<main>{detail}</main>\
</body></html>"
    ))
}

fn selected_review_id(rows: &[Map<String, Value>], requested: Option<&str>) -> Option<String> {
    if let Some(req) = requested {
        if rows
            .iter()
            .any(|r| r.get("id").and_then(Value::as_str) == Some(req))
        {
            return Some(req.to_string());
        }
    }
    rows.first()
        .and_then(|r| r.get("id").and_then(Value::as_str))
        .map(str::to_string)
}

fn encode_query_value(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn render_review_rows(rows: &[Map<String, Value>], selected_id: Option<&str>) -> String {
    if rows.is_empty() {
        return "<p>No review rows.</p>".to_string();
    }
    let mut links = Vec::with_capacity(rows.len());
    for row in rows {
        let review_id = json_value_str(row, "id");
        let css = if selected_id == Some(review_id) {
            "row selected"
        } else {
            "row"
        };
        let conf = match row.get("confidence") {
            Some(Value::Null) | None => String::new(),
            Some(v) => format!(" conf={}", encode_text(&v.to_string())),
        };
        let extraction = row
            .get("extraction")
            .and_then(Value::as_str)
            .unwrap_or("marker");
        let id_query = encode_query_value(review_id);
        let id_esc = encode_double_quoted_attribute(&id_query);
        let id_text = encode_text(review_id);
        let status = encode_text(json_value_str(row, "status"));
        let kind = encode_text(json_value_str(row, "kind"));
        let text = encode_text(json_value_str(row, "text"));
        let extraction_esc = encode_text(extraction);
        links.push(format!(
            "<a class=\"{css}\" href=\"/?id={id_esc}\">\
<strong>{status}</strong> {kind}\
<div class=\"meta\">{id_text} {extraction_esc}{conf}</div>\
{text}</a>"
        ));
    }
    links.join("\n")
}

fn render_review_detail(config: &ReviewWebConfig, review_id: &str) -> String {
    let readers = default_session_readers();
    let inspection = match inspect_review(
        &config.output_dir,
        &config.date,
        review_id,
        Some(&readers),
    ) {
        Ok(i) => i,
        Err(_) => return "<p>Review row missing.</p>".to_string(),
    };
    let row = &inspection.row;
    let kind_raw = json_value_display(row, "kind");
    let kind = encode_text(&kind_raw);
    let id_esc = encode_text(review_id);
    let status_raw = json_value_display(row, "status");
    let status = encode_text(&status_raw);
    let text_raw = json_value_display(row, "text");
    let text = encode_text(&text_raw);
    let preview = encode_text(&inspection.preview);
    let forms = render_action_forms(review_id, row, &config.csrf_token);
    format!(
        "<h2>{kind} <span class=\"meta\">{id_esc}</span></h2>\
<p><strong>{status}</strong></p>\
<pre>{text}</pre>\
<h3>Evidence</h3><pre>{preview}</pre>\
{forms}"
    )
}

fn render_action_forms(review_id: &str, row: &Map<String, Value>, csrf_token: &str) -> String {
    let durable_checked = if row.get("durable_suggestion") == Some(&Value::Bool(true)) {
        " checked"
    } else {
        ""
    };
    let id_esc = encode_double_quoted_attribute(review_id);
    let token_esc = encode_double_quoted_attribute(csrf_token);
    format!(
        "<form method=\"post\" action=\"/action\">\
<input type=\"hidden\" name=\"{CSRF_FIELD}\" value=\"{token_esc}\">\
<input type=\"hidden\" name=\"review_id\" value=\"{id_esc}\">\
<textarea name=\"note\" placeholder=\"review note\"></textarea>\
<label><input type=\"checkbox\" name=\"durable\"{durable_checked}> durable</label>\
<button name=\"action\" value=\"approve\">Approve</button>\
<button name=\"action\" value=\"reject\">Reject</button>\
</form>\
<form method=\"post\" action=\"/action\">\
<input type=\"hidden\" name=\"{CSRF_FIELD}\" value=\"{token_esc}\">\
<button name=\"action\" value=\"promote\">Promote Approved</button>\
</form>"
    )
}

pub fn handle_review_action(
    config: &ReviewWebConfig,
    params: &BTreeMap<String, Vec<String>>,
) -> WebActionResult {
    let action = first_param(params, "action");
    let review_id = first_param(params, "review_id");
    let note_raw = first_param(params, "note");
    let note = if note_raw.is_empty() {
        None
    } else {
        Some(note_raw)
    };
    let result = match action {
        "approve" => approve_review(
            &config.output_dir,
            &config.date,
            review_id,
            note,
            first_param(params, "durable") == "on",
        )
        .map(|_| WebActionResult {
            status_code: 303,
            location: format!("/?id={}", encode_query_value(review_id)),
            message: "approved".to_string(),
        }),
        "reject" => reject_review(&config.output_dir, &config.date, review_id, note).map(|_| {
            WebActionResult {
                status_code: 303,
                location: format!("/?id={}", encode_query_value(review_id)),
                message: "rejected".to_string(),
            }
        }),
        "promote" => promote_reviews(&config.output_dir, &config.date, None).map(|r| {
            if r.blocked {
                WebActionResult {
                    status_code: 409,
                    location: "/".to_string(),
                    message: "conflict".to_string(),
                }
            } else {
                WebActionResult {
                    status_code: 303,
                    location: "/".to_string(),
                    message: "promoted".to_string(),
                }
            }
        }),
        _ => {
            return WebActionResult {
                status_code: 400,
                location: "/".to_string(),
                message: format!("unsupported action: {action}"),
            }
        }
    };
    match result {
        Ok(res) => res,
        Err(err) if err.downcast_ref::<ReviewNotFoundError>().is_some() => WebActionResult {
            status_code: 404,
            location: "/".to_string(),
            message: err.to_string(),
        },
        Err(err) => WebActionResult {
            status_code: 500,
            location: "/".to_string(),
            message: err.to_string(),
        },
    }
}

/// Pure, side-effect-bounded request handler used by both `tiny_http` and unit tests.
#[allow(clippy::too_many_arguments)]
pub fn handle_http_request(
    config: &ReviewWebConfig,
    method: &str,
    url_path: &str,
    host_header: Option<&str>,
    origin_header: Option<&str>,
    referer_header: Option<&str>,
    body: &[u8],
    hosts: &HashSet<String>,
) -> HttpOutcome {
    let host_norm = host_header.unwrap_or("").trim().to_ascii_lowercase();
    if !hosts.contains(&host_norm) {
        return text_outcome(421, "unexpected Host header");
    }
    match method {
        "GET" => {
            let query = url_path.split_once('?').map(|(_, q)| q).unwrap_or("");
            let params = parse_query_params(query);
            let selected = first_param(&params, "id");
            let selected_opt = if selected.is_empty() {
                None
            } else {
                Some(selected)
            };
            match render_review_page(config, selected_opt) {
                Ok(html) => HttpOutcome {
                    status_code: 200,
                    content_type: "text/html; charset=utf-8",
                    location: None,
                    body: html.into_bytes(),
                },
                Err(err) => text_outcome(500, &err.to_string()),
            }
        }
        "POST" => {
            let path_only = url_path.split_once('?').map(|(p, _)| p).unwrap_or(url_path);
            if path_only != "/action" {
                return text_outcome(404, "not found");
            }
            if !origin_allowed(origin_header, referer_header, hosts) {
                return text_outcome(403, "cross-origin request rejected");
            }
            let raw = String::from_utf8_lossy(body);
            let params = parse_query_params(&raw);
            if !token_valid(&params, &config.csrf_token) {
                return text_outcome(403, "missing or invalid CSRF token");
            }
            let result = handle_review_action(config, &params);
            if result.status_code == 303 {
                HttpOutcome {
                    status_code: 303,
                    content_type: "text/plain; charset=utf-8",
                    location: Some(result.location),
                    body: Vec::new(),
                }
            } else {
                text_outcome(result.status_code, &result.message)
            }
        }
        _ => text_outcome(405, "method not allowed"),
    }
}

fn text_outcome(status_code: u16, message: &str) -> HttpOutcome {
    HttpOutcome {
        status_code,
        content_type: "text/plain; charset=utf-8",
        location: None,
        body: message.as_bytes().to_vec(),
    }
}

fn add_security_headers<R: Read>(response: &mut Response<R>) {
    for (k, v) in [
        ("X-Frame-Options", "DENY"),
        ("Content-Security-Policy", "frame-ancestors 'none'"),
        ("Referrer-Policy", "same-origin"),
        ("Cache-Control", "no-store"),
    ] {
        if let Ok(h) = Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            response.add_header(h);
        }
    }
}

fn header_value<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

pub fn run_review_web(config: ReviewWebConfig, host: &str, port: u16) -> Result<()> {
    if !is_loopback_host(host) {
        return Err(anyhow!(
            "review web refuses non-loopback host '{host}'; use 127.0.0.1, localhost, or [::1]"
        ));
    }
    let bind_addr = format!("{}:{port}", url_host(host));
    let server = Server::http(&bind_addr)
        .map_err(|err| anyhow!("failed to bind review web server on {bind_addr}: {err}"))?;
    let actual_port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .unwrap_or(port);
    let hosts = allowed_hosts(host, actual_port);
    println!(
        "session2memory review web: http://{}:{actual_port}/",
        url_host(host)
    );

    for mut req in server.incoming_requests() {
        let method = match req.method() {
            Method::Get => "GET",
            Method::Post => "POST",
            _ => "OTHER",
        };
        let url_path = req.url().to_string();
        let host_hdr = header_value(&req, "Host").map(str::to_string);
        let origin_hdr = header_value(&req, "Origin").map(str::to_string);
        let referer_hdr = header_value(&req, "Referer").map(str::to_string);
        let mut body = Vec::new();
        if method == "POST" {
            let mut limited = req.as_reader().take(2 * 1024 * 1024);
            let _ = limited.read_to_end(&mut body);
        }
        let outcome = handle_http_request(
            &config,
            method,
            &url_path,
            host_hdr.as_deref(),
            origin_hdr.as_deref(),
            referer_hdr.as_deref(),
            &body,
            &hosts,
        );
        let mut response = Response::from_data(outcome.body)
            .with_status_code(StatusCode(outcome.status_code));
        if let Ok(ct) = Header::from_bytes("Content-Type".as_bytes(), outcome.content_type.as_bytes())
        {
            response.add_header(ct);
        }
        if let Some(loc) = outcome.location {
            if let Ok(lh) = Header::from_bytes("Location".as_bytes(), loc.as_bytes()) {
                response.add_header(lh);
            }
        }
        add_security_headers(&mut response);
        let _ = req.respond(response);
    }
    Ok(())
}
