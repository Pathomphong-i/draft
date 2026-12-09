//! Pure-Rust HTTP/1.1 Wire Protocol & Transport for Draft ('dft') Remote Sync & Server.

use crate::error::CliError;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_TOTAL_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
const MAX_CLIENT_BODY_BYTES: usize = 256 * 1024 * 1024;
const READ_CHUNK_BUF_SIZE: usize = 16 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WireObject {
    pub oid: String,
    pub object_type: String,
    pub data_hex: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HasObjectsRequest {
    pub oids: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HasObjectsResponse {
    pub missing: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct FetchPackRequest {
    pub have: Vec<String>,
    #[serde(default)]
    pub wants: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct FetchPackResponse {
    pub head: String,
    pub default_branch: String,
    pub refs: BTreeMap<String, String>,
    pub objects: Vec<WireObject>,
    #[serde(default)]
    pub territory: Option<serde_json::Value>,
    #[serde(default)]
    pub agents: Vec<serde_json::Value>,
    #[serde(default)]
    pub entanglements: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PushPackRequest {
    pub branch: String,
    pub commit_id: String,
    #[serde(default)]
    pub refs: BTreeMap<String, String>,
    pub objects: Vec<WireObject>,
    #[serde(default)]
    pub territory: Option<serde_json::Value>,
    #[serde(default)]
    pub agents: Vec<serde_json::Value>,
    #[serde(default)]
    pub entanglements: Vec<serde_json::Value>,
    #[serde(default)]
    pub pusher: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PushPackResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub updated_refs: Vec<String>,
    #[serde(default)]
    pub objects_received: usize,
    #[serde(default)]
    pub web_url: Option<String>,
    #[serde(default)]
    pub compare_url: Option<String>,
}

pub fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Normalizes a Draft remote URL into `<scheme>://<host>[:<port>]/<owner>/<repo>` (without trailing `/` or `.dft`).
pub fn normalize_repo_http_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed
        .strip_suffix(".dft")
        .or_else(|| trimmed.strip_suffix(".git"))
        .unwrap_or(trimmed);
    trimmed.to_string()
}

/// Extracts repository directory name from URL or local path.
pub fn extract_repo_name(raw: &str) -> String {
    let clean = raw
        .trim()
        .trim_end_matches('/')
        .strip_suffix(".dft")
        .or_else(|| raw.trim().trim_end_matches('/').strip_suffix(".git"))
        .unwrap_or_else(|| raw.trim().trim_end_matches('/'));
    clean
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("cloned_repo")
        .to_string()
}

#[derive(Debug, Clone)]
pub struct ParsedHttpUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub userinfo: Option<String>,
}

/// Strips embedded `userinfo@` credentials from `http://` or `https://` URLs
/// before displaying, logging, or persisting them.
pub fn sanitize_url_for_display(raw: &str) -> String {
    let trimmed = raw.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        ("http://", r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        ("https://", r)
    } else {
        return trimmed.to_string();
    };
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let hostport = match authority.rfind('@') {
        Some(idx) => &authority[idx + 1..],
        None => authority,
    };
    format!("{}{}{}", scheme, hostport, tail)
}

fn reject_header_control_chars(label: &str, value: &str) -> Result<(), CliError> {
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        return Err(CliError::General(format!(
            "Invalid control characters (CR/LF/NUL) in HTTP {}",
            label
        )));
    }
    Ok(())
}

pub fn parse_http_url(url: &str) -> Result<ParsedHttpUrl, CliError> {
    reject_header_control_chars("URL", url)?;
    let (scheme, rest) = if let Some(r) = url.strip_prefix("http://") {
        ("http".to_string(), r)
    } else if let Some(r) = url.strip_prefix("https://") {
        ("https".to_string(), r)
    } else {
        return Err(CliError::General(format!(
            "Unsupported URL scheme: {}",
            sanitize_url_for_display(url)
        )));
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };

    let (userinfo, hostport) = match authority.rfind('@') {
        Some(idx) => (Some(authority[..idx].to_string()), &authority[idx + 1..]),
        None => (None, authority),
    };

    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if hostport.starts_with('[') {
        // IPv6 literal
        if let Some(end_bracket) = hostport.find(']') {
            let h = &hostport[1..end_bracket];
            let remainder = &hostport[end_bracket + 1..];
            let p = if remainder.is_empty() {
                default_port
            } else if let Some(p_str) = remainder.strip_prefix(':') {
                p_str.parse::<u16>().map_err(|_| {
                    CliError::General(format!(
                        "Invalid port '{}' in URL '{}'",
                        p_str,
                        sanitize_url_for_display(url)
                    ))
                })?
            } else {
                return Err(CliError::General(format!(
                    "Malformed IPv6 host in URL: {}",
                    sanitize_url_for_display(url)
                )));
            };
            (h.to_string(), p)
        } else {
            return Err(CliError::General(format!(
                "Malformed IPv6 host in URL: {}",
                sanitize_url_for_display(url)
            )));
        }
    } else if let Some((h, p_str)) = hostport.rsplit_once(':') {
        let p = p_str.parse::<u16>().map_err(|_| {
            CliError::General(format!(
                "Invalid port '{}' in URL '{}'",
                p_str,
                sanitize_url_for_display(url)
            ))
        })?;
        (h.to_string(), p)
    } else {
        (hostport.to_string(), default_port)
    };

    if host.is_empty()
        || host
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(CliError::General(format!(
            "Invalid host in URL: {}",
            sanitize_url_for_display(url)
        )));
    }
    if path
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(CliError::General(format!(
            "Invalid characters in URL path: {}",
            sanitize_url_for_display(url)
        )));
    }
    reject_header_control_chars("host", &host)?;
    reject_header_control_chars("path", &path)?;

    Ok(ParsedHttpUrl {
        scheme,
        host,
        port,
        path,
        userinfo,
    })
}

