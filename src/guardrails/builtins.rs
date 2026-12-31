/// 防御第2層（バイナリ内蔵・不変）: 無条件の自動実行（純粋計算のみを Tier-1 とするため OS コマンドは空にする）
pub const BUILTIN_AUTO_WHITELIST: &[&[&str]] = &[];

/// 防御第2層（バイナリ内蔵・不変）: 初回は人の手で [y/N] 確認し、(箇所 + コード + 入力) 不変時のみ Tier-1 降格を許可する上限リスト
pub const BUILTIN_PROMPT_WHITELIST: &[&[&str]] = &[
    &["cargo", "check"],
    &["cargo", "test"],
    &["cargo", "build"],
    &["cargo", "run"],
    &["cargo", "clippy"],
    &["cargo", "fmt"],
    &["cargo", "bench"],
    &["cargo", "doc"],
    &["cargo", "--version"],
    &["rustc", "--version"],
    &["git", "status"],
    &["git", "diff"],
    &["git", "log"],
    &["git", "branch"],
    &["cargo", "add"],
    &["cargo", "remove"],
    &["cargo", "update"],
    &["cargo", "clean"],
    &["cargo", "new"],
    &["cargo", "init"],
    &["cargo", "tree"],
    &["rustc"],
    &["rustfmt"],
    &["git", "add"],
    &["git", "commit"],
    &["git", "switch"],
    &["git", "checkout"],
    &["git", "restore"],
    &["git", "stash"],
    &["mkdir"],
    &["dir"],
    &["ls"],
    &["type"],
    &["cat"],
];

/// 防御第2層（バイナリ内蔵・不変）: 設定ファイルに関わらず常時ブロックする危険コマンドパターン
pub const BUILTIN_HARD_DENY_PATTERNS: &[&str] = &[
    "rm -rf",
    "mkfs",
    "dd ",
    "shutdown",
    "reboot",
    "rmdir /s",
    "rd /s",
    "del /s",
    "del /f",
    "del /q",
    "erase ",
    "format ",
    "diskpart",
    "cipher /w",
    "reg delete",
    "reg add",
    "sc delete",
    "sc stop",
    "bcdedit",
    "vssadmin",
    "takeown",
    "icacls",
    "net user",
    "net localgroup",
    "invoke-expression",
    "iex ",
    "encodedcommand",
    "-enc ",
];

/// 防御第1層（バイナリ内蔵・不変）: エージェント中枢ディレクトリ配下で書き込みを拒否する項目
pub const IMMUTABLE_AGENT_CORE_ITEMS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "config.toml",
    "config.toml.example",
    "src",
    "prompts",
    "target",
    "data",
    "old_update",
    ".git",
    ".cargo",
];

/// 防御第1層（バイナリ内蔵・不変）: ワークスペース全域で書き込みを拒否する実行形式・スクリプト拡張子
pub const IMMUTABLE_BLOCKED_EXTENSIONS: &[&str] = &[
    "ps1", "psm1", "psd1", "sh", "bash", "bat", "cmd", "vbs", "wsf", "exe", "dll", "msi", "scr",
    "com",
];
