use super::types::{ProposalKind, RawProposal};
use std::path::Path;

const KNOWN_CODE_LANGS: &[&str] = &[
    "rust", "rs", "toml", "json", "markdown", "md", "powershell", "ps1", "sh", "bash", "bat",
    "txt", "yaml", "yml", "python", "py", "javascript", "js", "typescript", "ts", "html", "css",
    "sql", "c", "cpp", "h", "hpp", "java", "go",
];

fn count_leading_backticks(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b'`').count()
}

fn pure_backtick_count(trimmed: &str) -> Option<usize> {
    let ticks = count_leading_backticks(trimmed);
    (ticks >= 3 && trimmed.len() == ticks).then_some(ticks)
}

fn is_markdown_or_text_target(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".markdown")
        || lower.ends_with(".mdx")
        || lower.ends_with(".txt")
}

fn is_known_code_lang(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    KNOWN_CODE_LANGS.contains(&low.as_str())
}

fn file_extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_trailing_prose_or_hr(trimmed: &str) -> bool {
    matches!(trimmed, "---" | "***" | "___")
        || trimmed.chars().next().is_some_and(|ch| !ch.is_ascii())
}

fn trim_unclosed_tail_lines(lines: &[&str]) -> usize {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    while end > 1 {
        let last_s = lines[end - 1].trim();
        if is_trailing_prose_or_hr(last_s) {
            end -= 1;
            while end > 0 && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
        } else {
            break;
        }
    }
    end
}

fn find_closing_quote(chars: &[char], start: usize, window: usize) -> Option<usize> {
    let limit = chars.len().min(start + window);
    let mut k = start;
    while k < limit && chars[k] != '\n' {
        if chars[k] == '\'' {
            return Some(k);
        }
        k += 1;
    }
    None
}

/// 閉じバッククォートが省略された C/Rust/JSON/JS 等のコードが構文的に完結しているか検証する
fn check_balanced_code_prefix(lines: &[&str], ext: &str) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 {
        return None;
    }

    let joined = lines[..end].join("\n");
    let chars: Vec<char> = joined.chars().collect();
    let n = chars.len();
    let mut stack: Vec<char> = Vec::new();
    let mut saw_structure = false;
    let mut last_sig_char: Option<char> = None;
    let mut i = 0usize;
    let is_rust = ext == "rs";

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        if ch == '/' && nxt == '/' {
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        if ch == '/' && nxt == '*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if chars[i] == '/' && i + 1 < n && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return None;
            }
            continue;
        }

        let prev_is_ident =
            i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');

        if is_rust && !prev_is_ident && matches!(ch, 'r' | 'b' | 'c') {
            let hashes_start = if matches!(ch, 'b' | 'c') && nxt == 'r' {
                Some(i + 2)
            } else if ch == 'r' {
                Some(i + 1)
            } else {
                None
            };

            if let Some(hs) = hashes_start {
                let mut k = hs;
                while k < n && chars[k] == '#' {
                    k += 1;
                }
                if k < n && chars[k] == '"' {
                    let num_hashes = k - hs;
                    i = k + 1;
                    let mut closed_raw = false;
                    while i < n {
                        if chars[i] == '"' {
                            let matched = (0..num_hashes)
                                .all(|h_idx| i + 1 + h_idx < n && chars[i + 1 + h_idx] == '#');
                            if matched {
                                i += 1 + num_hashes;
                                closed_raw = true;
                                break;
                            }
                        }
                        i += 1;
                    }
                    if !closed_raw {
                        return None;
                    }
                    last_sig_char = Some('"');
                    continue;
                }
            }
        }

        if ch == '"' || (is_rust && !prev_is_ident && matches!(ch, 'b' | 'c') && nxt == '"') {
            i += if ch == '"' { 1 } else { 2 };
            let mut closed_str = false;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                } else if chars[i] == '"' {
                    i += 1;
                    closed_str = true;
                    break;
                } else {
                    i += 1;
                }
            }
            if !closed_str {
                return None;
            }
            last_sig_char = Some('"');
            continue;
        }

        if ch == '\'' || (is_rust && !prev_is_ident && ch == 'b' && nxt == '\'') {
            if ch == 'b' {
                i += 2;
                if i < n && chars[i] == '\\' {
                    let q = find_closing_quote(&chars, i + 2, 14)?;
                    i = q + 1;
                } else if i + 1 < n && chars[i] != '\n' && chars[i + 1] == '\'' {
                    i += 2;
                } else {
                    return None;
                }
                last_sig_char = Some('\'');
                continue;
            } else if is_rust {
                if i + 2 < n && chars[i + 1] != '\\' && chars[i + 1] != '\n' && chars[i + 2] == '\''
                {
                    i += 3;
                    last_sig_char = Some('\'');
                    continue;
                } else if i + 1 < n && chars[i + 1] == '\\' {
                    let q = find_closing_quote(&chars, i + 3, 16)?;
                    i = q + 1;
                    last_sig_char = Some('\'');
                    continue;
                }
                i += 1;
                last_sig_char = Some('\'');
                continue;
            } else {
                i += 1;
                let mut closed_sq = false;
                while i < n {
                    if chars[i] == '\\' {
                        i += 2;
                    } else if chars[i] == '\'' {
                        i += 1;
                        closed_sq = true;
                        break;
                    } else if chars[i] == '\n' {
                        return None;
                    } else {
                        i += 1;
                    }
                }
                if !closed_sq {
                    return None;
                }
                last_sig_char = Some('\'');
                continue;
            }
        }

        match ch {
            '{' | '(' | '[' => {
                stack.push(ch);
                if matches!(ch, '{' | '[') {
                    saw_structure = true;
                }
                last_sig_char = Some(ch);
                i += 1;
            }
            '}' | ')' | ']' => {
                let expected = match ch {
                    '}' => '{',
                    ')' => '(',
                    ']' => '[',
                    _ => unreachable!(),
                };
                if stack.pop() != Some(expected) {
                    return None;
                }
                last_sig_char = Some(ch);
                i += 1;
            }
            ';' => {
                saw_structure = true;
                last_sig_char = Some(';');
                i += 1;
            }
            other => {
                last_sig_char = Some(other);
                i += 1;
            }
        }
    }

    if !stack.is_empty() || !saw_structure {
        return None;
    }

    let last = last_sig_char?;
    let valid_end = match ext {
        "rs" | "c" | "cpp" | "h" | "hpp" | "java" | "go" | "css" => matches!(last, '}' | ';'),
        "json" => matches!(last, '}' | ']'),
        _ => matches!(last, '}' | ';' | ']' | ')'),
    };

    valid_end.then_some(end)
}

