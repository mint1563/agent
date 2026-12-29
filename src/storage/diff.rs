#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Equal,
    Delete,
    Insert,
}

/// 変更前後のテキストから標準的な unified diff (`.patch`) 文字列を生成する
pub fn unified_diff(rel_path: &str, before: Option<&str>, after: &str) -> String {
    let clean_path = rel_path.replace('\\', "/");
    let after_norm = after.replace("\r\n", "\n");
    let new_lines: Vec<&str> = after_norm.lines().collect();

    let Some(before_raw) = before else {
        let mut out = String::new();
        out.push_str("--- /dev/null\n");
        out.push_str(&format!("+++ b/{clean_path}\n"));
        if new_lines.is_empty() {
            out.push_str("@@ -0,0 +0,0 @@\n(empty new file)\n");
        } else {
            out.push_str(&format!("@@ -0,0 +1,{} @@\n", new_lines.len()));
            for line in &new_lines {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
        }
        return out;
    };

    let before_norm = before_raw.replace("\r\n", "\n");
    let old_lines: Vec<&str> = before_norm.lines().collect();

    if old_lines == new_lines {
        return format!("--- a/{clean_path}\n+++ b/{clean_path}\n(no line changes)\n");
    }

    let n_old = old_lines.len();
    let n_new = new_lines.len();

    let mut prefix = 0usize;
    while prefix < n_old && prefix < n_new && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while (prefix + suffix < n_old)
        && (prefix + suffix < n_new)
        && old_lines[n_old - 1 - suffix] == new_lines[n_new - 1 - suffix]
    {
        suffix += 1;
    }

    let mid_old = &old_lines[prefix..(n_old - suffix)];
    let mid_new = &new_lines[prefix..(n_new - suffix)];

    let mut ops: Vec<(DiffKind, &str)> = Vec::with_capacity(n_old + n_new);
    for &line in &old_lines[..prefix] {
        ops.push((DiffKind::Equal, line));
    }

    let m = mid_old.len();
    let k = mid_new.len();
    if m.saturating_mul(k) <= 400_000 {
        let cols = k + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..k).rev() {
                dp[i * cols + j] = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }

        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < k {
            if mid_old[i] == mid_new[j] {
                ops.push((DiffKind::Equal, mid_old[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push((DiffKind::Delete, mid_old[i]));
                i += 1;
            } else {
                ops.push((DiffKind::Insert, mid_new[j]));
                j += 1;
            }
        }
        while i < m {
            ops.push((DiffKind::Delete, mid_old[i]));
            i += 1;
        }
        while j < k {
            ops.push((DiffKind::Insert, mid_new[j]));
            j += 1;
        }
    } else {
        for &line in mid_old {
            ops.push((DiffKind::Delete, line));
        }
        for &line in mid_new {
            ops.push((DiffKind::Insert, line));
        }
    }

    for &line in &old_lines[(n_old - suffix)..] {
        ops.push((DiffKind::Equal, line));
    }

    let ctx = 3usize;
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, (kind, _))| (*kind != DiffKind::Equal).then_some(idx))
        .collect();

    if change_indices.is_empty() {
        return format!("--- a/{clean_path}\n+++ b/{clean_path}\n(no line changes)\n");
    }

    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start_op = change_indices[0].saturating_sub(ctx);
    let mut end_op = (change_indices[0] + ctx + 1).min(ops.len());

    for &idx in &change_indices[1..] {
        let next_start = idx.saturating_sub(ctx);
        let next_end = (idx + ctx + 1).min(ops.len());
        if next_start <= end_op {
            end_op = end_op.max(next_end);
        } else {
            groups.push((start_op, end_op));
            start_op = next_start;
            end_op = next_end;
        }
    }
    groups.push((start_op, end_op));

    let mut old_pos = vec![1usize; ops.len() + 1];
    let mut new_pos = vec![1usize; ops.len() + 1];
    for (idx, (kind, _)) in ops.iter().enumerate() {
        old_pos[idx + 1] = old_pos[idx]
            + usize::from(matches!(kind, DiffKind::Equal | DiffKind::Delete));
        new_pos[idx + 1] = new_pos[idx]
            + usize::from(matches!(kind, DiffKind::Equal | DiffKind::Insert));
    }

    let mut out = String::new();
    out.push_str(&format!("--- a/{clean_path}\n"));
    out.push_str(&format!("+++ b/{clean_path}\n"));

    for (g_start, g_end) in groups {
        let hunk_ops = &ops[g_start..g_end];
        let old_len = hunk_ops
            .iter()
            .filter(|(k, _)| matches!(k, DiffKind::Equal | DiffKind::Delete))
            .count();
        let new_len = hunk_ops
            .iter()
            .filter(|(k, _)| matches!(k, DiffKind::Equal | DiffKind::Insert))
            .count();
        let o_start = if old_len == 0 { 0 } else { old_pos[g_start] };
        let n_start = if new_len == 0 { 0 } else { new_pos[g_start] };

        out.push_str(&format!("@@ -{o_start},{old_len} +{n_start},{new_len} @@\n"));
        for (kind, line) in hunk_ops {
            let prefix_ch = match kind {
                DiffKind::Equal => ' ',
                DiffKind::Delete => '-',
                DiffKind::Insert => '+',
            };
            out.push(prefix_ch);
            out.push_str(line);
            out.push('\n');
        }
    }

    out
}
