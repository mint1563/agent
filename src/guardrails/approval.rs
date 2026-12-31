use super::policy::{CommandDecision, WriteDecision};
use super::scoped_tier1::{format_fp_brief, ApprovalGrantStore, ScopedFingerprint};
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    AutoSafe,
    AutoSafeNonInteractive,
    PromptAll,
    DenyShell,
}

#[derive(Debug, Clone)]
pub struct PendingApprovalInfo {
    pub id: u64,
    pub site_key: String,
    pub kind: String,
    pub target: String,
    pub reason: String,
    pub scope_brief: String,
    pub detail: String,
    pub created_at_secs: u64,
}

struct PendingEntry {
    info: PendingApprovalInfo,
    responder: oneshot::Sender<bool>,
}

struct ApprovalPrompt {
    site_key: String,
    kind: String,
    target: String,
    reason: String,
    scope_brief: String,
    detail: String,
}

struct BrokerInner {
    queued_mode: bool,
    next_id: AtomicU64,
    waiting_count: AtomicUsize,
    pending: Mutex<BTreeMap<u64, PendingEntry>>,
    direct_prompt_lock: AsyncMutex<()>,
    state_notify: Arc<Notify>,
}

struct QueuedWaitGuard {
    inner: Arc<BrokerInner>,
    id: u64,
}

impl Drop for QueuedWaitGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.inner.pending.lock() {
            map.remove(&self.id);
        }
        self.inner.waiting_count.fetch_sub(1, Ordering::SeqCst);
        self.inner.state_notify.notify_waiters();
    }
}

/// 単体実行時の直接 `[y/N]` と、並列 Swarm 実行時のノンブロッキング承認キューを統合管理するブローカー
#[derive(Clone)]
pub struct ApprovalBroker {
    inner: Arc<BrokerInner>,
}

impl ApprovalBroker {
    /// 既存の `run` / `logs apply` 用（その場で `[y/N]` を入力）
    pub fn interactive() -> Self {
        Self::new(false)
    }

    /// 並列 `swarm` 用（承認待ちエージェントだけを待機させ、他エージェントとリアルタイム入力を継続）
    pub fn queued() -> Self {
        Self::new(true)
    }

    fn new(queued_mode: bool) -> Self {
        Self {
            inner: Arc::new(BrokerInner {
                queued_mode,
                next_id: AtomicU64::new(1),
                waiting_count: AtomicUsize::new(0),
                pending: Mutex::new(BTreeMap::new()),
                direct_prompt_lock: AsyncMutex::new(()),
                state_notify: Arc::new(Notify::new()),
            }),
        }
    }

    /// 現在 Tier-2 承認待ちで一時停止しているエージェント数
    pub fn waiting_count(&self) -> usize {
        self.inner.waiting_count.load(Ordering::SeqCst)
    }