/// 閉じバッククォートが省略された TOML (`Cargo.toml` 等) が構文的に完結しているか検証する
fn check_valid_toml_prefix(lines: &[&str]) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 {
        return None;
    }

    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut saw_item = false;
    let mut last_code_line = "";

    for &raw_line in &lines[..end] {
        let s = raw_line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }

        let chars: Vec<char> = s.chars().collect();
        let mut in_dq = false;
        let mut in_sq = false;
        let mut comment_idx = s.len();
        let mut byte_pos = 0usize;
        let mut j = 0usize;

        while j < chars.len() {
            let c = chars[j];
            let c_len = c.len_utf8();
            if in_dq {
                if c == '\\' {
                    if j + 1 < chars.len() {
                        byte_pos += c_len + chars[j + 1].len_utf8();
                        j += 2;
                        continue;
                    } else {
                        return None;
                    }
                } else if c == '"' {
                    in_dq = false;
                }
            } else if in_sq {
                if c == '\'' {
                    in_sq = false;
                }
            } else {
                match c {
                    '#' => {
                        comment_idx = byte_pos;
                        break;
                    }
                    '"' => in_dq = true,
                    '\'' => in_sq = true,
                    '[' => bracket_depth += 1,
                    ']' => {
                        bracket_depth -= 1;
                        if bracket_depth < 0 {
                            return None;
                        }
                    }
                    '{' => brace_depth += 1,
                    '}' => {
                        brace_depth -= 1;
                        if brace_depth < 0 {
                            return None;
                        }
                    }
                    _ => {}
                }
            }
            byte_pos += c_len;
            j += 1;
        }

        if in_dq || in_sq {
            return None;
        }

        let code_part = s[..comment_idx].trim();
        if code_part.is_empty() {
            continue;
        }
        last_code_line = code_part;

        if bracket_depth == 0 && brace_depth == 0 {
            if (code_part.starts_with('[') && code_part.ends_with(']')) || code_part.contains('=')
            {
                if code_part.ends_with('=') {
                    return None;
                }
                saw_item = true;
            } else if !matches!(code_part, "]" | "}") {
                return None;
            }
        }
    }

    if !saw_item || bracket_depth != 0 || brace_depth != 0 {
        return None;
    }
    if last_code_line.ends_with('=') || last_code_line.ends_with(',') {
        return None;
    }
    Some(end)
}

