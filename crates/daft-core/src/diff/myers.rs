//! Linear-space Myers O(ND) divide-and-conquer difference algorithm.
//!
//! Uses strictly O(N + M) memory (bounded working vectors) and falls back to linear
//! delete+insert when edit distance exceeds `MAX_D` to prevent OOM or pathological
//! latency on massive completely divergent files.

const MAX_D: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOpKind {
    Equal,
    Insert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOp<'a> {
    pub kind: EditOpKind,
    pub text: &'a str,
    pub old_line: Option<usize>, // 1-based index in old file
    pub new_line: Option<usize>, // 1-based index in new file
}

/// Splits text into lines while preserving exact line terminators (`\n`, `\r\n`, or none).
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            lines.push(&text[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Computes the Myers diff between two text strings line by line using O(N + M) memory.
pub fn myers_diff<'a>(old_text: &'a str, new_text: &'a str) -> Vec<EditOp<'a>> {
    let a = split_lines(old_text);
    let b = split_lines(new_text);
    let n = a.len();
    let m = b.len();

    if n == 0 && m == 0 {
        return Vec::new();
    }

    if n == 0 {
        return b
            .into_iter()
            .enumerate()
            .map(|(idx, line)| EditOp {
                kind: EditOpKind::Insert,
                text: line,
                old_line: None,
                new_line: Some(idx + 1),
            })
            .collect();
    }

    if m == 0 {
        return a
            .into_iter()
            .enumerate()
            .map(|(idx, line)| EditOp {
                kind: EditOpKind::Delete,
                text: line,
                old_line: Some(idx + 1),
                new_line: None,
            })
            .collect();
    }

    let mut raw_ops: Vec<RawOp<'a>> = Vec::with_capacity(n + m);
    let buf_size = 2 * (n + m).div_ceil(2).min(MAX_D) + 3;
    let mut vf = vec![-1isize; buf_size];
    let mut vb = vec![-1isize; buf_size];

    myers_conquer(&a, &b, &mut vf, &mut vb, &mut raw_ops);

    // Assign 1-based line numbers
    let mut result = Vec::with_capacity(raw_ops.len());
    let mut old_idx = 1;
    let mut new_idx = 1;

    for op in raw_ops {
        match op.kind {
            EditOpKind::Equal => {
                result.push(EditOp {
                    kind: EditOpKind::Equal,
                    text: op.text,
                    old_line: Some(old_idx),
                    new_line: Some(new_idx),
                });
                old_idx += 1;
                new_idx += 1;
            }
            EditOpKind::Delete => {
                result.push(EditOp {
                    kind: EditOpKind::Delete,
                    text: op.text,
                    old_line: Some(old_idx),
                    new_line: None,
                });
                old_idx += 1;
            }
            EditOpKind::Insert => {
                result.push(EditOp {
                    kind: EditOpKind::Insert,
                    text: op.text,
                    old_line: None,
                    new_line: Some(new_idx),
                });
                new_idx += 1;
            }
        }
    }

    result
}

struct RawOp<'a> {
    kind: EditOpKind,
    text: &'a str,
}

fn emit_linear_replace<'a>(a: &[&'a str], b: &[&'a str], out: &mut Vec<RawOp<'a>>) {
    for &line in a {
        out.push(RawOp {
            kind: EditOpKind::Delete,
            text: line,
        });
    }
    for &line in b {
        out.push(RawOp {
            kind: EditOpKind::Insert,
            text: line,
        });
    }
}

