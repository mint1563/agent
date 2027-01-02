use super::types::{ProposalKind, RawProposal};

const KNOWN_CODE_LANGS: &[&str] = &[
    "rust",
    "rs",
    "toml",
    "json",
    "markdown",
    "md",
    "powershell",
    "ps1",
    "sh",
    "bash",
    "bat",
    "txt",
    "yaml",
    "yml",
    "python",
    "py",
    "javascript",
    "js",
    "typescript",
    "ts",
    "html",
    "css",
    "svg",
    "xml",
    "csv",
    "mermaid",
    "mmd",
    "dot",
    "sql",
    "c",
    "cpp",
    "h",
    "hpp",
    "java",
    "go",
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

fn clean_target_path(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn parse_zone_prefixed_target(s: &str) -> Option<(ProposalKind, String)> {
    for (prefix, kind) in [
        ("memory_delete:", ProposalKind::DeleteMemory),
        ("delete_memory:", ProposalKind::DeleteMemory),
        ("memory:", ProposalKind::WriteMemory),
        ("agent-memory:", ProposalKind::WriteMemory),
        ("output:", ProposalKind::WriteOutput),
        ("outputs:", ProposalKind::WriteOutput),
        ("file:", ProposalKind::WriteFile),
        ("workspace:", ProposalKind::WriteFile),
        ("agent-workspace:", ProposalKind::WriteFile),
    ] {
        if s.len() > prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let path = clean_target_path(&s[prefix.len()..]);
            if !path.is_empty() {
                return Some((kind, path));
            }
        }
    }
    None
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

    if let Some((kind, path)) = parse_zone_prefixed_target(rest_clean) {
        return Some((ticks, kind, path));
    }

    if rest_clean.eq_ignore_ascii_case("cmd") {
        return Some((ticks, ProposalKind::RunShell, String::new()));
    }

    if rest_clean.eq_ignore_ascii_case("calc") || rest_clean.eq_ignore_ascii_case("pure_calc") {
        return Some((ticks, ProposalKind::PureCalc, String::new()));
    }

    if let Some((lang, after)) = rest_clean.split_once(':') {
        let after_clean = clean_target_path(after);
        if let Some((kind, path)) = parse_zone_prefixed_target(&after_clean) {
            return Some((ticks, kind, path));
        } else if is_known_code_lang(lang)
            && !after_clean.is_empty()
            && !after_clean.contains(' ')
            && (after_clean.contains('/')
                || after_clean.contains('\\')
                || after_clean.contains('.'))
        {
            return Some((ticks, ProposalKind::WriteFile, after_clean));
        }
    }

    None
}

/// LLM 出力テキストから `file:` / `memory:` / `memory_delete:` / `output:` / `cmd` / `calc` の提案ブロックを抽出する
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

        let allow_nested_md = matches!(
            kind,
            ProposalKind::WriteFile | ProposalKind::WriteMemory | ProposalKind::WriteOutput
        ) && is_markdown_or_text_target(&header_target);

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

        let mut body = body_lines.join("\n");
        if !body_lines.is_empty() {
            body.push('\n');
        }

        match kind {
            ProposalKind::WriteFile | ProposalKind::WriteMemory | ProposalKind::WriteOutput => {
                out.push(RawProposal {
                    kind,
                    target: header_target,
                    content: body,
                    closed,
                });
            }
            ProposalKind::DeleteMemory => {
                out.push(RawProposal {
                    kind: ProposalKind::DeleteMemory,
                    target: header_target,
                    content: body.trim().to_string(),
                    closed,
                });
            }
            ProposalKind::RunShell | ProposalKind::PureCalc => {
                let expr_or_cmd = body.trim().to_string();
                if !expr_or_cmd.is_empty() {
                    out.push(RawProposal {
                        kind,
                        target: expr_or_cmd.clone(),
                        content: expr_or_cmd,
                        closed,
                    });
                }
            }
        }

        i = j;
    }

    out
}
