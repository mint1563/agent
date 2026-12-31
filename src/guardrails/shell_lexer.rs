pub fn normalize_prog_name(token: &str) -> String {
    let lower = token.trim().to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

pub fn tokens_eq_ci(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    normalize_prog_name(&a[0]) == normalize_prog_name(&b[0])
        && a[1..]
            .iter()
            .zip(&b[1..])
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 単語境界を考慮して禁止コマンドパターンを照合する（例: `"dd "` が `cargo add` に誤一致しないよう判定）
pub fn matches_deny_pattern(normalized_cmd: &str, raw_pattern: &str) -> bool {
    let p = raw_pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    let require_trailing_sep = raw_pattern.ends_with(' ');
    let cmd_bytes = normalized_cmd.as_bytes();
    let mut start = 0usize;

    while let Some(rel_idx) = normalized_cmd[start..].find(&p) {
        let idx = start + rel_idx;
        let prev_ok = idx == 0 || !is_ident_byte(cmd_bytes[idx - 1]);
        let end_idx = idx + p.len();
        let next_ok = if require_trailing_sep {
            end_idx < cmd_bytes.len() && !is_ident_byte(cmd_bytes[end_idx])
        } else {
            true
        };
        if prev_ok && next_ok {
            return true;
        }
        start = idx + 1;
        if start >= normalized_cmd.len() {
            break;
        }
    }
    false
}

/// 危険なシェル演算子・リダイレクト・環境変数展開を即拒否しつつ、`&&` のみ安全に分割する
pub fn split_safe_and_chain(cmd: &str) -> Result<Vec<String>, String> {
    if cmd.contains('\n') || cmd.contains('\r') {
        return Err("multi-line shell commands are prohibited by whitelist policy".to_string());
    }

    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if in_dq {
            if ch == '\\' && nxt == '"' {
                cur.push(ch);
                cur.push(nxt);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_dq = false;
            }
            if matches!(ch, '`' | '$' | '%') {
                return Err(format!(
                    "shell expansion character `{ch}` is prohibited by whitelist policy"
                ));
            }
            cur.push(ch);
            i += 1;
            continue;
        }

        if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
            if matches!(ch, '%' | '`' | '$') {
                return Err(format!(
                    "shell expansion character `{ch}` is prohibited by whitelist policy"
                ));
            }
            if matches!(ch, '&' | '|' | '>' | '<' | ';' | '^') {
                return Err(format!(
                    "shell operator `{ch}` inside single quotes is prohibited on Windows"
                ));
            }
            cur.push(ch);
            i += 1;
            continue;
        }

        match ch {
            '"' => {
                in_dq = true;
                cur.push(ch);
                i += 1;
            }
            '\'' => {
                in_sq = true;
                cur.push(ch);
                i += 1;
            }
            '&' if nxt == '&' => {
                let seg = cur.trim();
                if seg.is_empty() {
                    return Err("empty command segment around `&&`".to_string());
                }
                segments.push(seg.to_string());
                cur.clear();
                i += 2;
            }
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '%' | '^' => {
                return Err(format!(
                    "shell operator/redirection `{ch}` is prohibited by whitelist policy"
                ));
            }
            _ => {
                cur.push(ch);
                i += 1;
            }
        }
    }

    if in_dq || in_sq {
        return Err("unclosed quote in command".to_string());
    }

    let tail = cur.trim();
    if tail.is_empty() {
        return Err("empty trailing command".to_string());
    }
    segments.push(tail.to_string());
    Ok(segments)
}

/// クォートを考慮して単一コマンド文字列をトークン列へ分割する
pub fn split_shell_tokens(segment: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = segment.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if in_dq {
            if ch == '\\' && nxt == '"' {
                cur.push('"');
                i += 2;
            } else if ch == '"' {
                in_dq = false;
                i += 1;
            } else {
                cur.push(ch);
                i += 1;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
                i += 1;
            } else {
                cur.push(ch);
                i += 1;
            }
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            i += 1;
        } else if ch == '"' {
            in_dq = true;
            i += 1;
        } else if ch == '\'' {
            in_sq = true;
            i += 1;
        } else {
            cur.push(ch);
            i += 1;
        }
    }

    if in_dq || in_sq {
        return None;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    Some(tokens)
}