/// 閉じバッククォートが省略されたシェルコマンド提案が完結しているか検証する
fn check_valid_shell_cmd(lines: &[&str]) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 || end > 20 {
        return None;
    }

    let mut last_cmd = "";
    for &raw_line in &lines[..end] {
        let s = raw_line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if s.chars().next().is_some_and(|ch| !ch.is_ascii()) {
            return None;
        }

        let chars: Vec<char> = s.chars().collect();
        let mut in_dq = false;
        let mut in_sq = false;
        let mut j = 0usize;
        while j < chars.len() {
            let c = chars[j];
            if in_dq {
                if c == '\\' {
                    j += 2;
                    continue;
                } else if c == '"' {
                    in_dq = false;
                }
            } else if in_sq {
                if c == '\'' {
                    in_sq = false;
                }
            } else if c == '"' {
                in_dq = true;
            } else if c == '\'' {
                in_sq = true;
            }
            j += 1;
        }
        if in_dq || in_sq {
            return None;
        }
        last_cmd = s;
    }

    if last_cmd.is_empty()
        || last_cmd.ends_with('\\')
        || last_cmd.ends_with('^')
        || last_cmd.ends_with('|')
        || last_cmd.ends_with('&')
    {
        return None;
    }

    Some(end)
}

fn validate_unclosed_file_lines(
    target_path: &str,
    lines: &[&str],
    followed_by_next_proposal: bool,
) -> Option<usize> {
    let ext = file_extension_lower(target_path);
    match ext.as_str() {
        "rs" | "json" | "js" | "ts" | "jsx" | "tsx" | "c" | "cpp" | "h" | "hpp" | "java"
        | "go" | "css" => check_balanced_code_prefix(lines, &ext),
        "toml" => check_valid_toml_prefix(lines),
        _ if followed_by_next_proposal => {
            let end = lines.len();
            (end > 0 && lines.iter().any(|l| !l.trim().is_empty())).then_some(end)
        }
        _ => None,
    }
}

fn parse_proposal_open(trimmed: &str) -> Option<(usize, ProposalKind, String)> {
    let ticks = count_leading_backticks(trimmed);
    if ticks < 3 {
        return None;
    }
    let rest = trimmed[ticks..].trim();
    if rest.is_empty() {
        return None;
    }
    let rest_clean = rest.trim_end_matches('`').trim();
    if rest_clean.is_empty() {
        return None;
    }

    if let Some(after_file) = rest_clean.strip_prefix("file:") {
        let path = after_file.trim().trim_matches('"').trim_matches('\'');
        return (!path.is_empty()).then(|| (ticks, ProposalKind::WriteFile, path.to_string()));
    }

    if rest_clean == "cmd" {
        return Some((ticks, ProposalKind::RunShell, String::new()));
    }

    if let Some((lang, after)) = rest_clean.split_once(':') {
        let after_clean = after.trim().trim_matches('"').trim_matches('\'');
        if let Some(after_file) = after_clean.strip_prefix("file:") {
            let p = after_file.trim().trim_matches('"').trim_matches('\'');
            if !p.is_empty() {
                return Some((ticks, ProposalKind::WriteFile, p.to_string()));
            }
        } else if is_known_code_lang(lang)
            && !after_clean.is_empty()
            && !after_clean.contains(' ')
            && (after_clean.contains('/')
                || after_clean.contains('\\')
                || after_clean.contains('.'))
        {
            return Some((ticks, ProposalKind::WriteFile, after_clean.to_string()));
        }
    }

    None
}

