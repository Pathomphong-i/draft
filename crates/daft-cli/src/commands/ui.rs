//! Gitea-inspired DraftMultiverse Web Platform ('draft ui' / 'dft ui').
//! Self-hosted, lightweight, high-performance web interface for parallel version control.

use crate::cli::UiArgs;
use crate::commands::http_wire::{read_http_request, HttpRequest};
use crate::error::CliError;
use daft_core::{DaftIgnore, Repository};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_UI_THREADS: usize = 32;
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 16 * 1024 * 1024;
const MAX_README_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GIT_MAP_BYTES: u64 = 4 * 1024 * 1024;

struct UiServerContext {
    repo_root: PathBuf,
    canonical_root: PathBuf,
    exe_path: PathBuf,
    ui_token: String,
    bound_host: String,
    bound_port: u16,
}

struct ThreadLimiter {
    state: Arc<(Mutex<usize>, Condvar)>,
    max_threads: usize,
}

struct ThreadPermit {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl ThreadLimiter {
    fn new(max_threads: usize) -> Self {
        Self {
            state: Arc::new((Mutex::new(0), Condvar::new())),
            max_threads,
        }
    }

    fn acquire(&self) -> ThreadPermit {
        let (lock, cvar) = &*self.state;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.max_threads {
            active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        ThreadPermit {
            state: Arc::clone(&self.state),
        }
    }
}

impl Drop for ThreadPermit {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cvar.notify_one();
    }
}

fn generate_ui_token() -> Result<String, CliError> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 32];
        let mut f = File::open("/dev/urandom").map_err(|e| {
            CliError::General(format!("Failed to open /dev/urandom for UI token: {}", e))
        })?;
        f.read_exact(&mut buf).map_err(|e| {
            CliError::General(format!("Failed to read random UI token bytes: {}", e))
        })?;
        Ok(hex::encode(buf))
    }

    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(std::process::id().to_le_bytes());
        let nanos = chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() * 1_000_000);
        hasher.update(nanos.to_le_bytes());
        let ptr_val = (&hasher as *const Sha256) as usize;
        hasher.update(ptr_val.to_le_bytes());
        Ok(hex::encode(hasher.finalize()))
    }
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

pub fn execute(args: UiArgs) -> Result<(), CliError> {
    let cwd = env::current_dir()?;
    let repo = match Repository::discover(&cwd) {
        Ok(r) => r,
        Err(_) => {
            return Err(CliError::General(
                "Fatal: not inside a Draft repository. Run 'draft init' or 'dft init' first."
                    .into(),
            ));
        }
    };

    let repo_root = repo
        .workdir()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| repo.dft_dir().to_path_buf());
    let canonical_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.clone());

    let host = if args.host.is_empty() {
        "127.0.0.1"
    } else {
        &args.host
    };
    let port = args.port;
    let listener = match TcpListener::bind(format!("{}:{}", host, port)) {
        Ok(l) => l,
        Err(_) => TcpListener::bind(format!("{}:0", host))?,
    };

    let local_addr = listener.local_addr()?;
    let bound_port = local_addr.port();
    let server_url = if host == "0.0.0.0" || host == "::" {
        format!("http://127.0.0.1:{}", bound_port)
    } else {
        format!("http://{}", local_addr)
    };

    let ui_token = generate_ui_token()?;

    println!("============================================================");
    println!("🌌 DRAFTMULTIVERSE WEB PLATFORM OPERATIONAL");
    println!("============================================================");
    println!("Dashboard:        {}", server_url);
    println!("Core Product:     Draft (command: 'draft' / 'dft')");
    println!("Repository:       {}", repo_root.display());
    println!("Active Dimension: {}", get_active_dimension(&repo_root));
    println!("API Auth:         Per-session CSRF token active");
    println!("Press Ctrl+C to terminate GUI server.");
    println!("============================================================");

    if !args.no_browser {
        #[cfg(target_os = "macos")]
        let _ = Command::new("open").arg(&server_url).spawn();
        #[cfg(target_os = "linux")]
        let _ = Command::new("xdg-open").arg(&server_url).spawn();
        #[cfg(target_os = "windows")]
        let _ = Command::new("cmd")
            .args(["/C", "start", "", &server_url])
            .spawn();
    }

    let exe_path = env::current_exe().unwrap_or_else(|_| PathBuf::from("draft"));
    let ctx = Arc::new(UiServerContext {
        repo_root,
        canonical_root,
        exe_path,
        ui_token,
        bound_host: host.to_string(),
        bound_port,
    });
    let limiter = ThreadLimiter::new(MAX_UI_THREADS);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let permit = limiter.acquire();
                let ctx = Arc::clone(&ctx);
                if let Err(e) = std::thread::Builder::new()
                    .name("dft-ui-worker".into())
                    .spawn(move || {
                        let _permit = permit;
                        handle_connection(stream, &ctx);
                    })
                {
                    eprintln!("Failed to spawn UI worker thread: {}", e);
                }
            }
            Err(e) => {
                eprintln!("Connection error: {}", e);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    Ok(())
}

