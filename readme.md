# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要の完全ローカル環境で、**3役合議（Planner / Reviewer / Executor）**・**安全な自動承認＆自動実行（Phase 4）**・**ビルドエラーの自動自己修復**・**チェックポイント再開（SQLite 対応）**・**ロールバック＆世代管理**を行えます。

---

## よく使うコマンド早見表（チートシート）

### 0. 起動前の疎通確認（Ollama が動いているか確認）
```powershell
cargo run -- models
```

### 1. 自動実行フロー（既定: 案の作成 → 安全判定 → 自動適用＆テスト実行 → エラー時は自動自己修復）
ワーキングエリア内の通常ファイル編集と、`config.toml` の `allowed_commands` に登録された安全なコマンド（`cargo check` / `cargo test` / `cargo run` 等）は、**`[y/N]` の入力なしで最後まで自動実行**されます。

```powershell
# これ1本で計画 → レビュー → ファイル生成 → cargo run 実行（エラー時は最大2回の自動修正）まで完了します
cargo run -- run 'examples/stats に平均・分散・標準偏差を計算する独立した Rust プロジェクト（Cargo.toml と src/main.rs）を作成して実行して'

# 実行結果に問題があり、変更前に戻したい場合（スナップショット復元 / 新規ファイル削除）
cargo run -- logs rollback
```

※ワークスペース外のパス参照、リスト外のコマンド（`curl` や `del`、リダイレクト `>` 等）、およびエージェント自身のコアファイル（`src/` やルートの `Cargo.toml`、`config.toml`）への上書きが提案された場合のみ、自動的に一時停止して `[y/N]` の確認を求めます（`denied_commands` や `.git` / `.env` への書き込みは常に即時ブロックされます）。

### 2. 事前に差分を見てから手動適用したい場合（Dry-Run モード）
```powershell
# ① ファイルを書き換えずに提案と差分だけ保存する（--dry-run または --no-apply）
cargo run -- run --dry-run 'examples/demo に挨拶プログラムを作成して'

# ② 差分を確認してから適用する（許可リスト内コマンドは自動承認で実行されます）
cargo run -- logs diff
cargo run -- logs apply
```

### 3. 完全無人モード（確認プロンプト待ちで止めたくない場合）
```powershell
# 安全な操作だけ自動実行し、[y/N] が必要な操作はプロンプトを出さず自動スキップ（拒否）します
cargo run -- run --non-interactive 'examples/fib にフィボナッチ数列プログラムを作成して cargo test を実行して'
```

### 4. 途中再開・履歴検索・古いログの整理
```powershell
# 中断・失敗ランの再開
cargo run -- resume

# SQLite 履歴一覧・検索・統計
cargo run -- logs list
cargo run -- logs search matrix_calc
cargo run -- logs stats

# 古いログやバックアップの整理（プレビュー → --execute で削除）
cargo run -- logs prune
cargo run -- logs prune --keep-backups 3 --execute
```

---

## 自動承認とガードレールの設定（`config.toml`）

### `[agent]` セクション
| キー | デフォルト | 説明 |
| :--- | :--- | :--- |
| `workspace_dir` | `"."` | 編集・コマンド実行を許可するワーキングエリアのルート |
| `auto_apply` | `true` | `run` / `resume` 完了時に提案を自動適用する（`--dry-run` で一時無効化） |
| `approval_policy` | `"auto_safe"` | `"auto_safe"`（安全操作のみ自動承認）/ `"non_interactive"`（要確認操作は自動拒否）/ `"prompt"`（毎回確認）/ `"deny"`（シェル禁止） |
| `shell_timeout_secs` | `300` | シェルコマンド1回あたりのタイムアウト秒数 |
| `auto_fix_retries` | `2` | コマンドが非ゼロ終了（コンパイルエラー等）した際の自動修正リトライ上限（`0` で無効） |

### `[guardrails]` セクション
| キー | 役割 |
| :--- | :--- |
| `allowed_commands` | 自動承認するコマンドの先頭トークン一覧（例: `"cargo check"`, `"cargo test"`, `"cargo build"`, `"cargo run"`, `"git status"`）。パイプ `\|` やリダイレクト `>`、ワークスペース外パスが含まれる場合は自動承認されず確認に回ります |
| `denied_commands` | 承認モードに関わらず常に即時ブロックする危険コマンド文字列 |
| `denied_paths` | 書き込みを常に禁止するパス（既定: `[".git", ".env", "data"]`） |
| `protected_paths` | 上書き前に `[y/N]` 承認を要求するパス（既定: `["config.toml", "config.toml.example"]`） |
| `protect_agent_core` | `true` の場合、エージェント自身の `Cargo.toml`・`src/`・`prompts/` の誤上書きに対して `[y/N]` 確認を要求します（`examples/` や別フォルダの `workspace_dir` は自動編集可能） |