/// Linear-space Myers divide-and-conquer recursion.
fn myers_conquer<'a>(
    a: &[&'a str],
    b: &[&'a str],
    vf: &mut [isize],
    vb: &mut [isize],
    out: &mut Vec<RawOp<'a>>,
) {
    let n = a.len();
    let m = b.len();

    // Trim common prefix
    let mut prefix = 0;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        out.push(RawOp {
            kind: EditOpKind::Equal,
            text: a[prefix],
        });
        prefix += 1;
    }

    // Trim common suffix
    let mut suffix = 0;
    while suffix < (n - prefix) && suffix < (m - prefix) && a[n - 1 - suffix] == b[m - 1 - suffix] {
        suffix += 1;
    }

    let a_mid = &a[prefix..n - suffix];
    let b_mid = &b[prefix..m - suffix];
    let mid_n = a_mid.len();
    let mid_m = b_mid.len();

    if mid_n == 0 {
        for &line in b_mid {
            out.push(RawOp {
                kind: EditOpKind::Insert,
                text: line,
            });
        }
    } else if mid_m == 0 {
        for &line in a_mid {
            out.push(RawOp {
                kind: EditOpKind::Delete,
                text: line,
            });
        }
    } else if mid_n == 1 && mid_m == 1 {
        // After prefix/suffix trim, a_mid[0] != b_mid[0]
        emit_linear_replace(a_mid, b_mid, out);
    } else if let Some((x_s, y_s, x_e, y_e)) = find_middle_snake(a_mid, b_mid, vf, vb) {
        if (x_s == 0 && y_s == 0 && x_e == 0 && y_e == 0)
            || (x_s == mid_n && y_s == mid_m && x_e == mid_n && y_e == mid_m)
        {
            emit_linear_replace(a_mid, b_mid, out);
        } else {
            myers_conquer(&a_mid[..x_s], &b_mid[..y_s], vf, vb, out);
            for &line in &a_mid[x_s..x_e] {
                out.push(RawOp {
                    kind: EditOpKind::Equal,
                    text: line,
                });
            }
            myers_conquer(&a_mid[x_e..], &b_mid[y_e..], vf, vb, out);
        }
    } else {
        // Edit distance exceeded MAX_D: fall back to linear delete + insert
        emit_linear_replace(a_mid, b_mid, out);
    }

    // Emit trimmed common suffix
    for &line in &a[n - suffix..] {
        out.push(RawOp {
            kind: EditOpKind::Equal,
            text: line,
        });
    }
}