fn get_active_dimension(repo_root: &Path) -> String {
    let cur_file = repo_root.join(".dft").join("current_dimension");
    if cur_file.exists() {
        fs::read_to_string(cur_file)
            .unwrap_or_else(|_| "mainline".into())
            .trim()
            .to_string()
    } else {
        "mainline".into()
    }
}

fn allowed_host_values(ctx: &UiServerContext) -> Vec<String> {
    let p = ctx.bound_port;
    let mut allowed = vec![
        format!("127.0.0.1:{}", p),
        format!("localhost:{}", p),
        format!("[::1]:{}", p),
    ];
    if p == 80 {
        allowed.push("127.0.0.1".to_string());
        allowed.push("localhost".to_string());
        allowed.push("[::1]".to_string());
    }
    let bh = ctx.bound_host.trim();
    if !bh.is_empty() && bh != "0.0.0.0" && bh != "::" && bh != "127.0.0.1" && bh != "localhost" {
        let host_part = if bh.contains(':') && !bh.starts_with('[') {
            format!("[{}]", bh)
        } else {
            bh.to_string()
        };
        allowed.push(format!("{}:{}", host_part, p));
        if p == 80 {
            allowed.push(host_part);
        }
    }
    allowed
}

fn validate_host_and_origin(req: &HttpRequest, ctx: &UiServerContext) -> Result<(), &'static str> {
    let allowed = allowed_host_values(ctx);

    let host_hdr = req
        .headers
        .get("host")
        .map(|s| s.trim())
        .ok_or("Missing Host header")?;

    if !allowed.iter().any(|h| host_hdr.eq_ignore_ascii_case(h)) {
        return Err("Forbidden Host header");
    }

    if let Some(origin) = req.headers.get("origin") {
        let origin_trimmed = origin.trim();
        let origin_ok = allowed.iter().any(|h| {
            origin_trimmed.eq_ignore_ascii_case(&format!("http://{}", h))
                || origin_trimmed.eq_ignore_ascii_case(&format!("https://{}", h))
        });
        if !origin_ok {
            return Err("Cross-origin request rejected");
        }
    }

    if let Some(fetch_site) = req.headers.get("sec-fetch-site") {
        if fetch_site.trim().eq_ignore_ascii_case("cross-site") {
            return Err("Cross-site request rejected");
        }
    }

    Ok(())
}

fn verify_api_token(req: &HttpRequest, ctx: &UiServerContext) -> bool {
    match req.headers.get("x-draft-token") {
        Some(tok) => constant_time_eq(tok.trim().as_bytes(), ctx.ui_token.as_bytes()),
        None => false,
    }
}

