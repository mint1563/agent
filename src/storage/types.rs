use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::PathBuf;

macro_rules! define_str_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($variant:ident => $str_val:literal),+ $(,)?
        }
        fallback => $fallback:ident
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $str_val),+
                }
            }

            pub fn from_str_lossy(s: &str) -> Self {
                match s.trim() {
                    $($str_val => Self::$variant,)+
                    _ => Self::$fallback,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.as_str().fmt(f)
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.as_str() == *other
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer)?;
                Ok(Self::from_str_lossy(&s))
            }
        }
    };
}

define_str_enum! {
    /// 実行モード（3役合議モード / 単体ツール呼び出しループモード / メモリ整理モード）
    pub enum RunMode {
        Council => "council",
        AgentLoop => "agent_loop",
        MemoryOrganize => "memory_organize",
    }
    fallback => Council
}

impl From<&str> for RunMode {
    fn from(s: &str) -> Self {
        Self::from_str_lossy(s)
    }
}

define_str_enum! {
    /// 実行ランの状態
    pub enum RunStatus {
        Running => "running",
        Completed => "completed",
        Failed => "failed",
        Legacy => "legacy",
    }
    fallback => Running
}

define_str_enum! {
    /// 提案アクションの種別（workspace / memory / output / shell / pure_calc）
    pub enum ProposalKind {
        WriteFile => "write_file",
        WriteMemory => "write_memory",
        DeleteMemory => "delete_memory",
        WriteOutput => "write_output",
        RunShell => "run_shell",
        PureCalc => "pure_calc",
    }
    fallback => WriteFile
}

impl ProposalKind {
    pub fn is_file_mutation(self) -> bool {
        matches!(
            self,
            Self::WriteFile | Self::WriteMemory | Self::DeleteMemory | Self::WriteOutput
        )
    }
}

define_str_enum! {
    /// 個別提案の適用ステータス
    pub enum ProposalStatus {
        Proposed => "proposed",
        Applied => "applied",
        SkippedIdentical => "skipped_identical",
        Failed => "failed",
        RolledBack => "rolled_back",
    }
    fallback => Proposed
}

impl ProposalStatus {
    pub fn is_done(self) -> bool {
        matches!(self, Self::Applied | Self::SkippedIdentical)
    }
}

#[derive(Debug, Clone)]
pub struct RawProposal {
    pub kind: ProposalKind,
    pub target: String,
    pub content: String,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    pub seq: usize,
    pub round: usize,
    pub role: String,
    pub model: String,
    pub ts_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_eval_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_count: Option<u64>,
    #[serde(default)]
    pub truncated_by_repetition: bool,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub index: usize,
    pub kind: ProposalKind,
    pub target: String,
    pub payload: String,
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_rel_path: Option<String>,
    #[serde(default)]
    pub existed_before: bool,
    pub status: ProposalStatus,
    pub applied: bool,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMeta {
    pub schema_version: u32,
    pub id: String,
    #[serde(default)]
    pub task_id: String,
    pub mode: RunMode,
    pub status: RunStatus,
    pub created_at_unix_secs: u64,
    pub updated_at_unix_secs: u64,
    pub workspace_root: String,
    pub task: String,
    pub turn_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from_run_id: Option<String>,
    #[serde(default)]
    pub resume_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_rel_path: Option<String>,
    #[serde(default)]
    pub proposals: Vec<ProposalRecord>,
    #[serde(default)]
    pub final_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunListEntry {
    pub id: String,
    pub mode: RunMode,
    pub status: RunStatus,
    pub turn_count: usize,
    pub proposal_total: usize,
    pub proposal_applied: usize,
    pub resume_count: usize,
    pub task: String,
}

pub struct ApplyOutcome {
    pub saved_dir: PathBuf,
    pub lines: Vec<String>,
}

/// Unix 秒を外部クレートなしで `YYYY-MM-DD HH:MM:SS JST` へ変換する
pub fn format_unix_jst(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "N/A".to_string();
    }
    let jst_secs = unix_secs.saturating_add(9 * 3600);
    let days = jst_secs / 86_400;
    let rem = jst_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} JST")
}

/// パス文字列をステージング・スナップショット用の安全なファイル名へ変換する
pub fn sanitize_filename(rel_path: &str) -> String {
    let mut s = String::with_capacity(rel_path.len());
    for ch in rel_path.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        "target".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}