/// Finds the middle snake `(x_start, y_start, x_end, y_end)` in O(min(N+M, MAX_D)) space.
/// Returns `None` if the minimal edit distance exceeds `2 * MAX_D`.
fn find_middle_snake(
    a: &[&str],
    b: &[&str],
    vf: &mut [isize],
    vb: &mut [isize],
) -> Option<(usize, usize, usize, usize)> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let delta = n - m;
    let odd = (delta & 1) != 0;
    let max_d = (((n + m + 1) / 2) as usize).min(MAX_D);
    let offset = max_d as isize + 1;
    let slice_len = 2 * max_d + 3;

    vf[..slice_len].fill(-1);
    vb[..slice_len].fill(-1);

    for d in 0..=max_d {
        let d_i = d as isize;

        // Forward pass
        let mut k = -d_i;
        while k <= d_i {
            let k_idx = (k + offset) as usize;
            let (x_start, y_start) = if d == 0 {
                (0isize, 0isize)
            } else {
                let down = k == -d_i || (k != d_i && vf[k_idx - 1] < vf[k_idx + 1]);
                let x_s = if down {
                    let prev = vf[k_idx + 1];
                    if prev < 0 {
                        vf[k_idx] = -1;
                        k += 2;
                        continue;
                    }
                    prev
                } else {
                    let prev = vf[k_idx - 1];
                    if prev < 0 {
                        vf[k_idx] = -1;
                        k += 2;
                        continue;
                    }
                    prev + 1
                };
                let y_s = x_s - k;
                if x_s > n || y_s < 0 || y_s > m {
                    vf[k_idx] = -1;
                    k += 2;
                    continue;
                }
                (x_s, y_s)
            };

            let mut x = x_start;
            let mut y = y_start;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            vf[k_idx] = x;

            if odd && d > 0 {
                let c = delta - k;
                if c > -d_i && c < d_i {
                    let rx = vb[(c + offset) as usize];
                    if rx >= 0 && x + rx >= n {
                        return Some((x_start as usize, y_start as usize, x as usize, y as usize));
                    }
                }
            }

            k += 2;
        }

        // Reverse pass (rx = n - x_rev, ry = m - y_rev, c = rx - ry = delta - k)
        let mut c = -d_i;
        while c <= d_i {
            let c_idx = (c + offset) as usize;
            let (rx_start, ry_start) = if d == 0 {
                (0isize, 0isize)
            } else {
                let down = c == -d_i || (c != d_i && vb[c_idx - 1] < vb[c_idx + 1]);
                let rx_s = if down {
                    let prev = vb[c_idx + 1];
                    if prev < 0 {
                        vb[c_idx] = -1;
                        c += 2;
                        continue;
                    }
                    prev
                } else {
                    let prev = vb[c_idx - 1];
                    if prev < 0 {
                        vb[c_idx] = -1;
                        c += 2;
                        continue;
                    }
                    prev + 1
                };
                let ry_s = rx_s - c;
                if rx_s > n || ry_s < 0 || ry_s > m {
                    vb[c_idx] = -1;
                    c += 2;
                    continue;
                }
                (rx_s, ry_s)
            };

            let mut rx = rx_start;
            let mut ry = ry_start;
            while rx < n && ry < m && a[(n - 1 - rx) as usize] == b[(m - 1 - ry) as usize] {
                rx += 1;
                ry += 1;
            }
            vb[c_idx] = rx;

            if !odd && d > 0 {
                let k_fwd = delta - c;
                if k_fwd >= -d_i && k_fwd <= d_i {
                    let x_fwd = vf[(k_fwd + offset) as usize];
                    if x_fwd >= 0 && x_fwd + rx >= n {
                        let u = n - rx;
                        let v = m - ry;
                        let x_end = n - rx_start;
                        let y_end = m - ry_start;
                        return Some((u as usize, v as usize, x_end as usize, y_end as usize));
                    }
                }
            }

            c += 2;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_myers_identical() {
        let text = "alpha\nbeta\ngamma\n";
        let ops = myers_diff(text, text);
        assert_eq!(ops.len(), 3);
        assert!(ops.iter().all(|op| op.kind == EditOpKind::Equal));
    }

    #[test]
    fn test_myers_insert_delete() {
        let old = "line 1\nline 2\n";
        let new = "line 1\nline 2\nline 3\n";
        let ops = myers_diff(old, new);
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[2].kind, EditOpKind::Insert);
        assert_eq!(ops[2].text, "line 3\n");
    }

    #[test]
    fn test_myers_replacement() {
        let old = "a\nb\nc\n";
        let new = "a\nx\nc\n";
        let ops = myers_diff(old, new);
        let kinds: Vec<_> = ops.iter().map(|o| o.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EditOpKind::Equal,
                EditOpKind::Delete,
                EditOpKind::Insert,
                EditOpKind::Equal
            ]
        );
    }

    #[test]
    fn test_myers_inner_snake_preserved() {
        let old = "header\nA\ncommon\nB\nfooter\n";
        let new = "header\nA_mod\ncommon\nB_mod\nfooter\n";
        let ops = myers_diff(old, new);
        let common = ops.iter().find(|op| op.text == "common\n");
        assert!(common.is_some(), "Inner snake must be preserved");
        assert_eq!(common.unwrap().kind, EditOpKind::Equal);
    }

    #[test]
    fn test_myers_multiple_clean_islands() {
        let old = "island 1\nconf 1 old\nisland 2\nconf 2 old\nisland 3\n";
        let new = "island 1\nconf 1 new\nisland 2\nconf 2 new\nisland 3\n";
        let ops = myers_diff(old, new);
        let equal_texts: Vec<&str> = ops
            .iter()
            .filter(|o| o.kind == EditOpKind::Equal)
            .map(|o| o.text)
            .collect();
        assert_eq!(equal_texts, vec!["island 1\n", "island 2\n", "island 3\n"]);
    }
}