fn handle_connection(mut stream: TcpStream, ctx: &UiServerContext) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = match read_http_request(&stream) {
        Some(r) => r,
        None => return,
    };

    if let Err(reason) = validate_host_and_origin(&req, ctx) {
        send_response(
            &mut stream,
            403,
            "text/plain; charset=utf-8",
            reason.as_bytes(),
        );
        return;
    }

    let method = req.method.as_str();
    let path_part = req.path.as_str();

    // Enforce per-session CSRF/Auth token on ALL /api/* endpoints
    if path_part.starts_with("/api/") && !verify_api_token(&req, ctx) {
        let err_json = serde_json::json!({
            "error": "Unauthorized: missing or invalid X-Draft-Token header"
        })
        .to_string();
        send_response(&mut stream, 403, "application/json", err_json.as_bytes());
        return;
    }

    if (method == "GET" || method == "HEAD") && (path_part == "/" || path_part == "/index.html") {
        let html = render_dashboard_html(&ctx.repo_root, &ctx.ui_token);
        send_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            if method == "HEAD" {
                &[]
            } else {
                html.as_bytes()
            },
        );
    } else if method == "GET" && path_part == "/api/state" {
        let state_json = get_repository_state_json(&ctx.repo_root);
        send_response(&mut stream, 200, "application/json", state_json.as_bytes());
    } else if method == "GET" && path_part == "/api/tree" {
        let rel_path = req.query_param("path").unwrap_or_default();
        match get_tree_json(&ctx.canonical_root, &rel_path) {
            Ok(tree_json) => {
                send_response(&mut stream, 200, "application/json", tree_json.as_bytes());
            }
            Err(msg) => {
                let err_json = serde_json::json!({ "error": msg }).to_string();
                send_response(&mut stream, 403, "application/json", err_json.as_bytes());
            }
        }
    } else if method == "GET" && path_part == "/api/blob" {
        let rel_path = req.query_param("path").unwrap_or_default();
        let (status, blob_json) = get_blob_json(&ctx.canonical_root, &rel_path);
        send_response(
            &mut stream,
            status,
            "application/json",
            blob_json.as_bytes(),
        );
    } else if method == "GET" && path_part == "/api/commits" {
        let commits_json = get_commits_json(&ctx.exe_path, &ctx.repo_root);
        send_response(
            &mut stream,
            200,
            "application/json",
            commits_json.as_bytes(),
        );
    } else if method == "GET" && path_part == "/api/commit" {
        let hash = req.query_param("hash").unwrap_or_default();
        let (status, commit_json) = get_commit_diff_json(&ctx.exe_path, &ctx.repo_root, &hash);
        send_response(
            &mut stream,
            status,
            "application/json",
            commit_json.as_bytes(),
        );
    } else if method == "GET" && path_part == "/api/diff" {
        let base = req.query_param("base").unwrap_or_default();
        let target = req.query_param("target").unwrap_or_default();
        let (status, diff_json) = get_diff_json(&ctx.exe_path, &ctx.repo_root, &base, &target);
        send_response(
            &mut stream,
            status,
            "application/json",
            diff_json.as_bytes(),
        );
    } else if method == "GET" && path_part == "/api/radar" {
        let radar_json = get_radar_json(&ctx.exe_path, &ctx.repo_root);
        send_response(&mut stream, 200, "application/json", radar_json.as_bytes());
    } else if method == "GET" && path_part == "/api/timeline" {
        let fmt = req
            .query_param("format")
            .unwrap_or_else(|| "json".to_string());
        let dim_filter = req.query_param("dimension").filter(|s| !s.is_empty());
        let timeline_res = get_timeline_output(&ctx.repo_root, &fmt, dim_filter.as_deref());
        let mime = if fmt == "svg" {
            "image/svg+xml"
        } else if fmt == "ascii" || fmt == "ancestry" || fmt == "text" {
            "text/plain; charset=utf-8"
        } else {
            "application/json"
        };
        send_response(&mut stream, 200, mime, timeline_res.as_bytes());
    } else if (method == "GET" || method == "HEAD")
        && (path_part == "/install.sh" || path_part == "/install")
    {
        let install_script = include_str!("../../../../scripts/install.sh");
        send_response(
            &mut stream,
            200,
            "text/plain; charset=utf-8",
            if method == "HEAD" {
                &[]
            } else {
                install_script.as_bytes()
            },
        );
    } else if (method == "GET" || method == "HEAD") && is_allowed_asset_request(path_part) {
        serve_static_asset(&mut stream, method, path_part, &ctx.canonical_root);
    } else if method == "GET" && path_part == "/api/health" {
        let health_json = serde_json::json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "active_dimension": get_active_dimension(&ctx.repo_root),
            "repository": ctx.repo_root.to_string_lossy()
        })
        .to_string();
        send_response(&mut stream, 200, "application/json", health_json.as_bytes());
    } else if method == "GET" && path_part == "/api/bundle" {
        serve_bundle(&mut stream, &ctx.exe_path, &ctx.repo_root);
    } else if method == "POST" && path_part == "/api/exec" {
        let content_type = req
            .headers
            .get("content-type")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !content_type.starts_with("application/json") {
            let err_json = serde_json::json!({
                "error": "Content-Type must be application/json"
            })
            .to_string();
            send_response(&mut stream, 415, "application/json", err_json.as_bytes());
            return;
        }

        let parsed: serde_json::Value = match req.json() {
            Ok(v) => v,
            Err(e) => {
                let err_json = serde_json::json!({ "error": e }).to_string();
                send_response(&mut stream, 400, "application/json", err_json.as_bytes());
                return;
            }
        };

        let cmd_to_run = match parsed.get("command").and_then(|v| v.as_str()) {
            Some(c) if !c.trim().is_empty() => c.to_string(),
            _ => {
                let err_json = serde_json::json!({
                    "error": "Missing or empty 'command' field"
                })
                .to_string();
                send_response(&mut stream, 400, "application/json", err_json.as_bytes());
                return;
            }
        };

        match validate_and_parse_exec_command(&cmd_to_run) {
            Ok(args) => {
                let result = execute_dft_args(&ctx.exe_path, &ctx.repo_root, &args, &cmd_to_run);
                let resp_json = serde_json::to_string(&result).unwrap_or_else(|_| "{}".into());
                send_response(&mut stream, 200, "application/json", resp_json.as_bytes());
            }
            Err(reason) => {
                let denied = CommandResult {
                    command: cmd_to_run,
                    stdout: String::new(),
                    stderr: format!("Blocked by UI security policy: {}", reason),
                    exit_code: 126,
                    success: false,
                };
                let resp_json = serde_json::to_string(&denied).unwrap_or_else(|_| "{}".into());
                send_response(&mut stream, 403, "application/json", resp_json.as_bytes());
            }
        }
    } else {
        send_response(&mut stream, 404, "text/plain; charset=utf-8", b"Not Found");
    }
}

fn is_allowed_image_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "svg" | "webp" | "gif")
    )
}

