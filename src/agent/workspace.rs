use crate::guardrails::policy::PolicyEngine;
use std::path::Path;

pub fn build_workspace_context(policy: &PolicyEngine, task: &str) -> String {
    let root = policy.workspace_root();
    let mut files = Vec::new();
    collect_workspace_files(root, root, 0, &mut files);
    files.sort();

    let os_hint = if cfg!(target_os = "windows") {
        "windows (cmd.exe)"
    } else {
        std::env::consts::OS
    };

    let mut ctx = String::new();
    ctx.push_str(&format!("Runtime OS: {os_hint}\nWorkspace files:\n"));
    for f in files.iter().take(80) {
        ctx.push_str(&format!("- {f}\n"));
    }

    let cargo = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_default()
        .lines()
        .take(50)
        .collect::<Vec<_>>()
        .join("\n");
    if !cargo.is_empty() {
        ctx.push_str(&format!("\nCargo.toml (head):\n{cargo}\n"));
    }

    let mut attached = 0usize;
    for rel in &files {
        if rel == "Cargo.toml" || attached >= 3 {
            continue;
        }
        let file_name = Path::new(rel)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if task.contains(rel.as_str()) || (!file_name.is_empty() && task.contains(file_name)) {
            if let Ok(raw) = std::fs::read_to_string(root.join(rel)) {
                let snippet: String = raw.lines().take(150).collect::<Vec<_>>().join("\n");
                let masked = policy.mask_secrets(&snippet);
                ctx.push_str(&format!("\nFile `{rel}` (head):\n{masked}\n"));
                attached += 1;
            }
        }
    }

    ctx
}

fn collect_workspace_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let is_temp_helper = (name.starts_with("project_bundle") && name.ends_with(".txt"))
            || ((name.starts_with("apply_updates")
                || name.starts_with("apply_phase")
                || name.starts_with("apply_fence"))
                && (name.ends_with(".sh") || name.ends_with(".ps1")));

        // src/agent/workspace.rs の collect_workspace_files 内 `if matches!(...)` の直前・条件を以下に更新
        let name_low = name.to_ascii_lowercase();
        let is_secret_or_internal = name_low == ".env"
            || name_low.starts_with(".env.")
            || name_low.ends_with(".local.toml")
            || name_low == ".cargo";

        if matches!(
            name.as_str(),
            ".git" | "target" | "data" | "old_update" | "patch"
        ) || is_temp_helper
            || is_secret_or_internal
        {
            continue;
        }
        if path.is_dir() {
            collect_workspace_files(root, &path, depth + 1, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}