    /// 承認待ち状態の変化をスケジューラへ即時通知するハンドル
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.state_notify)
    }

    /// 保留中の承認リクエスト一覧を取得
    pub fn list_pending(&self) -> Vec<PendingApprovalInfo> {
        let Ok(map) = self.inner.pending.lock() else {
            return Vec::new();
        };
        map.values().map(|e| e.info.clone()).collect()
    }

    /// 指定 ID の承認リクエスト詳細（diff 等）を取得
    pub fn get_pending(&self, id: u64) -> Option<PendingApprovalInfo> {
        let map = self.inner.pending.lock().ok()?;
        map.get(&id).map(|e| e.info.clone())
    }

    /// 指定 ID のリクエストを承認 (`true`) または却下 (`false`) して待機中エージェントを再開させる
    pub fn resolve(&self, id: u64, approve: bool) -> Option<PendingApprovalInfo> {
        let entry = {
            let mut map = self.inner.pending.lock().ok()?;
            map.remove(&id)?
        };
        let info = entry.info.clone();
        let _ = entry.responder.send(approve);
        self.inner.state_notify.notify_waiters();
        Some(info)
    }

    /// 保留中のリクエストが1件だけのときに ID 省略（`/y` や `/n`）で応答する
    pub fn resolve_single(
        &self,
        approve: bool,
    ) -> std::result::Result<PendingApprovalInfo, String> {
        let target_id = {
            let map = self
                .inner
                .pending
                .lock()
                .map_err(|_| "failed to lock approval queue".to_string())?;
            if map.is_empty() {
                return Err("現在承認待ちのリクエストはありません。".to_string());
            }
            if map.len() > 1 {
                let ids: Vec<String> = map.keys().map(|k| format!("#{k}")).collect();
                return Err(format!(
                    "複数の承認待ち ({}) があります。`/y <ID>`・`/n <ID>` または `/y all` を指定してください。",
                    ids.join(", ")
                ));
            }
            *map.keys().next().unwrap()
        };

        self.resolve(target_id, approve)
            .ok_or_else(|| "対象リクエストは既に解決済みです。".to_string())
    }

    /// 保留中の全リクエストを一括で承認または却下する
    pub fn resolve_all(&self, approve: bool) -> Vec<PendingApprovalInfo> {
        let entries: Vec<PendingEntry> = {
            let Ok(mut map) = self.inner.pending.lock() else {
                return Vec::new();
            };
            let keys: Vec<u64> = map.keys().copied().collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };

        let mut resolved = Vec::with_capacity(entries.len());
        for entry in entries {
            resolved.push(entry.info);
            let _ = entry.responder.send(approve);
        }
        if !resolved.is_empty() {
            self.inner.state_notify.notify_waiters();
        }
        resolved
    }

    async fn request_approval(&self, req: ApprovalPrompt, prompt_label: &str) -> Result<bool> {
        if !self.inner.queued_mode {
            let _lock = self.inner.direct_prompt_lock.lock().await;
            eprintln!("\n[TIER-2 HUMAN VERIFICATION REQUIRED: {}]", req.kind);
            eprintln!("  agent  : {}", req.site_key);
            eprintln!("  reason : {}", req.reason);
            eprintln!("  scope  : {}", req.scope_brief);
            eprintln!("  target : {}", req.target);
            if !req.detail.trim().is_empty() {
                eprintln!("{}", req.detail);
            }
            return prompt_yes_no_async(prompt_label.to_string()).await;
        }

        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let (tx, rx) = oneshot::channel::<bool>();

        let info = PendingApprovalInfo {
            id,
            site_key: req.site_key,
            kind: req.kind,
            target: req.target,
            reason: req.reason,
            scope_brief: req.scope_brief,
            detail: req.detail,
            created_at_secs: now,
        };

        {
            let mut map = self
                .inner
                .pending
                .lock()
                .map_err(|_| anyhow::anyhow!("approval queue mutex poisoned"))?;
            map.insert(
                id,
                PendingEntry {
                    info: info.clone(),
                    responder: tx,
                },
            );
        }

        self.inner.waiting_count.fetch_add(1, Ordering::SeqCst);
        let _wait_guard = QueuedWaitGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        self.inner.state_notify.notify_waiters();

        eprintln!(
            "\n>> [TIER-2 APPROVAL QUEUED #{id}] ({}) `{}` — agent=`{}` (他エージェントは並列稼働継続中)",
            info.kind, info.target, info.site_key
        );
        eprintln!(
            "   詳細確認: `/show {id}` | 承認(以降同一条件をTier-1降格): `/y {id}` | 却下: `/n {id}`"
        );
        let _ = io::stderr().flush();

        match rx.await {
            Ok(approved) => Ok(approved),
            Err(_) => Ok(false),
        }
    }
}