fn is_allowed_asset_request(path_part: &str) -> bool {
    let lower = path_part.to_ascii_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".svg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

fn safe_resolve_ui_path(
    canonical_root: &Path,
    rel_path: &str,
    allow_root: bool,
) -> Result<(String, PathBuf), String> {
    if rel_path.contains('\0') || rel_path.contains('\\') {
        return Err("Invalid path characters".into());
    }

    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed == "." {
        if allow_root {
            return Ok((String::new(), canonical_root.to_path_buf()));
        }
        return Err("Empty path".into());
    }

    if trimmed.starts_with('/') {
        return Err("Absolute paths are not allowed".into());
    }

    let p = Path::new(trimmed);
    let mut segments: Vec<String> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(os_seg) => {
                let seg = os_seg
                    .to_str()
                    .ok_or_else(|| "Invalid UTF-8 path segment".to_string())?;
                if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
                    return Err("Invalid path segment".into());
                }
                if daft_core::path_safety::is_reserved_vcs_component(seg) {
                    return Err("Access to VCS metadata directories is forbidden".into());
                }
                segments.push(seg.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("Path traversal is not allowed".into());
            }
        }
    }

    if segments.is_empty() {
        if allow_root {
            return Ok((String::new(), canonical_root.to_path_buf()));
        }
        return Err("Empty path".into());
    }

    let mut candidate = canonical_root.to_path_buf();
    for seg in &segments {
        candidate.push(seg);
    }

    let canonical_target =
        fs::canonicalize(&candidate).map_err(|_| "Path not found".to_string())?;
    if !canonical_target.starts_with(canonical_root) {
        return Err("Path escapes repository root".into());
    }

    // Re-check canonical relative components to prevent symlinks pointing into .dft/.git
    if let Ok(canon_rel) = canonical_target.strip_prefix(canonical_root) {
        for comp in canon_rel.components() {
            if let Component::Normal(os_seg) = comp {
                if let Some(seg) = os_seg.to_str() {
                    if daft_core::path_safety::is_reserved_vcs_component(seg) {
                        return Err("Access to VCS metadata directories is forbidden".into());
                    }
                }
            }
        }
    }

    Ok((segments.join("/"), canonical_target))
}

fn serve_static_asset(
    stream: &mut TcpStream,
    method: &str,
    path_part: &str,
    canonical_root: &Path,
) {
    let clean_path = path_part.trim_start_matches('/');
    let mut resolved = safe_resolve_ui_path(canonical_root, clean_path, false).ok();

    if resolved.is_none() && clean_path.starts_with("assets/") {
        let docs_candidate = format!("docs/{}", clean_path);
        resolved = safe_resolve_ui_path(canonical_root, &docs_candidate, false).ok();
    }

    if resolved.is_none()
        && (clean_path.contains("draft_multiverse_3d") || clean_path.contains("daft_multiverse_3d"))
    {
        resolved =
            safe_resolve_ui_path(canonical_root, "docs/assets/draft_multiverse_3d.jpg", false)
                .ok()
                .or_else(|| {
                    safe_resolve_ui_path(
                        canonical_root,
                        "docs/assets/daft_multiverse_3d.jpg",
                        false,
                    )
                    .ok()
                });
    }

    if let Some((_, candidate)) = resolved {
        if candidate.is_file() && is_allowed_image_ext(&candidate) {
            if let Ok(meta) = fs::metadata(&candidate) {
                if meta.len() <= MAX_ASSET_BYTES {
                    if let Ok(bytes) = fs::read(&candidate) {
                        let mime = match candidate
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .as_deref()
                        {
                            Some("svg") => "image/svg+xml",
                            Some("png") => "image/png",
                            Some("webp") => "image/webp",
                            Some("gif") => "image/gif",
                            _ => "image/jpeg",
                        };
                        send_response(
                            stream,
                            200,
                            mime,
                            if method == "HEAD" { &[] } else { &bytes },
                        );
                        return;
                    }
                }
            }
        }
    }

    send_response(stream, 404, "text/plain; charset=utf-8", b"Asset Not Found");
}

fn serve_bundle(stream: &mut TcpStream, exe_path: &Path, repo_root: &Path) {
    let tmp = match tempfile::NamedTempFile::new() {
        Ok(t) => t,
        Err(e) => {
            let msg = format!("Failed to allocate temporary bundle file: {}", e);
            send_response(stream, 500, "text/plain; charset=utf-8", msg.as_bytes());
            return;
        }
    };
    let path_str = tmp.path().to_string_lossy().to_string();
    let args = vec!["bundle".to_string(), "create".to_string(), path_str];
    let res = execute_dft_args(exe_path, repo_root, &args, "bundle create <tmp>");
    if res.success {
        if let Ok(bytes) = fs::read(tmp.path()) {
            send_response_with_extra_headers(
                stream,
                200,
                "application/octet-stream",
                "Content-Disposition: attachment; filename=\"repository.bundle\"\r\n",
                &bytes,
            );
            return;
        }
    }
    send_response(
        stream,
        500,
        "text/plain; charset=utf-8",
        res.stderr.as_bytes(),
    );
}

fn send_response(stream: &mut TcpStream, status_code: u16, content_type: &str, body: &[u8]) {
    send_response_with_extra_headers(stream, status_code, content_type, "", body);
}