/// Resolves optional CLI auth header from URL credentials, env vars, or local dft.toml.
pub fn resolve_auth_header(parsed: &ParsedHttpUrl, dft_dir: Option<&Path>) -> Option<String> {
    if let Some(ref ui) = parsed.userinfo {
        if !ui.contains(':') && ui.starts_with("dft_pat_") {
            return Some(format!("Bearer {}", ui));
        }
        return Some(format!("Basic {}", base64_encode(ui.as_bytes())));
    }
    if let Ok(tok) = env::var("DFT_TOKEN").or_else(|_| env::var("DRAFT_TOKEN")) {
        if !tok.trim().is_empty() {
            return Some(format!("Bearer {}", tok.trim()));
        }
    }
    if let Some(dir) = dft_dir {
        if let Ok(cfg) = std::fs::read_to_string(dir.join("dft.toml")) {
            if let Ok(val) = toml::from_str::<toml::Value>(&cfg) {
                if let Some(tok) = val
                    .get("credential")
                    .and_then(|c| c.get("token"))
                    .and_then(|t| t.as_str())
                {
                    if !tok.trim().is_empty() {
                        return Some(format!("Bearer {}", tok.trim()));
                    }
                }
            }
        }
    }
    None
}

pub fn http_post_json<Req: Serialize, Resp: DeserializeOwned>(
    url: &str,
    payload: &Req,
    dft_dir: Option<&Path>,
) -> Result<Resp, CliError> {
    let body_bytes = serde_json::to_vec(payload)
        .map_err(|e| CliError::General(format!("Failed to serialize wire request: {}", e)))?;
    let parsed = parse_http_url(url)?;
    let auth = resolve_auth_header(&parsed, dft_dir);
    let safe_url = sanitize_url_for_display(url);

    let (status, resp_bytes) = if parsed.scheme == "https" {
        curl_request("POST", url, auth.as_deref(), Some(&body_bytes))?
    } else {
        tcp_http_request(&parsed, "POST", auth.as_deref(), Some(&body_bytes))?
    };

    if !(200..300).contains(&status) {
        let msg = String::from_utf8_lossy(&resp_bytes);
        return Err(CliError::General(format!(
            "Remote HTTP {} error from {}: {}",
            status,
            safe_url,
            msg.trim()
        )));
    }

    serde_json::from_slice(&resp_bytes).map_err(|e| {
        CliError::General(format!(
            "Invalid JSON response from {} ({}): {}",
            safe_url,
            e,
            String::from_utf8_lossy(&resp_bytes[..resp_bytes.len().min(200)])
        ))
    })
}

fn curl_config_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

