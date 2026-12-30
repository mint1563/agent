# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要の完全ローカル環境で、**3役合議（Planner / Reviewer / Executor）**・**2重改ざん防止付きの3段階ホワイトリスト自動実行**・**ビルドエラーの自動自己修復**・**チェックポイント再開（SQLite 対応）**・**ロールバック＆世代管理**を行えます。

---

## よく使うコマンド早見表（チートシート）

### 0. 起動前の疎通・セキュリティポリシー確認
```powershell
# 利用可能なローカルモデル一覧
cargo run -- models

# 2重防止ロック（config.toml の SHA-256 封印）と 3段階ホワイトリストの有効状態を確認
cargo run -- policy

# 任意のコマンドや書き込み先が第1〜第3段階のどこに判定されるか事前テスト（実行はされません）
cargo run -- policy --check "cargo run --manifest-path examples/matrix_calc/Cargo.toml"
cargo run -- policy --check "cargo add serde"
cargo run -- policy --check "powershell -Command Get-Process"
cargo run -- policy --check-write "config.toml"
```

### 1. 自動実行フロー（既定: 案の作成 → 3段階ホワイトリスト判定 → 自動適用＆実行 → 自動自己修復）
ワーキングエリア内の通常ファイル作成・編集と、第1段階ホワイトリストのコマンド（`cargo check` / `test` / `build` / `run` 等）は **`[y/N]` の入力なしで最後まで自動実行**されます。

```powershell
# これ1本で計画 → レビュー → ファイル生成 → cargo run 実行（エラー時は最大2回の自動修正）まで完了します
cargo run -- run 'examples/stats_demo に平均・分散・標準偏差を計算する独立した Rust プロジェクト（Cargo.toml と src/main.rs）を標準ライブラリのみで作成し、cargo run --manifest-path examples/stats_demo/Cargo.toml で実行してください'

# 実行結果に問題があり、変更前に戻したい場合（スナップショット復元 / 新規ファイル削除）
cargo run -- logs rollback
```

### 2. 事前に差分を見てから手動適用したい場合（Dry-Run モード）
```powershell
# ① ファイルを書き換えずに提案と差分だけ保存する（--dry-run または --no-apply）
cargo run -- run --dry-run 'examples/demo に挨拶プログラムを作成して'

# ② 差分を確認してから適用する
cargo run -- logs diff
cargo run -- logs apply
```

### 3. 完全無人モード（`[y/N]` 確認待ちで止めたくない場合）
```powershell
# 第1段階のみ自動実行し、第2段階（[y/N] 要確認）と第3段階（ブロック）はすべてプロンプトなしで自動拒否します
cargo run -- run --non-interactive 'examples/fib にフィボナッチ数列プログラムを作成して cargo test を実行して'
```

### 4. 途中再開・履歴検索・古いログの整理
```powershell
cargo run -- resume
cargo run -- logs list
cargo run -- logs search matrix_calc
cargo run -- logs stats
cargo run -- logs prune
cargo run -- logs prune --keep-backups 3 --execute
```

---

## 3段階ホワイトリストと2重改ざん防止の仕組み

### 2重防止措置（万が一ローカルLLMが設定改ざんを試みても突破できない設計）
1. **第1層（ハードコード書き込み遮断 ＋ 実行中 SHA-256 封印照合）**:
   エージェント中枢（`config.toml*`, `src/`, `prompts/`, ルート `Cargo.toml`/`Cargo.lock`, `.cargo/`, `.git/`, `.env*`, `data/`, スクリプト拡張子 `*.ps1`/`*.sh`/`*.bat`/`*.cmd`）への書き込みをバイナリ直書きで常時禁止し、さらに起動時の `config.toml` の SHA-256 を毎回照合して実行中の書き換えも緊急停止します。
2. **第2層（コンパイル済みバイナリ内蔵マスターホワイトリスト上限との AND 照合）**:
   `src/guardrails/policy.rs` 内に不変の上限ホワイトリスト（`BUILTIN_AUTO_WHITELIST` / `BUILTIN_PROMPT_WHITELIST`）とハードコード禁止リストを内蔵しています。`config.toml` で許可範囲を**狭める**ことはできますが、万が一 `config.toml` に `"powershell"` や `"del"` 等が追記されてもバイナリ側の上限で自動的に無効化されます。

### 3段階の判定基準
| 段階 | コマンド条件 | ファイル書き込み条件 | 挙動 |
| :--- | :--- | :--- | :--- |
| **第1段階：自動承認** (`AutoApproved`) | `BUILTIN_AUTO_WHITELIST` かつ `allowed_commands` に一致（`cargo check/test/build/run/clippy/fmt/bench/doc`, `rustc --version`, `git status/diff/log/branch`, 領域内 `cd`）＋引数パスが領域内 | ワーキングエリア内の通常ファイル（`examples/...` 等） | **`[y/N]` なしで自動実行** |
| **第2段階：手動承認** (`NeedsApproval`) | `BUILTIN_PROMPT_WHITELIST` かつ `prompt_commands` に一致（`cargo add/remove/update/clean/new/init/tree`, `rustc`, `rustfmt`, `git add/commit/switch/checkout/restore/stash`, `mkdir`, `dir/ls/type/cat`）＋引数パスが領域内 | `protected_paths`（`readme.md` 等）、`build.rs`、`process::Command` 等を含むコード | **`[y/N]` で人が確認**（`--non-interactive` 時は自動スキップ） |
| **第3段階：即時ブロック** (`Denied`) | **ホワイトリスト外の全コマンド（Default-Deny）**、禁止パターン、パイプ・リダイレクト・変数展開（`\| > < ; $ %` 等）、ワーキングエリア外パス参照 | ワーキングエリア外、および第1層の不変ロック対象（`config.toml`, `src/`, `.cargo/`, `.git/`, `.env*`, `*.ps1` 等） | **確認プロンプトを出さず即ブロック** |