fn send_response_with_extra_headers(
    stream: &mut TcpStream,
    status_code: u16,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let status_text = match status_code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nCache-Control: no-store\r\n{}Connection: close\r\n\r\n",
        status_code,
        status_text,
        content_type,
        body.len(),
        extra_headers
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[derive(serde::Serialize)]
struct CommandResult {
    command: String,
    stdout: String,
    stderr: String,
    exit_code: i32,
    success: bool,
}

fn parse_command_args(cmd_str: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in cmd_str.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => {
                escaped = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
            }
            '"' if !in_single => {
                in_double = !in_double;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => {
                current.push(c);
            }
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

fn validate_and_parse_exec_command(cmd_str: &str) -> Result<Vec<String>, String> {
    if cmd_str.len() > 4096 {
        return Err("Command exceeds maximum length".into());
    }
    if cmd_str.contains('\0') {
        return Err("Command contains forbidden NUL byte".into());
    }

    let mut parts = parse_command_args(cmd_str);
    if parts
        .first()
        .map(|s| s == "draft" || s == "dft" || s == "drf")
        .unwrap_or(false)
    {
        parts.remove(0);
    }

    if parts.is_empty() {
        return Err("Empty command".into());
    }
    if parts.len() > 64 {
        return Err("Too many command arguments".into());
    }

    // Locate subcommand after any safe global flags
    let mut subcmd_idx = 0usize;
    while subcmd_idx < parts.len() {
        let tok = parts[subcmd_idx].as_str();
        if matches!(tok, "-v" | "--verbose" | "-q" | "--quiet" | "--json") {
            subcmd_idx += 1;
        } else if tok.starts_with('-') {
            return Err(format!("Disallowed top-level flag '{}'", tok));
        } else {
            break;
        }
    }

    let subcmd = parts
        .get(subcmd_idx)
        .map(|s| s.as_str())
        .ok_or_else(|| "Missing subcommand".to_string())?;
    let sub_args = &parts[subcmd_idx + 1..];

    let allowed = matches!(
        subcmd,
        "status"
            | "st"
            | "log"
            | "l"
            | "diff"
            | "di"
            | "show"
            | "branch"
            | "br"
            | "tag"
            | "dimension"
            | "dim"
            | "dims"
            | "radar"
            | "scan"
            | "foresee"
            | "predict"
            | "entropy"
            | "overlap"
            | "territory"
            | "claim"
            | "yield"
            | "fence"
            | "agent"
            | "heartbeat"
            | "entangle"
            | "cronos"
            | "snapshot"
            | "add"
            | "commit"
            | "ci"
            | "timeline"
            | "observe"
            | "fsck"
            | "count-objects"
            | "shortlog"
            | "describe"
            | "grep"
            | "blame"
            | "reflog"
            | "collapse"
            | "converge"
            | "cascade"
            | "weave"
            | "splice"
            | "compat"
            | "remote"
    );

    if !allowed {
        return Err(format!(
            "Subcommand '{}' is not permitted via Web UI",
            subcmd
        ));
    }

    match subcmd {
        "dimension" | "dim" | "dims" => {
            if let Some(action) = sub_args.iter().find(|a| !a.starts_with('-')) {
                if matches!(action.as_str(), "destroy" | "delete" | "rm") {
                    return Err("Destructive dimension removal is disabled via Web UI".into());
                }
            }
        }
        "cronos" => {
            let action = sub_args.first().map(|s| s.as_str()).unwrap_or("status");
            if !matches!(
                action,
                "start"
                    | "stop"
                    | "status"
                    | "log"
                    | "pause"
                    | "resume"
                    | "config"
                    | "wal"
                    | "sync"
            ) {
                return Err(format!(
                    "Cronos subcommand '{}' is not permitted via Web UI",
                    action
                ));
            }
        }
        "radar" | "scan" if sub_args.iter().any(|a| a == "--watch") => {
            return Err("'radar --watch' cannot be run via synchronous Web UI exec".into());
        }
        "snapshot" => {
            if let Some(action) = sub_args.iter().find(|a| !a.starts_with('-')) {
                if matches!(action.as_str(), "delete" | "restore") {
                    return Err(format!("'snapshot {}' is disabled via Web UI", action));
                }
            }
        }
        "branch" | "br"
            if sub_args
                .iter()
                .any(|a| a == "-d" || a == "--delete" || a == "-D") =>
        {
            return Err("Branch deletion is disabled via Web UI".into());
        }
        "tag" if sub_args.iter().any(|a| a == "-d" || a == "--delete") => {
            return Err("Tag deletion is disabled via Web UI".into());
        }
        "remote"
            if !sub_args
                .iter()
                .all(|a| a == "-v" || a == "--verbose" || a == "--json") =>
        {
            return Err("Only read-only 'remote' listing is permitted via Web UI".into());
        }
        _ => {}
    }

    Ok(parts)
}

fn validate_safe_cli_arg(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("Missing {}", label));
    }
    if value.starts_with('-') {
        return Err(format!("Invalid {}: leading '-' is not allowed", label));
    }
    if value.len() > 256
        || value
            .chars()
            .any(|c| c == '\0' || c.is_control() || c.is_whitespace())
    {
        return Err(format!("Invalid {} characters", label));
    }
    Ok(())
}

fn execute_dft_args(
    exe_path: &Path,
    repo_root: &Path,
    args: &[String],
    display_cmd: &str,
) -> CommandResult {
    let output = Command::new(exe_path)
        .args(args)
        .current_dir(repo_root)
        .output();

    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let exit_code = out.status.code().unwrap_or(1);
            CommandResult {
                command: display_cmd.to_string(),
                stdout,
                stderr,
                exit_code,
                success: out.status.success(),
            }
        }
        Err(e) => CommandResult {
            command: display_cmd.to_string(),
            stdout: String::new(),
            stderr: format!("Failed to spawn command: {}", e),
            exit_code: 127,
            success: false,
        },
    }
}