fn curl_request(
    method: &str,
    url: &str,
    auth: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), CliError> {
    reject_header_control_chars("method", method)?;
    reject_header_control_chars("URL", url)?;
    if let Some(a) = auth {
        reject_header_control_chars("Authorization header", a)?;
    }

    // Never pass embedded userinfo or Authorization headers on curl's argv (visible in `ps aux`).
    let clean_url = sanitize_url_for_display(url);
    let mut cfg = String::new();
    cfg.push_str(&format!("url = \"{}\"\n", curl_config_escape(&clean_url)));
    cfg.push_str("header = \"Content-Type: application/json\"\n");
    if let Some(a) = auth {
        cfg.push_str(&format!(
            "header = \"Authorization: {}\"\n",
            curl_config_escape(a)
        ));
    }

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--globoff",
        "--connect-timeout",
        "15",
        "--max-time",
        "180",
        "-X",
        method,
        "-w",
        "\n__DFT_HTTP_CODE__:%{http_code}",
    ]);

    // RAII temp file kept alive until `curl` exits when body uses stdin.
    let cfg_bytes = cfg.into_bytes();
    let _cfg_tmp: Option<tempfile::NamedTempFile>;
    let stdin_payload: &[u8];

    if let Some(b) = body {
        let mut tmp = tempfile::Builder::new()
            .prefix("dft-curl-cfg-")
            .tempfile()
            .map_err(|e| CliError::General(format!("Failed creating curl config file: {}", e)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tmp
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        tmp.write_all(&cfg_bytes)
            .and_then(|_| tmp.flush())
            .map_err(|e| CliError::General(format!("Failed writing curl config file: {}", e)))?;
        cmd.arg("-K").arg(tmp.path());
        cmd.args(["--data-binary", "@-"]);
        _cfg_tmp = Some(tmp);
        stdin_payload = b;
    } else {
        cmd.args(["-K", "-"]);
        _cfg_tmp = None;
        stdin_payload = &cfg_bytes;
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        CliError::General(format!("Failed to invoke curl for HTTPS transport: {}", e))
    })?;

    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| CliError::General("Failed to open curl stdin pipe".to_string()))?;
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| CliError::General("Failed to open curl stdout pipe".to_string()))?;
    let mut child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| CliError::General("Failed to open curl stderr pipe".to_string()))?;

    let (stdout_res, stderr_bytes, status_res) = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            let _ = child_stdin.write_all(stdin_payload);
            let _ = child_stdin.flush();
            drop(child_stdin);
        });
        let err_reader = s.spawn(move || {
            let mut err_buf = Vec::new();
            let _ = child_stderr
                .by_ref()
                .take(64 * 1024)
                .read_to_end(&mut err_buf);
            err_buf
        });
        let out_res = read_to_end_bounded(&mut child_stdout, MAX_CLIENT_BODY_BYTES + 128);
        if out_res.is_err() {
            let _ = child.kill();
        }
        drop(child_stdout);
        let status = child.wait();
        let _ = writer.join();
        let err_bytes = err_reader.join().unwrap_or_default();
        (out_res, err_bytes, status)
    });

    drop(_cfg_tmp);

    let status = status_res.map_err(|e| {
        CliError::General(format!("Failed waiting for curl HTTPS transport: {}", e))
    })?;

    let stdout_bytes = stdout_res?;

    if !status.success() {
        return Err(CliError::General(format!(
            "HTTPS transport failed: {}",
            String::from_utf8_lossy(&stderr_bytes).trim()
        )));
    }

    let marker = b"\n__DFT_HTTP_CODE__:";
    if let Some(pos) = stdout_bytes
        .windows(marker.len())
        .rposition(|w| w == marker)
    {
        let code_str = String::from_utf8_lossy(&stdout_bytes[pos + marker.len()..]);
        let status_code = code_str.trim().parse::<u16>().map_err(|_| {
            CliError::General(format!(
                "Invalid HTTP status code from HTTPS transport: '{}'",
                code_str.trim()
            ))
        })?;
        Ok((status_code, stdout_bytes[..pos].to_vec()))
    } else {
        Err(CliError::General(
            "HTTPS transport returned truncated response without HTTP status marker".to_string(),
        ))
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_len: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take_len = pos + 1;
            if buf.len().saturating_add(take_len) > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "HTTP line exceeds maximum allowed length",
                ));
            }
            buf.extend_from_slice(&available[..take_len]);
            reader.consume(take_len);
            break;
        } else {
            let take_len = available.len();
            if buf.len().saturating_add(take_len) > max_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "HTTP line exceeds maximum allowed length",
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(take_len);
        }
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn read_exact_incremental<R: Read>(
    reader: &mut R,
    len: usize,
    max_bytes: usize,
) -> Result<Vec<u8>, CliError> {
    if len > max_bytes {
        return Err(CliError::General(format!(
            "HTTP body length {} exceeds maximum allowed size ({} bytes)",
            len, max_bytes
        )));
    }
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut limited = reader.take(len as u64);
    let mut buf = [0u8; READ_CHUNK_BUF_SIZE];
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| CliError::General(format!("HTTP body read error: {}", e)))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    if out.len() != len {
        return Err(CliError::General(format!(
            "Incomplete HTTP body: expected {} bytes, got {}",
            len,
            out.len()
        )));
    }
    Ok(out)
}