async fn prompt_yes_no_async(prompt_label: String) -> Result<bool> {
    tokio::task::spawn_blocking(move || -> Result<bool> {
        eprint!("{prompt_label} [y/N]: ");
        io::stderr().flush()?;

        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(matches!(
            line.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    })
    .await
    .map_err(|e| anyhow::anyhow!("stdin prompt join failed: {e}"))?
}

pub async fn confirm_scoped_shell_decision(
    broker: &ApprovalBroker,
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    site_key: &str,
    command_display: &str,
    cwd: &str,
    stdin_preview: &str,
    decision: &CommandDecision,
    fp: &ScopedFingerprint,
) -> Result<()> {
    match decision {
        CommandDecision::Denied(reason) => {
            bail!("[TIER-3 BLOCKED] {reason}: `{command_display}`");
        }
        CommandDecision::AutoApproved { matched_rules }
        | CommandDecision::NeedsApproval { matched_rules, .. } => {
            if mode == ApprovalMode::DenyShell {
                bail!("[TIER-3 BLOCKED] shell execution disabled (mode=deny): `{command_display}`");
            }

            if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
                println!(
                    "[TIER-1 DEMOTED AUTO-APPROVED: SHELL] unchanged site/code/input ({}) -> `{command_display}`",
                    format_fp_brief(fp)
                );
                return Ok(());
            }

            if mode == ApprovalMode::AutoSafeNonInteractive {
                bail!(
                    "[TIER-2 SKIPPED (non-interactive)] human review required ({}): `{command_display}`",
                    format_fp_brief(fp)
                );
            }

            let mut detail = format!(
                "  cwd       : {cwd}\n  whitelist : {}",
                matched_rules.join(", ")
            );
            if !stdin_preview.is_empty() {
                detail.push_str(&format!("\n  stdin     : {stdin_preview}"));
            }

            let approved = broker
                .request_approval(
                    ApprovalPrompt {
                        site_key: site_key.to_string(),
                        kind: "SHELL".to_string(),
                        target: command_display.to_string(),
                        reason: format!("whitelist ({})", matched_rules.join(", ")),
                        scope_brief: format_fp_brief(fp),
                        detail,
                    },
                    "Approve and demote ONLY this (site + code + input) to Tier-1?",
                )
                .await?;

            if approved {
                store.record_approval(fp, workspace_root, command_display)?;
                Ok(())
            } else {
                bail!("shell execution rejected by user");
            }
        }
    }
}

pub async fn confirm_scoped_write_decision(
    broker: &ApprovalBroker,
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    site_key: &str,
    display_path: &str,
    diff_preview: &str,
    decision: &WriteDecision,
    fp: &ScopedFingerprint,
) -> Result<()> {
    let reason = match decision {
        WriteDecision::AutoApproved => "file write",
        WriteDecision::NeedsApproval(r) => r.as_str(),
    };

    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        println!(
            "[TIER-1 DEMOTED AUTO-APPROVED: WRITE] unchanged site/code/input ({}) -> `{display_path}`",
            format_fp_brief(fp)
        );
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({})",
            format_fp_brief(fp)
        );
    }

    let detail = format!("--- diff preview ---\n{diff_preview}--------------------");
    let approved = broker
        .request_approval(
            ApprovalPrompt {
                site_key: site_key.to_string(),
                kind: "FILE WRITE".to_string(),
                target: display_path.to_string(),
                reason: reason.to_string(),
                scope_brief: format_fp_brief(fp),
                detail,
            },
            "Approve writing this file and demote ONLY this state to Tier-1?",
        )
        .await?;

    if approved {
        store.record_approval(fp, workspace_root, &format!("write:{display_path}"))?;
        Ok(())
    } else {
        bail!("write to `{display_path}` rejected by user");
    }
}

pub async fn confirm_scoped_read_decision(
    broker: &ApprovalBroker,
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    site_key: &str,
    op_label: &str,
    display_path: &str,
    fp: &ScopedFingerprint,
) -> Result<()> {
    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        println!(
            "[TIER-1 DEMOTED AUTO-APPROVED: {op_label}] unchanged site/input ({}) -> `{display_path}`",
            format_fp_brief(fp)
        );
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({})",
            format_fp_brief(fp)
        );
    }

    let approved = broker
        .request_approval(
            ApprovalPrompt {
                site_key: site_key.to_string(),
                kind: op_label.to_string(),
                target: display_path.to_string(),
                reason: format!("{op_label} requires initial verification"),
                scope_brief: format_fp_brief(fp),
                detail: String::new(),
            },
            "Approve reading this target and demote while unchanged to Tier-1?",
        )
        .await?;

    if approved {
        store.record_approval(fp, workspace_root, &format!("{op_label}:{display_path}"))?;
        Ok(())
    } else {
        bail!("{op_label} `{display_path}` rejected by user");
    }
}