fn get_tree_json(canonical_root: &Path, rel_path: &str) -> Result<String, String> {
    let (clean_rel, target_dir) = safe_resolve_ui_path(canonical_root, rel_path, true)?;
    if !target_dir.is_dir() {
        return Err("Target path is not a directory".into());
    }

    let ignore = DaftIgnore::load_from_workdir(canonical_root);
    let mut entries = Vec::new();

    if let Ok(dir_entries) = fs::read_dir(&target_dir) {
        for entry in dir_entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if daft_core::path_safety::is_reserved_vcs_component(&file_name) {
                continue;
            }
            let entry_path = entry.path();
            // Reject symlinks escaping canonical_root
            let Ok(canon_entry) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canon_entry.starts_with(canonical_root) {
                continue;
            }

            let file_type = entry.file_type();
            let is_dir = file_type.as_ref().map(|t| t.is_dir()).unwrap_or(false);
            let item_rel = if clean_rel.is_empty() {
                file_name.clone()
            } else {
                format!("{}/{}", clean_rel.trim_end_matches('/'), file_name)
            };

            if ignore.should_prune_dir(&file_name)
                || ignore.is_ignored(&item_rel, is_dir)
                || (is_dir && DaftIgnore::is_venv_or_self_ignored_dir(&entry_path))
            {
                continue;
            }

            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);

            entries.push(serde_json::json!({
                "name": file_name,
                "path": item_rel,
                "is_dir": is_dir,
                "size": size,
            }));
        }
    }

    entries.sort_by(|a, b| {
        let a_dir = a.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false);
        if a_dir == b_dir {
            let a_name = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let b_name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            a_name.cmp(b_name)
        } else if a_dir {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    });

    Ok(serde_json::json!({
        "current_path": clean_rel,
        "entries": entries,
    })
    .to_string())
}

fn get_blob_json(canonical_root: &Path, rel_path: &str) -> (u16, String) {
    let (clean_path, full_path) = match safe_resolve_ui_path(canonical_root, rel_path, false) {
        Ok(res) => res,
        Err(msg) => {
            let status = if msg == "Path not found" { 404 } else { 403 };
            return (status, serde_json::json!({ "error": msg }).to_string());
        }
    };

    if !full_path.is_file() {
        return (
            404,
            serde_json::json!({ "error": "File not found" }).to_string(),
        );
    }

    if let Ok(meta) = fs::metadata(&full_path) {
        if meta.len() > MAX_BLOB_BYTES {
            return (
                413,
                serde_json::json!({
                    "path": clean_path,
                    "error": "File exceeds maximum preview size (16 MiB)"
                })
                .to_string(),
            );
        }
    }

    match fs::read_to_string(&full_path) {
        Ok(content) => {
            let lines = content.lines().count();
            let size = content.len();
            (
                200,
                serde_json::json!({
                    "path": clean_path,
                    "size": size,
                    "lines": lines,
                    "content": content,
                })
                .to_string(),
            )
        }
        Err(_) => (
            200,
            serde_json::json!({
                "path": clean_path,
                "binary": true,
                "error": "Binary file format not previewable as text"
            })
            .to_string(),
        ),
    }
}

fn get_commits_json(exe_path: &Path, repo_root: &Path) -> String {
    let args = vec!["log".to_string()];
    let res = execute_dft_args(exe_path, repo_root, &args, "log");
    let mut commits = Vec::new();

    let mut current_commit: Option<serde_json::Map<String, serde_json::Value>> = None;
    let mut msg_lines = Vec::new();

    for line in res.stdout.lines() {
        if line.starts_with("commit ") {
            if let Some(mut map) = current_commit.take() {
                map.insert("message".into(), msg_lines.join("\n").trim().into());
                commits.push(serde_json::Value::Object(map));
                msg_lines.clear();
            }
            let hash = line.trim_start_matches("commit ").trim().to_string();
            let mut map = serde_json::Map::new();
            map.insert("hash".into(), hash.into());
            current_commit = Some(map);
        } else if let Some(ref mut map) = current_commit {
            if line.starts_with("Author:") {
                let author = line.trim_start_matches("Author:").trim().to_string();
                map.insert("author".into(), author.into());
            } else if line.starts_with("Date:") {
                let date = line.trim_start_matches("Date:").trim().to_string();
                map.insert("date".into(), date.into());
            } else if line.starts_with("    ") {
                msg_lines.push(line.trim().to_string());
            }
        }
    }

    if let Some(mut map) = current_commit.take() {
        map.insert("message".into(), msg_lines.join("\n").trim().into());
        commits.push(serde_json::Value::Object(map));
    }

    serde_json::json!({
        "commits": commits
    })
    .to_string()
}