/// LLM 出力テキストから `file:` および `cmd` の提案コードブロックを抽出する
pub fn extract_raw_proposals(text: &str) -> Vec<RawProposal> {
    let lines: Vec<&str> = text.lines().collect();
    let n = lines.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < n {
        let trimmed = lines[i].trim();
        let Some((open_ticks, kind, header_target)) = parse_proposal_open(trimmed) else {
            i += 1;
            continue;
        };

        let allow_nested_md =
            kind == ProposalKind::WriteFile && is_markdown_or_text_target(&header_target);

        let mut seg_end = n;
        let mut inner_ticks: Option<usize> = None;
        for (k, &line_k) in lines.iter().enumerate().skip(i + 1) {
            let tk = line_k.trim();
            let pure = pure_backtick_count(tk);
            if allow_nested_md {
                if let Some(it) = inner_ticks {
                    if pure.is_some_and(|p| p >= it) {
                        inner_ticks = None;
                    }
                    continue;
                }
            }
            if parse_proposal_open(tk).is_some() {
                seg_end = k;
                break;
            }
            if allow_nested_md && pure.is_none() {
                let k_ticks = count_leading_backticks(tk);
                if (3..=open_ticks).contains(&k_ticks) && tk.len() > k_ticks {
                    inner_ticks = Some(k_ticks);
                }
            }
        }

        let followed_by_next_proposal = seg_end < n;
        let has_strict_outer_close = allow_nested_md
            && open_ticks >= 4
            && lines[(i + 1)..seg_end]
                .iter()
                .any(|l| pure_backtick_count(l.trim()).is_some_and(|p| p >= open_ticks));

        let mut body_lines: Vec<&str> = Vec::new();
        let mut closed = false;
        let mut inner_md_ticks: Option<usize> = None;
        let mut j = i + 1;

        let mut skipped_redundant_inner_lang = false;
        if !allow_nested_md && j < seg_end {
            let first_t = lines[j].trim();
            let ft = count_leading_backticks(first_t);
            if ft >= 3
                && pure_backtick_count(first_t).is_none()
                && parse_proposal_open(first_t).is_none()
                && is_known_code_lang(&first_t[ft..])
            {
                skipped_redundant_inner_lang = true;
                j += 1;
            }
        }

        while j < seg_end {
            let tj = lines[j].trim();
            let pure = pure_backtick_count(tj);

            if !allow_nested_md {
                if pure.is_some() {
                    closed = true;
                    j += 1;
                    if skipped_redundant_inner_lang {
                        while j < seg_end && lines[j].trim().is_empty() {
                            j += 1;
                        }
                        if j < seg_end && pure_backtick_count(lines[j].trim()).is_some() {
                            j += 1;
                        }
                    }
                    break;
                }
                body_lines.push(lines[j]);
                j += 1;
            } else if has_strict_outer_close {
                if pure.is_some_and(|p| p >= open_ticks) {
                    closed = true;
                    j += 1;
                    break;
                }
                body_lines.push(lines[j]);
                j += 1;
            } else {
                if let Some(it) = inner_md_ticks {
                    if pure.is_some_and(|p| p >= it) {
                        inner_md_ticks = None;
                    }
                    body_lines.push(lines[j]);
                    j += 1;
                    continue;
                }

                if pure.is_some() {
                    closed = true;
                    j += 1;
                    break;
                }

                let j_ticks = count_leading_backticks(tj);
                if (3..=open_ticks).contains(&j_ticks) && tj.len() > j_ticks {
                    inner_md_ticks = Some(j_ticks);
                }

                body_lines.push(lines[j]);
                j += 1;
            }
        }

        if !closed && !body_lines.is_empty() {
            let last_r = body_lines[body_lines.len() - 1].trim_end();
            let without_ticks = last_r.trim_end_matches('`');
            let trail_ticks = last_r.len().saturating_sub(without_ticks.len());
            if trail_ticks >= 3 {
                if without_ticks.trim().is_empty() {
                    body_lines.pop();
                } else {
                    let last_idx = body_lines.len() - 1;
                    body_lines[last_idx] = without_ticks;
                }
                closed = true;
            }
        }

        if !closed && !body_lines.is_empty() {
            let valid_len = match kind {
                ProposalKind::WriteFile => validate_unclosed_file_lines(
                    &header_target,
                    &body_lines,
                    followed_by_next_proposal,
                ),
                ProposalKind::RunShell => check_valid_shell_cmd(&body_lines),
            };
            if let Some(keep_n) = valid_len {
                body_lines.truncate(keep_n);
                closed = true;
            }
        }

        let mut body = body_lines.join("\n");
        if !body_lines.is_empty() {
            body.push('\n');
        }

        match kind {
            ProposalKind::WriteFile => {
                out.push(RawProposal {
                    kind: ProposalKind::WriteFile,
                    target: header_target,
                    content: body,
                    closed,
                });
            }
            ProposalKind::RunShell => {
                let cmd = body.trim().to_string();
                if !cmd.is_empty() {
                    out.push(RawProposal {
                        kind: ProposalKind::RunShell,
                        target: cmd.clone(),
                        content: cmd,
                        closed,
                    });
                }
            }
        }

        i = j;
    }

    out
}
