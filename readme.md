# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要のローカル環境で、**3役合議（Planner / Reviewer / Executor）**・**2重改ざん防止付きの3段階ホワイトリスト自動実行**・**ビルドエラーの自動自己修復**・**チェックポイント再開（SQLite 対応）**・**ロールバック＆世代管理**を行えます。

---

## よく使うコマンド早見表（チートシート）

毎回のコンパイル確認待ち（約10〜15秒）を省きたい場合は、先に `cargo build --release` を1回実行しておくと `.\target\release\ollama-agent-rs.exe` から即座に起動できます。

### 0. 起動前の疎通・セキュリティポリシー確認

```powershell
cargo run -- models
cargo run -- policy
cargo run -- policy --check "cargo run --manifest-path examples/matrix_calc/Cargo.toml"
cargo run -- policy --check "cargo add serde"
cargo run -- policy --check "powershell -Command Get-Process"
cargo run -- policy --check-write "config.toml"
```

### 1. 自動実行フロー（既定: 案の作成 → ホワイトリスト判定 → 自動適用＆実行 → 自動自己修復）

```powershell
# 計画 → レビュー → ファイル生成 → cargo run 実行（失敗時は最大2回の自動修正）まで自動で進みます
cargo run -- run 'examples/stats_demo に平均・分散・標準偏差を計算する独立した Rust プロジェクト（Cargo.toml と src/main.rs）を標準ライブラリのみで作成し、cargo run --manifest-path examples/stats_demo/Cargo.toml で実行してください'

# 変更前に戻したい場合（スナップショット復元 / 新規ファイル削除）
cargo run -- logs rollback
```

### 2. 差分を確認してから手動で適用する（Dry-Run モード）

```powershell
cargo run -- run --dry-run 'examples/demo に挨拶プログラムを作成して'
cargo run -- logs diff
cargo run -- logs apply
```

### 3. 途中再開・SQLite 履歴検索・古いログの整理

```powershell
cargo run -- resume
cargo run -- logs list
cargo run -- logs search matrix_calc
cargo run -- logs stats
cargo run -- logs prune
cargo run -- logs prune --keep-backups 3 --execute
```

---

## 実践的な使用例（4パターン）

### 実用例①：数値検証・シミュレータの段階的構築（`run` → `--resume`）

最初に基本ロジックを自動ビルドまで通し、完了した Run ID を引き継いで後から指標計算や単体テスト（`cargo test`）を追加する進め方です。

```powershell
# Step 1: 乖離バンド方式のリバランス検証ツールを新規作成・自動実行
cargo run -- run 'examples/rebalance_sim に独立した Rust プロジェクト（Cargo.toml と src/main.rs）を標準ライブラリのみで作成してください。複数資産の目標比率と価格推移データから、目標値に対して +200% または -50% 乖離した時点でのみリバランスを行うシミュレータを実装し、総リターンとリバランス回数を表示して cargo run --manifest-path examples/rebalance_sim/Cargo.toml で実行してください'

# Step 2: 直前の履歴 ID を確認し、結果を引き継いで最大ドローダウン算出と単体テストを追加
cargo run -- logs list --limit 3
cargo run -- run --resume <直前のRUN_ID> 'examples/rebalance_sim/src/main.rs に最大ドローダウン(%)の算出処理と #[cfg(test)] の単体テスト3件を追加し、cargo test --manifest-path examples/rebalance_sim/Cargo.toml を実行してください'
```

### 実用例②：技術計算ロジックのプロトタイピングと境界値テスト自動生成

数式や条件分岐を含む計算ツールと `#[cfg(test)]` をまとめて生成させ、`cargo test` のエラーがあれば自動自己修復ループで修正させるパターンです。