fn read_to_end_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, CliError> {
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(limit);
    let mut buf = [0u8; READ_CHUNK_BUF_SIZE];
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| CliError::General(format!("Failed reading HTTP body: {}", e)))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(CliError::General(format!(
                "HTTP response body exceeds maximum allowed size ({} bytes)",
                max_bytes
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn tcp_http_request(
    parsed: &ParsedHttpUrl,
    method: &str,
    auth: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), CliError> {
    reject_header_control_chars("method", method)?;
    reject_header_control_chars("host", &parsed.host)?;
    reject_header_control_chars("path", &parsed.path)?;
    if let Some(a) = auth {
        reject_header_control_chars("Authorization header", a)?;
    }

    let is_ipv6 = parsed.host.contains(':');
    let addr_str = if is_ipv6 {
        format!("[{}]:{}", parsed.host, parsed.port)
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let addrs: Vec<SocketAddr> = addr_str
        .to_socket_addrs()
        .map_err(|e| {
            CliError::General(format!(
                "Could not resolve remote host '{}': {}",
                addr_str, e
            ))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(CliError::General(format!(
            "No socket addresses resolved for '{}'",
            addr_str
        )));
    }

    let mut stream_opt = None;
    let mut last_err = None;
    for sock_addr in &addrs {
        match TcpStream::connect_timeout(sock_addr, Duration::from_secs(10)) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    let mut stream = stream_opt.ok_or_else(|| {
        CliError::General(format!(
            "Failed to connect to {}: {}",
            addr_str,
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no reachable address".to_string())
        ))
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));

    let payload = body.unwrap_or(&[]);
    let host_part = if is_ipv6 {
        format!("[{}]", parsed.host)
    } else {
        parsed.host.clone()
    };
    let host_hdr = if (parsed.scheme == "http" && parsed.port == 80)
        || (parsed.scheme == "https" && parsed.port == 443)
    {
        host_part
    } else {
        format!("{}:{}", host_part, parsed.port)
    };

    let mut req_head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: dft/{}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        method,
        parsed.path,
        host_hdr,
        env!("CARGO_PKG_VERSION"),
        payload.len()
    );
    if let Some(a) = auth {
        req_head.push_str(&format!("Authorization: {}\r\n", a));
    }
    req_head.push_str("\r\n");

    stream
        .write_all(req_head.as_bytes())
        .and_then(|_| {
            if !payload.is_empty() {
                stream.write_all(payload)
            } else {
                Ok(())
            }
        })
        .and_then(|_| stream.flush())
        .map_err(|e| CliError::General(format!("Failed sending HTTP request: {}", e)))?;

    let mut reader = BufReader::new(stream);
    let status_line = read_bounded_line(&mut reader, MAX_LINE_BYTES)
        .map_err(|e| CliError::General(format!("Failed reading HTTP status line: {}", e)))?
        .ok_or_else(|| CliError::General("Empty HTTP response from server".to_string()))?;

    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            CliError::General(format!(
                "Malformed HTTP status line: '{}'",
                status_line.trim()
            ))
        })?;

    let mut headers = HashMap::new();
    let mut header_count = 0usize;
    let mut total_header_bytes = status_line.len();
    while let Some(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES)
        .map_err(|e| CliError::General(format!("Failed reading HTTP headers: {}", e)))?
    {
        if line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        total_header_bytes = total_header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADERS || total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return Err(CliError::General(
                "HTTP response headers exceed security limits".to_string(),
            ));
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let resp_body = if is_chunked {
        read_chunked_body(&mut reader, MAX_CLIENT_BODY_BYTES)?
    } else if let Some(cl_str) = headers.get("content-length") {
        if cl_str.is_empty() || !cl_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CliError::General(format!(
                "Invalid Content-Length header: '{}'",
                cl_str
            )));
        }
        let len = cl_str.parse::<usize>().map_err(|_| {
            CliError::General(format!("Invalid Content-Length header: '{}'", cl_str))
        })?;
        read_exact_incremental(&mut reader, len, MAX_CLIENT_BODY_BYTES)?
    } else {
        read_to_end_bounded(&mut reader, MAX_CLIENT_BODY_BYTES)?
    };

    Ok((status_code, resp_body))
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, CliError> {
    let mut out = Vec::new();
    loop {
        let size_line = read_bounded_line(reader, MAX_LINE_BYTES)
            .map_err(|e| CliError::General(format!("Chunk header read error: {}", e)))?
            .ok_or_else(|| {
                CliError::General("Unexpected EOF while reading chunked HTTP body".to_string())
            })?;
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CliError::General(format!(
                "Invalid chunked hex size '{}'",
                hex_part
            )));
        }
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| CliError::General(format!("Invalid chunked hex size '{}'", hex_part)))?;
        if chunk_size == 0 {
            let mut trailer_count = 0usize;
            loop {
                match read_bounded_line(reader, MAX_LINE_BYTES) {
                    Ok(None) => break,
                    Ok(Some(t)) if t == "\r\n" || t == "\n" => break,
                    Ok(Some(_)) => {
                        trailer_count += 1;
                        if trailer_count > MAX_HEADERS {
                            return Err(CliError::General(
                                "Too many chunked HTTP trailer headers".to_string(),
                            ));
                        }
                    }
                    Err(e) => {
                        return Err(CliError::General(format!(
                            "Chunk trailer read error: {}",
                            e
                        )));
                    }
                }
            }
            break;
        }
        let new_total = out
            .len()
            .checked_add(chunk_size)
            .ok_or_else(|| CliError::General("Chunked HTTP body size overflow".to_string()))?;
        if new_total > max_bytes {
            return Err(CliError::General(format!(
                "Chunked HTTP body exceeds maximum allowed size ({} bytes)",
                max_bytes
            )));
        }
        let mut limited = reader.take(chunk_size as u64);
        let mut buf = [0u8; READ_CHUNK_BUF_SIZE];
        let mut read_this_chunk = 0usize;
        loop {
            let n = limited
                .read(&mut buf)
                .map_err(|e| CliError::General(format!("Chunk payload read error: {}", e)))?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            read_this_chunk += n;
        }
        if read_this_chunk != chunk_size {
            return Err(CliError::General(format!(
                "Truncated chunk payload: expected {} bytes, got {}",
                chunk_size, read_this_chunk
            )));
        }
        let crlf_line = read_bounded_line(reader, 16)
            .map_err(|e| CliError::General(format!("Chunk terminator read error: {}", e)))?
            .ok_or_else(|| CliError::General("Missing CRLF after chunk payload".to_string()))?;
        if crlf_line != "\r\n" && crlf_line != "\n" {
            return Err(CliError::General(
                "Malformed chunk terminator (expected CRLF)".to_string(),
            ));
        }
    }
    Ok(out)
}