fn get_commit_diff_json(exe_path: &Path, repo_root: &Path, hash: &str) -> (u16, String) {
    if let Err(err) = validate_safe_cli_arg(hash, "commit hash") {
        return (
            400,
            serde_json::json!({
                "hash": hash,
                "output": "",
                "error": err,
                "success": false
            })
            .to_string(),
        );
    }

    let args = vec!["show".to_string(), hash.to_string()];
    let show_res = execute_dft_args(exe_path, repo_root, &args, &format!("show {}", hash));
    (
        200,
        serde_json::json!({
            "hash": hash,
            "output": show_res.stdout,
            "error": show_res.stderr,
            "success": show_res.success
        })
        .to_string(),
    )
}

fn get_diff_json(exe_path: &Path, repo_root: &Path, base: &str, target: &str) -> (u16, String) {
    let mut args = vec!["diff".to_string()];
    if !base.is_empty() {
        if let Err(err) = validate_safe_cli_arg(base, "base revision") {
            return (
                400,
                serde_json::json!({
                    "diff": "",
                    "error": err,
                    "success": false
                })
                .to_string(),
            );
        }
        args.push(base.to_string());
    }
    if !target.is_empty() {
        if let Err(err) = validate_safe_cli_arg(target, "target revision") {
            return (
                400,
                serde_json::json!({
                    "diff": "",
                    "error": err,
                    "success": false
                })
                .to_string(),
            );
        }
        args.push(target.to_string());
    }

    let display = args.join(" ");
    let diff_res = execute_dft_args(exe_path, repo_root, &args, &display);
    (
        200,
        serde_json::json!({
            "diff": diff_res.stdout,
            "error": diff_res.stderr,
            "success": diff_res.success
        })
        .to_string(),
    )
}

fn get_radar_json(exe_path: &Path, repo_root: &Path) -> String {
    let radar_res = execute_dft_args(
        exe_path,
        repo_root,
        &["radar".to_string(), "--hot".to_string()],
        "radar --hot",
    );
    let entropy_res = execute_dft_args(exe_path, repo_root, &["entropy".to_string()], "entropy");

    let cur_dim = get_active_dimension(repo_root);
    let peer_dim =
        if cur_dim != "mainline" && daft_dimension::validate_dimension_name(&cur_dim).is_ok() {
            Some(cur_dim)
        } else {
            fs::read_dir(repo_root.join(".dft").join("dimensions"))
                .ok()
                .and_then(|entries| {
                    entries
                        .flatten()
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .find(|name| {
                            name != "mainline"
                                && !name.starts_with('-')
                                && daft_dimension::validate_dimension_name(name).is_ok()
                        })
                })
        };

    let (foresee_out, overlap_out) = if let Some(dim) = peer_dim {
        let f_args = vec!["foresee".to_string(), dim.clone(), "mainline".to_string()];
        let o_args = vec!["overlap".to_string(), dim.clone(), "mainline".to_string()];
        let f = execute_dft_args(
            exe_path,
            repo_root,
            &f_args,
            &format!("foresee {} mainline", dim),
        );
        let o = execute_dft_args(
            exe_path,
            repo_root,
            &o_args,
            &format!("overlap {} mainline", dim),
        );
        (f.stdout, o.stdout)
    } else {
        (
            "Single dimension (mainline) active — no cross-dimension conflicts.".to_string(),
            "Single dimension (mainline) active — 0 overlapping files.".to_string(),
        )
    };

    serde_json::json!({
        "radar": radar_res.stdout,
        "foresee": foresee_out,
        "overlap": overlap_out,
        "entropy": entropy_res.stdout
    })
    .to_string()
}

fn count_git_bridge_entries(dft_dir: &Path) -> usize {
    let path = dft_dir.join("git_map");
    let Ok(meta) = fs::metadata(&path) else {
        return 0;
    };
    if meta.len() == 0 || meta.len() > MAX_GIT_MAP_BYTES {
        return 0;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return 0;
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| {
            v.get("dft_to_git")
                .and_then(|m| m.as_object())
                .map(|o| o.len())
        })
        .unwrap_or(0)
}

