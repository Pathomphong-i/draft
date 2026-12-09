//! Pure-Rust zero-dependency glob matching and pattern intersection engine.
//!
//! Guaranteed polynomial worst-case complexity:
//! - Single-segment matching: `O(|p| * |t|)` time, `O(|p| + |t|)` space (two-pointer last-star)
//! - Multi-segment matching: `O(|P| * |T|)` segment comparisons (iterative last-star)
//! - Pattern intersection: `O(|P_a| * |P_b|)` segment-level DP with `O(|s_a| * |s_b|)` character DP

/// Lexically normalizes a path or glob pattern:
/// - converts `\` to `/`
/// - collapses repeated `/` and strips leading `/`
/// - strips `.` segments
/// - resolves `..` segments cleanly (preserving leading `..` if escaping root)
/// - preserves a meaningful trailing `/` for directory globs (e.g. `"src/*/sub/"`)
pub fn normalize_glob(pattern: &str) -> String {
    if pattern.is_empty() {
        return String::new();
    }

    let replaced = pattern.replace('\\', "/");
    let had_trailing_slash = replaced.ends_with('/');

    let mut stack: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            match stack.last().copied() {
                Some(prev) if prev != ".." && prev != "**" => {
                    stack.pop();
                }
                _ => stack.push(".."),
            }
        } else {
            stack.push(seg);
        }
    }

    if stack.is_empty() {
        return ".".to_string();
    }

    let mut result = stack.join("/");
    if had_trailing_slash
        && stack.last().copied() != Some("**")
        && stack.last().copied() != Some("..")
    {
        result.push('/');
    }
    result
}

/// Strictly normalizes a repository-relative path for fence/claim enforcement.
///
/// Rejects NUL bytes and any `..` segment that would escape above the repository root.
pub(crate) fn normalize_worktree_path(path: &str) -> Result<String, String> {
    if path.contains('\0') {
        return Err("path contains NUL byte".to_string());
    }

    let replaced = path.replace('\\', "/");
    let mut stack: Vec<&str> = Vec::new();

    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.pop().is_none() {
                return Err("path escapes repository root via '..'".to_string());
            }
        } else {
            stack.push(seg);
        }
    }

    Ok(stack.join("/"))
}

/// Converts a normalized glob string into collapsed path segments, turning a trailing `/`
/// directory glob (including wildcard directories like `"src/*/sub/"`) into a trailing `"**"`.
fn glob_to_segments(norm_pat: &str) -> Vec<&str> {
    if norm_pat.is_empty() {
        return Vec::new();
    }
    if norm_pat == "." {
        return vec!["**"];
    }

    let (body, is_dir_glob) = match norm_pat.strip_suffix('/') {
        Some(prefix) => (prefix, true),
        None => (norm_pat, false),
    };

    let mut segs: Vec<&str> = Vec::new();
    for seg in body.split('/').filter(|s| !s.is_empty()) {
        if seg == "**" && segs.last() == Some(&"**") {
            continue;
        }
        segs.push(seg);
    }

    if is_dir_glob && segs.last() != Some(&"**") {
        segs.push("**");
    }

    segs
}

/// Matches a normalized file path against a glob pattern.
/// Supports:
/// - `*` matches any characters within a single path segment (cannot cross `/`)
/// - `**` matches zero or more path segments (including `/`)
/// - `?` matches a single character (not `/`)
/// - Trailing `/` matches directory and all children under it (including wildcard directories)
pub fn matches_glob(pattern: &str, path: &str) -> bool {
    let pat = normalize_glob(pattern);
    let target = normalize_glob(path);

    if pat.is_empty() {
        return target.is_empty();
    }

    if pat == "**" || pat == "." {
        return true;
    }

    if !pat.ends_with('/') && pat == target {
        return true;
    }

    let pat_parts = glob_to_segments(&pat);
    let tgt_parts: Vec<&str> = if target.is_empty() || target == "." {
        Vec::new()
    } else {
        target
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect()
    };

    match_parts(&pat_parts, &tgt_parts)
}