// ============================================================================
// Server-Side HTTP/1.1 Request Reader (bounded headers & incremental body up to 256 MiB)
// ============================================================================

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn query_param(&self, key: &str) -> Option<String> {
        for pair in self.query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let mut kv = pair.splitn(2, '=');
            if let (Some(k), Some(v)) = (kv.next(), kv.next()) {
                if url_decode(k) == key {
                    return Some(url_decode(v));
                }
            }
        }
        None
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.headers.get("cookie")?;
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.body).map_err(|e| format!("Invalid JSON body: {}", e))
    }
}

pub fn read_http_request(stream: &TcpStream) -> Option<HttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut reader = BufReader::new(stream);

    let request_line = read_bounded_line(&mut reader, MAX_LINE_BYTES).ok()??;
    if request_line.contains('\0') {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_uppercase();
    let raw_uri = parts.next().unwrap_or("/");

    let (raw_path, query) = match raw_uri.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (raw_uri, String::new()),
    };
    let path = url_decode_path(raw_path);
    if path.contains('\0') {
        return None;
    }

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut header_count = 0usize;
    let mut total_header_bytes = request_line.len();
    while let Some(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES).ok()? {
        if line == "\r\n" || line == "\n" {
            break;
        }
        if line.contains('\0') {
            return None;
        }
        header_count += 1;
        total_header_bytes = total_header_bytes.saturating_add(line.len());
        if header_count > MAX_HEADERS || total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            return None;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                if let Some(prev) = headers.get("content-length") {
                    if prev != &val {
                        // Reject ambiguous duplicate Content-Length headers
                        return None;
                    }
                }
            }
            headers.insert(key, val);
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    if is_chunked && headers.contains_key("content-length") {
        // Reject ambiguous framing (both Transfer-Encoding and Content-Length)
        return None;
    }

    let body = if is_chunked {
        read_chunked_body(&mut reader, MAX_BODY_BYTES).ok()?
    } else if let Some(cl_str) = headers.get("content-length") {
        if cl_str.is_empty() || !cl_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let len = cl_str.parse::<usize>().ok()?;
        read_exact_incremental(&mut reader, len, MAX_BODY_BYTES).ok()?
    } else {
        Vec::new()
    };

    Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// Percent-decodes URL path segments (`%XX`) WITHOUT turning `'+'` into `' '`.