```powershell
cargo run -- run 'examples/power_calc に独立した Rust プロジェクト（Cargo.toml と src/main.rs）を標準ライブラリのみで作成してください。三相3線式回路の線間電圧(V)・電流(A)・力率・電線抵抗とリアクタンス(Ω/km)・距離(km)から、皮相電力(kVA)・有効電力(kW)・電圧降下(Vおよび%)を計算する関数を実装し、境界値の #[cfg(test)] 単体テストを作成して、cargo test --manifest-path examples/power_calc/Cargo.toml と cargo run --manifest-path examples/power_calc/Cargo.toml を実行してください'
```

### 実用例③：別フォルダにある既存プロジェクトの調査と安全なリファクタリング提案

`config.toml` を `my_app.local.toml`（`*.local.toml` は Git 除外済み）としてコピーし、`workspace_dir = "D:/my_rust_app"` のように書き換えることで、別リポジトリを安全に調査・差分提案できます。

```powershell
# ファイルを書き換えずに単体エージェントで既存コードを読み、改善箇所を日本語でレポート
cargo run -- -c my_app.local.toml run --no-council --deny-shell 'src 配下のファイルを読んで、モジュール構成と重複処理・エラーハンドリングの改善候補を日本語で要約してください'

# ファイルを変更せず（--dry-run）、unified diff パッチだけを生成して確認
cargo run -- -c my_app.local.toml run --dry-run 'src/lib.rs の長い関数を責務ごとに整理する修正案を出してください'
cargo run -- -c my_app.local.toml logs diff
```

### 実用例④：離席時の完全無人テスト・静的解析追加（`--non-interactive`）

第1段階（領域内の通常ファイル編集と `cargo test` / `cargo clippy` 等）だけを自動で進め、`[y/N]` 確認が必要な第2段階の操作は入力待ちせず自動スキップします。

```powershell
cargo run -- run --non-interactive 'examples/matrix_calc/src/main.rs を確認し、既存の計算処理を壊さずに 3x3 行列の行列式(determinant)メソッドと単体テストを追加し、cargo test --manifest-path examples/matrix_calc/Cargo.toml と cargo clippy --manifest-path examples/matrix_calc/Cargo.toml を実行してください'
```

---

## CLI コマンド・主要オプション一覧

| コマンド | 主なオプション | 説明 |
| :--- | :--- | :--- |
| `models` | なし | Ollama サーバーで利用可能なモデル一覧を表示 |
| `policy` | `--check "<CMD>"` / `--check-write "<PATH>"` | 2重ロック封印状態の表示、またはコマンド・書き込み先の3段階事前判定 |
| `run [TASK]` | `--resume <ID\|latest>` / `--dry-run` (`--no-apply`) / `--apply` / `--non-interactive` / `--prompt-all` / `--deny-shell` / `--no-council` / `--no-auto-fix` / `--no-stream` | 新規タスクの実行、または既存ランの途中再開・引き継ぎ実行 |
| `resume [ID]` | `--note "<補足>"` / `--dry-run` / `--non-interactive` / `--prompt-all` / `--deny-shell` / `--no-auto-fix` | 中断・失敗ランの再開（省略時は直近の `failed` / `running` を自動選択） |
| `logs list` | `--status <状態>` / `--limit <件数>` | SQLite インデックスから実行履歴を一覧表示 |
| `logs search <Q>` | `--limit <件数>` | タスク・変更対象パス・コマンド・発言プレビューから横断検索 |
| `logs stats` | なし | SQLite データベースの件数集計を表示 |
| `logs show [ID]` | なし | 実行サマリー（JST 日時・トークン数・全ターン発言）を Markdown 表示 |
| `logs diff [ID]` | なし | ステージング済みファイル変更の unified diff とコマンド案を表示 |
| `logs apply [ID]` | `--force` / `--non-interactive` / `--prompt-all` / `--deny-shell` | 未適用の提案を3段階ホワイトリスト判定経由で適用 |
| `logs rollback [ID]` | `--force` | 適用前スナップショットからファイルを変更前の状態へ復元 |
| `logs prune` | `--execute` / `--keep-runs <N>` / `--keep-backups <N>` / `--max-age-days <D>` / `--include-legacy` | 保持ポリシーに基づく古いログ・バックアップのプレビュー／削除と SQLite `VACUUM` |

