use super::policy::{CommandDecision, WriteDecision};
use super::scoped_tier1::{format_fp_brief, ApprovalGrantStore, ScopedFingerprint};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};

const MAX_EVENT_HISTORY: usize = 256;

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

impl PendingApprovalInfo {
    /// リクエスト発生からの経過秒数を返す（GUI の待機時間表示用）
    pub fn elapsed_secs(&self) -> u64 {
        now_unix_secs().saturating_sub(self.created_at_secs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalEventKind {
    /// 承認済みの (箇所 + コード + 入力) と一致したため Tier-1 自動降格で通過
    Tier1DemotedAuto,
    /// Tier-2 承認キューへ追加（人間の確認待ち）
    QueuedForHuman,
    /// 人間が承認（ワークスペース外DBへ記録し次回から Tier-1 降格）
    ApprovedByHuman,
    /// 人間が却下
    RejectedByHuman,
    /// 非対話モードにより Tier-2 をスキップ
    SkippedNonInteractive,
    /// Tier-3 または DenyShell によりブロック
    BlockedTier3,
}

impl ApprovalEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tier1DemotedAuto => "tier1_demoted_auto",
            Self::QueuedForHuman => "queued_for_human",
            Self::ApprovedByHuman => "approved_by_human",
            Self::RejectedByHuman => "rejected_by_human",
            Self::SkippedNonInteractive => "skipped_non_interactive",
            Self::BlockedTier3 => "blocked_tier3",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalEvent {
    pub seq: u64,
    pub ts_unix_secs: u64,
    pub request_id: Option<u64>,
    pub event_kind: ApprovalEventKind,
    pub site_key: String,
    pub action_kind: String,
    pub target: String,
    pub scope_brief: String,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrokerStyle {
    /// 単体 CLI モード（標準入力で直接 `[y/N]` 確認）
    DirectCli,
    /// 並列 CLI Swarm モード（非同期キュー＋ターミナル案内出力あり）
    QueuedCli,
    /// `agent-gui` 組み込みモード（非同期キュー＋ターミナル出力なし）
    QueuedGui,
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
    style: BrokerStyle,
    next_id: AtomicU64,
    next_event_seq: AtomicU64,
    revision: AtomicU64,
    waiting_count: AtomicUsize,
    pending: Mutex<BTreeMap<u64, PendingEntry>>,
    events: Mutex<VecDeque<ApprovalEvent>>,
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
        self.inner.bump_revision_and_notify();
    }
}

impl BrokerInner {
    fn bump_revision_and_notify(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.state_notify.notify_waiters();
    }

    fn record_event(
        &self,
        request_id: Option<u64>,
        event_kind: ApprovalEventKind,
        site_key: &str,
        action_kind: &str,
        target: &str,
        scope_brief: &str,
        note: impl Into<String>,
    ) {
        let seq = self.next_event_seq.fetch_add(1, Ordering::SeqCst);
        let ev = ApprovalEvent {
            seq,
            ts_unix_secs: now_unix_secs(),
            request_id,
            event_kind,
            site_key: site_key.to_string(),
            action_kind: action_kind.to_string(),
            target: target.to_string(),
            scope_brief: scope_brief.to_string(),
            note: note.into(),
        };
        if let Ok(mut q) = self.events.lock() {
            if q.len() >= MAX_EVENT_HISTORY {
                q.pop_front();
            }
            q.push_back(ev);
        }
        self.bump_revision_and_notify();
    }
}

/// 単体 CLI 実行時の直接 `[y/N]` と、並列 Swarm / GUI 実行時のノンブロッキング承認キューを統合管理するブローカー
#[derive(Clone)]
pub struct ApprovalBroker {
    inner: Arc<BrokerInner>,
}

impl ApprovalBroker {
    /// 既存の `run` / `logs apply` 用（その場で `[y/N]` を入力）
    pub fn interactive() -> Self {
        Self::new(BrokerStyle::DirectCli)
    }

    /// CLI の並列 `swarm` 用（承認待ちエージェントだけを待機させ、ターミナルに操作案内を表示）
    pub fn queued() -> Self {
        Self::new(BrokerStyle::QueuedCli)
    }

    /// `agent-gui` 連携用（ターミナル出力を行わず、GUI パネルから非同期に承認・却下を制御）
    pub fn gui_queued() -> Self {
        Self::new(BrokerStyle::QueuedGui)
    }

    fn new(style: BrokerStyle) -> Self {
        Self {
            inner: Arc::new(BrokerInner {
                style,
                next_id: AtomicU64::new(1),
                next_event_seq: AtomicU64::new(1),
                revision: AtomicU64::new(1),
                waiting_count: AtomicUsize::new(0),
                pending: Mutex::new(BTreeMap::new()),
                events: Mutex::new(VecDeque::with_capacity(MAX_EVENT_HISTORY)),
                direct_prompt_lock: AsyncMutex::new(()),
                state_notify: Arc::new(Notify::new()),
            }),
        }
    }

    pub fn is_gui_mode(&self) -> bool {
        self.inner.style == BrokerStyle::QueuedGui
    }

    /// 現在 Tier-2 承認待ちで一時停止しているエージェント数
    pub fn waiting_count(&self) -> usize {
        self.inner.waiting_count.load(Ordering::SeqCst)
    }

    /// キューまたはイベント履歴が変化するたびに増加するリビジョン番号（GUI の軽量差分検知用）
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::SeqCst)
    }

    /// 承認待ち状態やイベントの変化をスケジューラ／GUI ブリッジへ即時通知するハンドル
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.state_notify)
    }

    /// 保留中の承認リクエスト一覧を取得（ID 昇順）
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

    /// 直近の承認・Tier-1自動降格・ブロックイベント履歴を新しい順で取得
    pub fn recent_events(&self, limit: usize) -> Vec<ApprovalEvent> {
        let Ok(q) = self.inner.events.lock() else {
            return Vec::new();
        };
        q.iter().rev().take(limit.max(1)).cloned().collect()
    }

    /// 指定 ID のリクエストを承認 (`true`) または却下 (`false`) して待機中エージェントを再開させる
    pub fn resolve(&self, id: u64, approve: bool) -> Option<PendingApprovalInfo> {
        let entry = {
            let mut map = self.inner.pending.lock().ok()?;
            map.remove(&id)?
        };
        let info = entry.info.clone();
        let _ = entry.responder.send(approve);
        self.inner.bump_revision_and_notify();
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
            self.inner.bump_revision_and_notify();
        }
        resolved
    }

    async fn request_approval(
        &self,
        req: ApprovalPrompt,
        prompt_label: &str,
    ) -> Result<(Option<u64>, bool)> {
        if self.inner.style == BrokerStyle::DirectCli {
            let _lock = self.inner.direct_prompt_lock.lock().await;
            eprintln!("\n[TIER-2 HUMAN VERIFICATION REQUIRED: {}]", req.kind);
            eprintln!("  agent  : {}", req.site_key);
            eprintln!("  reason : {}", req.reason);
            eprintln!("  scope  : {}", req.scope_brief);
            eprintln!("  target : {}", req.target);
            if !req.detail.trim().is_empty() {
                eprintln!("{}", req.detail);
            }
            let approved = prompt_yes_no_async(prompt_label.to_string()).await?;
            return Ok((None, approved));
        }

        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let now = now_unix_secs();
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

        self.inner.record_event(
            Some(id),
            ApprovalEventKind::QueuedForHuman,
            &info.site_key,
            &info.kind,
            &info.target,
            &info.scope_brief,
            &info.reason,
        );

        if self.inner.style == BrokerStyle::QueuedCli {
            eprintln!(
                "\n>> [TIER-2 APPROVAL QUEUED #{id}] ({}, wait={}s) `{}` — agent=`{}` (他エージェントは並列稼働継続中)",
                info.kind,
                info.elapsed_secs(),
                info.target,
                info.site_key
            );
            eprintln!(
                "   詳細確認: `/show {id}` | 承認(以降同一条件をTier-1降格): `/y {id}` | 却下: `/n {id}`"
            );
            let _ = io::stderr().flush();
        }

        let approved = rx.await.unwrap_or(false);
        Ok((Some(id), approved))
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
    let scope_brief = format_fp_brief(fp);
    match decision {
        CommandDecision::Denied(reason) => {
            broker.inner.record_event(
                None,
                ApprovalEventKind::BlockedTier3,
                site_key,
                "SHELL",
                command_display,
                &scope_brief,
                reason.as_str(),
            );
            bail!("[TIER-3 BLOCKED] {reason}: `{command_display}`");
        }
        CommandDecision::AutoApproved { matched_rules }
        | CommandDecision::NeedsApproval { matched_rules, .. } => {
            if mode == ApprovalMode::DenyShell {
                broker.inner.record_event(
                    None,
                    ApprovalEventKind::BlockedTier3,
                    site_key,
                    "SHELL",
                    command_display,
                    &scope_brief,
                    "shell execution disabled (mode=deny)",
                );
                bail!("[TIER-3 BLOCKED] shell execution disabled (mode=deny): `{command_display}`");
            }

            if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
                broker.inner.record_event(
                    None,
                    ApprovalEventKind::Tier1DemotedAuto,
                    site_key,
                    "SHELL",
                    command_display,
                    &scope_brief,
                    "unchanged site/code/input",
                );
                if !broker.is_gui_mode() {
                    println!(
                        "[TIER-1 DEMOTED AUTO-APPROVED: SHELL] unchanged site/code/input ({scope_brief}) -> `{command_display}`"
                    );
                }
                return Ok(());
            }

            if mode == ApprovalMode::AutoSafeNonInteractive {
                broker.inner.record_event(
                    None,
                    ApprovalEventKind::SkippedNonInteractive,
                    site_key,
                    "SHELL",
                    command_display,
                    &scope_brief,
                    "non-interactive skip",
                );
                bail!(
                    "[TIER-2 SKIPPED (non-interactive)] human review required ({scope_brief}): `{command_display}`"
                );
            }

            let mut detail = format!(
                "  cwd       : {cwd}\n  whitelist : {}",
                matched_rules.join(", ")
            );
            if !stdin_preview.is_empty() {
                detail.push_str(&format!("\n  stdin     : {stdin_preview}"));
            }

            let (req_id, approved) = broker
                .request_approval(
                    ApprovalPrompt {
                        site_key: site_key.to_string(),
                        kind: "SHELL".to_string(),
                        target: command_display.to_string(),
                        reason: format!("whitelist ({})", matched_rules.join(", ")),
                        scope_brief: scope_brief.clone(),
                        detail,
                    },
                    "Approve and demote ONLY this (site + code + input) to Tier-1?",
                )
                .await?;

            if approved {
                store.record_approval(fp, workspace_root, command_display)?;
                broker.inner.record_event(
                    req_id,
                    ApprovalEventKind::ApprovedByHuman,
                    site_key,
                    "SHELL",
                    command_display,
                    &scope_brief,
                    "approved & demoted to Tier-1 while unchanged",
                );
                Ok(())
            } else {
                broker.inner.record_event(
                    req_id,
                    ApprovalEventKind::RejectedByHuman,
                    site_key,
                    "SHELL",
                    command_display,
                    &scope_brief,
                    "rejected by reviewer",
                );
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
    let scope_brief = format_fp_brief(fp);
    let reason = match decision {
        WriteDecision::AutoApproved => "file write",
        WriteDecision::NeedsApproval(r) => r.as_str(),
    };

    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        broker.inner.record_event(
            None,
            ApprovalEventKind::Tier1DemotedAuto,
            site_key,
            "FILE WRITE",
            display_path,
            &scope_brief,
            "unchanged site/code/input",
        );
        if !broker.is_gui_mode() {
            println!(
                "[TIER-1 DEMOTED AUTO-APPROVED: WRITE] unchanged site/code/input ({scope_brief}) -> `{display_path}`"
            );
        }
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        broker.inner.record_event(
            None,
            ApprovalEventKind::SkippedNonInteractive,
            site_key,
            "FILE WRITE",
            display_path,
            &scope_brief,
            "non-interactive skip",
        );
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({scope_brief})"
        );
    }

    let detail = format!("--- diff preview ---\n{diff_preview}--------------------");
    let (req_id, approved) = broker
        .request_approval(
            ApprovalPrompt {
                site_key: site_key.to_string(),
                kind: "FILE WRITE".to_string(),
                target: display_path.to_string(),
                reason: reason.to_string(),
                scope_brief: scope_brief.clone(),
                detail,
            },
            "Approve writing this file and demote ONLY this state to Tier-1?",
        )
        .await?;

    if approved {
        store.record_approval(fp, workspace_root, &format!("write:{display_path}"))?;
        broker.inner.record_event(
            req_id,
            ApprovalEventKind::ApprovedByHuman,
            site_key,
            "FILE WRITE",
            display_path,
            &scope_brief,
            "approved & demoted to Tier-1 while unchanged",
        );
        Ok(())
    } else {
        broker.inner.record_event(
            req_id,
            ApprovalEventKind::RejectedByHuman,
            site_key,
            "FILE WRITE",
            display_path,
            &scope_brief,
            "rejected by reviewer",
        );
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
    let scope_brief = format_fp_brief(fp);

    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        broker.inner.record_event(
            None,
            ApprovalEventKind::Tier1DemotedAuto,
            site_key,
            op_label,
            display_path,
            &scope_brief,
            "unchanged site/input",
        );
        if !broker.is_gui_mode() {
            println!(
                "[TIER-1 DEMOTED AUTO-APPROVED: {op_label}] unchanged site/input ({scope_brief}) -> `{display_path}`"
            );
        }
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        broker.inner.record_event(
            None,
            ApprovalEventKind::SkippedNonInteractive,
            site_key,
            op_label,
            display_path,
            &scope_brief,
            "non-interactive skip",
        );
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({scope_brief})"
        );
    }

    let (req_id, approved) = broker
        .request_approval(
            ApprovalPrompt {
                site_key: site_key.to_string(),
                kind: op_label.to_string(),
                target: display_path.to_string(),
                reason: format!("{op_label} requires initial verification"),
                scope_brief: scope_brief.clone(),
                detail: String::new(),
            },
            "Approve reading this target and demote while unchanged to Tier-1?",
        )
        .await?;

    if approved {
        store.record_approval(fp, workspace_root, &format!("{op_label}:{display_path}"))?;
        broker.inner.record_event(
            req_id,
            ApprovalEventKind::ApprovedByHuman,
            site_key,
            op_label,
            display_path,
            &scope_brief,
            "approved & demoted to Tier-1 while unchanged",
        );
        Ok(())
    } else {
        broker.inner.record_event(
            req_id,
            ApprovalEventKind::RejectedByHuman,
            site_key,
            op_label,
            display_path,
            &scope_brief,
            "rejected by reviewer",
        );
        bail!("{op_label} `{display_path}` rejected by user");
    }
}