pub fn url_decode_path(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Form/query percent-decoder: decodes `%XX` AND converts `'+'` to `' '`.
pub fn url_decode(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let raw = input.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

const B64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_CHARS[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            b'=' => Some(0),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks(4) {
        let v0 = val(chunk[0])?;
        let v1 = val(chunk[1])?;
        let v2 = val(chunk[2])?;
        let v3 = val(chunk[3])?;
        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xFF) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn url_decode_path_preserves_plus_while_query_decodes_it() {
        assert_eq!(
            url_decode_path("/a/c++/file%20name+1.txt"),
            "/a/c++/file name+1.txt"
        );
        assert_eq!(url_decode("hello+world%21"), "hello world!");
    }

    #[test]
    fn parse_http_url_supports_ipv6_and_rejects_crlf() {
        let u = parse_http_url("http://[::1]:8080/owner/repo").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/owner/repo");

        let u2 = parse_http_url("https://user:pass@[2001:db8::1]/a/b").unwrap();
        assert_eq!(u2.host, "2001:db8::1");
        assert_eq!(u2.port, 443);
        assert_eq!(u2.userinfo.as_deref(), Some("user:pass"));

        assert!(parse_http_url("http://example.com/a\r\nX-Evil: 1").is_err());
        assert!(parse_http_url("http://example.com/a b").is_err());
    }

    #[test]
    fn sanitize_url_strips_embedded_credentials() {
        assert_eq!(
            sanitize_url_for_display("https://alice:secret@git.example.com/a/b.dft"),
            "https://git.example.com/a/b.dft"
        );
        assert_eq!(
            sanitize_url_for_display("https://dft_pat_abc@git.example.com:8443/a/b"),
            "https://git.example.com:8443/a/b"
        );
    }

    #[test]
    fn read_chunked_body_validates_hex_and_caps_size() {
        let mut r = BufReader::new(Cursor::new(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"));
        assert_eq!(read_chunked_body(&mut r, 64).unwrap(), b"hello world");

        let mut bad_hex = BufReader::new(Cursor::new(b"+5\r\nhello\r\n0\r\n\r\n"));
        assert!(read_chunked_body(&mut bad_hex, 64).is_err());

        let mut too_big = BufReader::new(Cursor::new(b"a\r\n0123456789\r\n0\r\n\r\n"));
        assert!(read_chunked_body(&mut too_big, 5).is_err());
    }

    #[test]
    fn read_exact_incremental_rejects_oversize_and_truncation() {
        let mut r = BufReader::new(Cursor::new(b"abc"));
        assert!(read_exact_incremental(&mut r, 10, 5).is_err());

        let mut r2 = BufReader::new(Cursor::new(b"abc"));
        assert!(read_exact_incremental(&mut r2, 5, 10).is_err());

        let mut r3 = BufReader::new(Cursor::new(b"abcde"));
        assert_eq!(read_exact_incremental(&mut r3, 5, 10).unwrap(), b"abcde");
    }
}