/// Iterative two-pointer / last-star segment matcher (`O(|P| * |T|)` worst-case).
fn match_parts(pat: &[&str], tgt: &[&str]) -> bool {
    let mut p: Vec<&str> = Vec::with_capacity(pat.len());
    for &seg in pat {
        if seg == "**" && p.last() == Some(&"**") {
            continue;
        }
        p.push(seg);
    }

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < tgt.len() {
        if pi < p.len() && p[pi] == "**" {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < p.len() && match_single_pattern(p[pi], tgt[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == "**" {
        pi += 1;
    }

    pi == p.len()
}

fn collapse_stars(s: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '*' && out.last() == Some(&'*') {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Iterative two-pointer / last-star single-segment wildcard matcher (`O(|p| * |t|)` worst-case).
fn match_single_pattern(pat: &str, text: &str) -> bool {
    let p = collapse_stars(pat);
    let t: Vec<char> = text.chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

/// Returns `true` iff two single-segment glob patterns can match at least one common segment string.
fn segments_overlap(a: &str, b: &str) -> bool {
    if a == b || a == "*" || b == "*" {
        return true;
    }

    let ac = collapse_stars(a);
    let bc = collapse_stars(b);
    let m = ac.len();
    let n = bc.len();
    let width = n + 1;

    let mut dp = vec![false; (m + 1) * width];
    dp[m * width + n] = true;

    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            if i == m && j == n {
                continue;
            }
            let mut ok = false;
            if i < m && ac[i] == '*' {
                ok |= dp[(i + 1) * width + j];
                if j < n {
                    ok |= dp[i * width + (j + 1)];
                }
            }
            if j < n && bc[j] == '*' {
                ok |= dp[i * width + (j + 1)];
                if i < m {
                    ok |= dp[(i + 1) * width + j];
                }
            }
            if !ok
                && i < m
                && j < n
                && ac[i] != '*'
                && bc[j] != '*'
                && (ac[i] == '?' || bc[j] == '?' || ac[i] == bc[j])
            {
                ok = dp[(i + 1) * width + (j + 1)];
            }
            dp[i * width + j] = ok;
        }
    }

    dp[0]
}

/// Returns `true` iff two segment sequences (possibly containing `"**"`) can match a common path.
fn parts_overlap(pa: &[&str], pb: &[&str]) -> bool {
    let m = pa.len();
    let n = pb.len();
    let width = n + 1;

    let mut dp = vec![false; (m + 1) * width];
    dp[m * width + n] = true;

    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            if i == m && j == n {
                continue;
            }
            let mut ok = false;
            if i < m && pa[i] == "**" {
                ok |= dp[(i + 1) * width + j];
                if j < n {
                    ok |= dp[i * width + (j + 1)];
                }
            }
            if j < n && pb[j] == "**" {
                ok |= dp[i * width + (j + 1)];
                if i < m {
                    ok |= dp[(i + 1) * width + j];
                }
            }
            if !ok
                && i < m
                && j < n
                && pa[i] != "**"
                && pb[j] != "**"
                && segments_overlap(pa[i], pb[j])
            {
                ok = dp[(i + 1) * width + (j + 1)];
            }
            dp[i * width + j] = ok;
        }
    }

    dp[0]
}

/// Checks whether two glob patterns can match at least one common file path.
pub fn patterns_overlap(pat_a: &str, pat_b: &str) -> bool {
    let norm_a = normalize_glob(pat_a);
    let norm_b = normalize_glob(pat_b);

    if norm_a.is_empty() || norm_b.is_empty() {
        return norm_a == norm_b;
    }

    if norm_a == norm_b || norm_a == "**" || norm_a == "." || norm_b == "**" || norm_b == "." {
        return true;
    }

    let segs_a = glob_to_segments(&norm_a);
    let segs_b = glob_to_segments(&norm_b);

    parts_overlap(&segs_a, &segs_b)
}