fn get_repository_state_json(repo_root: &Path) -> String {
    let dft_dir = repo_root.join(".dft");
    let cur_dim = get_active_dimension(repo_root);

    let mut dims: Vec<serde_json::Value> = Vec::new();
    let dim_dir = dft_dir.join("dimensions");
    dims.push(serde_json::json!({
        "name": "mainline",
        "branch": "main",
        "is_active": cur_dim == "mainline",
        "type": "root_multiverse"
    }));

    if dim_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&dim_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name == "mainline" {
                        continue;
                    }
                    let meta_file = entry.path().join("meta.json");
                    let branch = if meta_file.exists() {
                        fs::read_to_string(meta_file)
                            .ok()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .and_then(|v| {
                                v.get("branch")
                                    .and_then(|b| b.as_str())
                                    .map(|s| s.to_string())
                            })
                            .unwrap_or_else(|| name.clone())
                    } else {
                        name.clone()
                    };

                    dims.push(serde_json::json!({
                        "name": name,
                        "branch": branch,
                        "is_active": cur_dim == name,
                        "type": "parallel_dimension"
                    }));
                }
            }
        }
    }

    let mut agents: Vec<serde_json::Value> = Vec::new();
    let agents_dir = dft_dir.join("agents");
    if agents_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&agents_dir) {
            for entry in entries.flatten() {
                if entry
                    .path()
                    .extension()
                    .map(|e| e == "json")
                    .unwrap_or(false)
                {
                    if let Ok(content) = fs::read_to_string(entry.path()) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                            agents.push(val);
                        }
                    }
                }
            }
        }
    }

    let claims: serde_json::Value =
        fs::read_to_string(dft_dir.join("territory").join("claims.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
    let fences: serde_json::Value =
        fs::read_to_string(dft_dir.join("territory").join("fences.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!([]));

    let remotes: serde_json::Value = fs::read_to_string(dft_dir.join("remotes.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let entanglements: serde_json::Value =
        fs::read_to_string(dft_dir.join("entangle").join("rules.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!([]));

    let mut snapshots: Vec<serde_json::Value> = Vec::new();
    let snaps_dir = dft_dir.join("snapshots");
    if snaps_dir.is_dir() {
        if let Ok(dim_entries) = fs::read_dir(&snaps_dir) {
            for d_entry in dim_entries.flatten() {
                if d_entry.path().is_dir() {
                    if let Ok(files) = fs::read_dir(d_entry.path()) {
                        for f in files.flatten() {
                            if f.path().extension().is_some_and(|e| e == "json") {
                                if let Ok(c) = fs::read_to_string(f.path()) {
                                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&c) {
                                        snapshots.push(val);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let git_bridge_entries = count_git_bridge_entries(&dft_dir);

    let cronos_running = Repository::discover(repo_root)
        .ok()
        .map(|r| daft_sync::CronosDaemon::new(Arc::new(r)).is_running())
        .unwrap_or(false);

    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "repository": repo_root.to_string_lossy(),
        "active_dimension": cur_dim,
        "dimensions": dims,
        "agents": agents,
        "territory": {
            "claims": claims,
            "fences": fences
        },
        "remotes": remotes,
        "entanglements": entanglements,
        "snapshots": snapshots,
        "git_bridge_entries": git_bridge_entries,
        "cronos": {
            "running": cronos_running,
            "strategy": "3-way recursive convergence"
        }
    })
    .to_string()
}

fn safe_json_for_script<T: serde::Serialize>(val: &T) -> String {
    let raw = serde_json::to_string(val).unwrap_or_else(|_| "\"\"".to_string());
    raw.replace("</", "<\\/")
        .replace("<!--", "<\\!--")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn render_dashboard_html(repo_root: &Path, ui_token: &str) -> String {
    let cur_dim = get_active_dimension(repo_root);
    let readme_path = repo_root.join("README.md");
    let readme_content = match fs::metadata(&readme_path) {
        Ok(m) if m.is_file() && m.len() <= MAX_README_BYTES => {
            fs::read_to_string(&readme_path).unwrap_or_default()
        }
        _ => String::new(),
    };
    let escaped_readme = safe_json_for_script(&readme_content);
    let escaped_dim = safe_json_for_script(&cur_dim);
    let escaped_token = safe_json_for_script(&ui_token);
    let template = include_str!("dashboard.html");
    template
        .replace("__ACTIVE_DIM_JSON__", &escaped_dim)
        .replace("__UI_TOKEN_JSON__", &escaped_token)
        .replace("__VERSION__", env!("CARGO_PKG_VERSION"))
        .replace("__README_JSON__", &escaped_readme)
}

fn get_timeline_output(repo_root: &Path, fmt: &str, dim: Option<&str>) -> String {
    use crate::commands::layer2::timeline::{
        render_ancestry_tree, render_dot, render_json, render_single_dimension, render_svg,
        render_terminal_graph, TimelineGraphBuilder,
    };

    let repo = match Repository::discover(repo_root) {
        Ok(r) => Arc::new(r),
        Err(e) => return serde_json::json!({ "error": e.to_string() }).to_string(),
    };

    let graph = match TimelineGraphBuilder::build(&repo, dim) {
        Ok(g) => g,
        Err(e) => return serde_json::json!({ "error": e.to_string() }).to_string(),
    };

    match fmt {
        "svg" => render_svg(&graph),
        "ascii" | "text" => {
            if let Some(target) = dim {
                render_single_dimension(&graph, target)
            } else {
                render_terminal_graph(&graph)
            }
        }
        "ancestry" => render_ancestry_tree(&graph),
        "dot" => render_dot(&graph),
        _ => render_json(&graph)
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string()),
    }
}
