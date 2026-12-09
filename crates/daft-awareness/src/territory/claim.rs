use chrono::{DateTime, Duration, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

/// Safe RFC3339-compatible upper cap (`9999-12-31T23:59:59Z`) used if a TTL overflows
/// `TimeDelta` or `DateTime<Utc>` range.
const MAX_SAFE_EXPIRY_UNIX_SECS: i64 = 253_402_300_799;

/// Safely computes `created_at + ttl_seconds`, capping instead of wrapping or panicking on overflow.
pub(crate) fn compute_expires_at(created_at: DateTime<Utc>, ttl_seconds: u64) -> DateTime<Utc> {
    let max_safe = DateTime::<Utc>::from_timestamp(MAX_SAFE_EXPIRY_UNIX_SECS, 0)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);

    let computed = i64::try_from(ttl_seconds)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| created_at.checked_add_signed(delta));

    match computed {
        Some(dt) if dt <= max_safe => dt,
        _ => max_safe,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Claim {
    pub id: String,
    pub path_glob: String,
    pub agent_id: Option<String>,
    pub dimension: String,
    pub exclusive: bool,
    pub created_at: DateTime<Utc>,
    pub ttl_seconds: Option<u64>,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Claim {
    pub fn new(
        path_glob: String,
        dimension: String,
        agent_id: Option<String>,
        ttl_seconds: Option<u64>,
        exclusive: bool,
    ) -> Self {
        let created_at = Utc::now();
        let expires_at = ttl_seconds.map(|secs| compute_expires_at(created_at, secs));
        let id_source = format!("{}:{}:{:?}", path_glob, dimension, agent_id);
        let oid = daft_core::cas::ObjectId::hash(id_source.as_bytes());
        let id = format!("claim_{}", &oid.to_hex()[..16]);

        Self {
            id,
            path_glob,
            agent_id,
            dimension,
            exclusive,
            created_at,
            ttl_seconds,
            expires_at,
            description: None,
        }
    }

    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        match self.expires_at {
            Some(exp) => now < exp,
            None => true,
        }
    }

    pub fn remaining_ttl(&self, now: DateTime<Utc>) -> Option<Duration> {
        self.expires_at.map(|exp| exp - now)
    }
}

/// Parses TTL string such as "30s", "15m", "2h", "1d", or numeric seconds.
/// Returns `Err` on invalid syntax or `u64` arithmetic overflow.
pub fn parse_ttl_string(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("Empty TTL string".to_string());
    }

    if let Some(num) = s.strip_suffix('s').or_else(|| s.strip_suffix('S')) {
        return num.parse::<u64>().map_err(|e| e.to_string());
    }
    if let Some(num) = s.strip_suffix('m').or_else(|| s.strip_suffix('M')) {
        let n = num.parse::<u64>().map_err(|e| e.to_string())?;
        return n
            .checked_mul(60)
            .ok_or_else(|| format!("TTL '{}' overflows u64 seconds", s));
    }
    if let Some(num) = s.strip_suffix('h').or_else(|| s.strip_suffix('H')) {
        let n = num.parse::<u64>().map_err(|e| e.to_string())?;
        return n
            .checked_mul(3600)
            .ok_or_else(|| format!("TTL '{}' overflows u64 seconds", s));
    }
    if let Some(num) = s.strip_suffix('d').or_else(|| s.strip_suffix('D')) {
        let n = num.parse::<u64>().map_err(|e| e.to_string())?;
        return n
            .checked_mul(86400)
            .ok_or_else(|| format!("TTL '{}' overflows u64 seconds", s));
    }

    s.parse::<u64>().map_err(|e| e.to_string())
}
