# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要の完全ローカル環境で、**3役合議（Planner / Reviewer / Executor）** または **単体ツール実行ループ** による計画作成・差分確認・ファイル編集・コマンド実行・ロールバック・**チェックポイント再開（Phase 2: SQLite 対応）**・**世代管理と自動整理（Phase 3）** を行えます。

---

## よく使うコマンド早見表（チートシート）

### 0. 起動前の疎通確認（Ollama が動いているか確認）
```powershell
cargo run -- models
```

### 1. 基本の3ステップ（案の作成 → 差分確認＆適用 → ロールバック）
```powershell
# ① 案を作成する（ファイルはまだ書き換わらない）
cargo run -- run 'examples/demo/src/main.rs と examples/demo/Cargo.toml を作成して挨拶を出力して（既存の src/main.rs は変更しないこと）'

# ② 差分を確認して適用する（コマンド実行も許可する場合は --allow-shell）
cargo run -- logs diff
cargo run -- logs apply --allow-shell

# ③ 変更前に戻したい場合（スナップショットから復元 / 新規ファイル削除）
cargo run -- logs rollback
```

### 2. 途中で止まった作業を再開する（Phase 2: チェックポイント再開）
```powershell
# 直近の失敗・中断ラン（status=failed / running）を自動で選んで再開
cargo run -- resume

# 特定の ID を指定して再開、または完了済みランを引き継いで追加指示
cargo run -- resume run-1798530178
cargo run -- run --resume run-1798540096 '挨拶メッセージを2行に増やして'
```

### 3. SQLite インデックスから履歴を一覧・検索・集計する（Phase 2）
```powershell
cargo run -- logs list
cargo run -- logs list --status failed
cargo run -- logs search phase1_demo
cargo run -- logs stats
```

### 4. 古いログやバックアップを整理する（Phase 3: 保持ポリシー管理）
デフォルトは **Dry-Run（削除候補と解放容量のプレビューのみ）** で動作するため安全に確認できます。

```powershell
# ① 削除候補と保護対象をプレビューする（ファイルは削除されない）
cargo run -- logs prune

# ② 実際に古いログ・バックアップを削除し、SQLite を最適化する（VACUUM）
cargo run -- logs prune --execute

# ③ 保持件数や日数を一時的に指定して整理する例（最新5件のランと最新3件のバックアップだけ残す）
cargo run -- logs prune --keep-runs 5 --keep-backups 3
cargo run -- logs prune --keep-runs 5 --keep-backups 3 --execute
```

---

## `config.toml` の保持ポリシー設定（`[storage]`）

| キー | デフォルト | 説明 |
| :--- | :--- | :--- |
| `keep_runs` | `50` | `data/runs/` に残す最大世代数（`0` で無制限） |
| `max_run_age_days` | `30` | `data/runs/` の最大保持日数（`0` で無制限） |
| `keep_backups` | `10` | `data/backups/` に残す最大世代数（`0` で無制限） |
| `max_backup_age_days` | `30` | `data/backups/` の最大保持日数（`0` で無制限） |
| `protect_unapplied_runs` | `true` | 未適用提案（`proposed`）が残っているランを削除から保護 |
| `auto_prune` | `false` | `true` にすると `run` / `resume` 完了時に自動整理を実行 |

※実行中（`running`）のランや、直近の再開可能な失敗ラン（最新の `failed` 1件）もデフォルトで保護されます。

---

## CLI `logs` サブコマンド一覧

| サブコマンド | 説明 |
| :--- | :--- |
| `logs list` | 実行履歴を一覧表示（`--status <状態>`、`--limit <件数>`） |
| `logs search <QUERY>` | タスク・対象ファイルパス・コマンド・エラー・発言プレビューから横断検索 |
| `logs stats` | SQLite インデックスの件数サマリーを表示 |
| `logs show [ID]` | 実行サマリーを Markdown 形式で表示（省略時は `latest`） |
| `logs diff [ID]` | 提案されたファイル変更の unified diff（`.patch`）とコマンド案を表示 |
| `logs apply [ID]` | 未適用の提案を適用（`--allow-shell`、`--force`） |
| `logs rollback [ID]` | 適用済みのファイル編集を実行前スナップショットから復元（`--force`） |
| `logs prune` | 保持ポリシーに基づき古い `runs/` や `backups/` をプレビュー／削除（`--execute` で実行） |