---

## 3段階ホワイトリストと2重改ざん防止

1. **第1層（ハードコード書き込み遮断 ＋ 実行中 SHA-256 封印照合）**: エージェント中枢（`config.toml*`, `src/`, `prompts/`, ルート `Cargo.toml`/`Cargo.lock`, `.cargo/`, `.git/`, `.env*`, `data/`, スクリプト拡張子 `*.ps1`/`*.sh`/`*.bat`/`*.cmd`）への書き込みをバイナリ内蔵ルールで遮断し、起動時の `config.toml` の SHA-256 ハッシュを実行中も毎回照合します。
2. **第2層（バイナリ内蔵マスターホワイトリスト上限との AND 照合）**: `src/guardrails/builtins.rs` の上限ホワイトリストと `config.toml` の積集合で判定するため、`config.toml` 側にリスト外コマンドが追記されても昇格しません。

| 段階 | コマンド条件 | ファイル書き込み条件 | 挙動 |
| :--- | :--- | :--- | :--- |
| **第1段階：自動承認** (`TIER-1`) | `BUILTIN_AUTO_WHITELIST` ∩ `allowed_commands`（`cargo check/test/build/run/clippy/fmt/bench/doc`, `rustc --version`, `git status/diff/log/branch`, 領域内 `cd`）＋領域内パス | ワーキングエリア内の通常ファイル（`examples/...` 等） | **`[y/N]` なしで自動実行** |
| **第2段階：手動承認** (`TIER-2`) | `BUILTIN_PROMPT_WHITELIST` ∩ `prompt_commands`（`cargo add/remove/update/clean/new/init/tree`, `rustc`, `rustfmt`, `git add/commit/switch/checkout/restore/stash`, `mkdir`, `dir/ls/type/cat`）＋領域内パス | `protected_paths`（`readme.md` 等）、`build.rs`、`process::Command` 等を含むコード | **`[y/N]` で人が確認**（`--non-interactive` 時は自動スキップ） |
| **第3段階：即時ブロック** (`TIER-3`) | ホワイトリスト外の全コマンド、禁止パターン、パイプ・リダイレクト・変数展開（`\| > < ; $ %` 等）、領域外パス | 領域外、および第1層の不変ロック対象 | **確認を出さず即ブロック** |

---

## モジュール構成（`src/`）

- `src/main.rs` / `src/cli.rs` / `src/config.rs`: エントリポイント、`clap` CLI 定義、`config.toml` バリデーション
- `src/agent/`
  - `orchestrator.rs`: 新規実行・再開・合議適用・コンパイルエラー自動自己修復ループの統合制御
  - `council.rs`: Planner / Reviewer / Executor の3役合議と逐次チェックポイント保存
  - `loop_runner.rs` / `memory.rs` / `prompt.rs`: 単体ツール呼び出しループとコンテキスト圧縮
  - `workspace.rs`: ワークスペースツリー収集と関連ファイルの自動添付・秘密情報マスク
- `src/guardrails/`
  - `builtins.rs` / `shell_lexer.rs` / `policy.rs` / `approval.rs`: 不変ホワイトリスト定数、シェル字句解析、SHA-256 設定封印と3段階判定、`[y/N]` 承認プロンプト
- `src/storage/`
  - `types.rs` / `run_store.rs` / `sqlite_index.rs`: 型安全な実行メタデータ、ステージング・ロールバック管理、SQLite 横断インデックス
  - `proposal_parser.rs` / `checkpoint.rs` / `retention.rs` / `legacy_bridge.rs`: コードブロック構文検証、途中再開状態復元、世代管理と `VACUUM`、旧ログ互換
- `src/ollama/` & `src/tools/`: 反復ループ自動切断つき Ollama NDJSON ストリーム通信とファイル／シェルツール実行
