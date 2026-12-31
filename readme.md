# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要のローカル環境で、以下の機能を備えています。

- **動的マルチロール並列実行（Swarm モード）**: タスクの複雑さに応じて専門ロール数を自動増減して細かいサブタスク（DAG）へ分割。1つのエージェントが承認待ちやタスク完了で止まっても他ロールが並列稼働を継続し、実行中いつでもリアルタイムに新規タスクを追加可能。
- **3役合議（Council モード）＆自動自己修復**: Planner / Reviewer / Executor の合議と、コマンド失敗時のエラー自動修正ループ。
- **箇所・コード・入力束縛型の3段階ガードレール**: 無条件の自動承認（Tier-1）は副作用ゼロの**純粋計算（`eval_pure` / `calc`）のみ**に限定。それ以外のファイル操作・コマンド実行は初回に人間が確認し、**承認された「呼び出し箇所 ＋ コードツリー全体 ＋ 入力データ」に1バイトの変更もない場合のみ、その箇所限定で Tier-1 に自動降格**します。
- **チェックポイント再開・ロールバック・SQLite 世代管理**: 中断ランの途中再開、スナップショットからの復元、横断検索と古いログの整理に対応。

---

## よく使うコマンド早見表（チートシート）

毎回のコンパイル確認待ち（約10〜15秒）を省きたい場合は、先に `cargo build --release` を1回実行しておくと `.\target\release\ollama-agent-rs.exe`（Linux では `./target/release/ollama-agent-rs`）から即座に起動できます。

### 0. 起動前の疎通・セキュリティポリシー確認

```powershell
cargo run -- models
cargo run -- policy
cargo run -- policy --check "cargo run --manifest-path examples/matrix_calc/Cargo.toml"
cargo run -- policy --check-write "examples/matrix_calc/src/main.rs"
cargo run -- policy --check "cargo check --config net.offline=true"
```

### 1. 動的マルチロール並列実行（Swarm モード：リアルタイム追加＆非ブロッキング承認）

```powershell
# 初期タスクを専門ロールへ自動分割して並列実行（完了後もリアルタイム追加入力コンソールを維持）
cargo run -- swarm 'examples/hello と examples/matrix_calc のコード構成を並行して確認し、それぞれのテストを実行して結果を要約してください'

# 引数なしで対話コンソールを即起動し、後からリアルタイムにタスクを次々投入する
cargo run -- swarm

# 最大同時ワーカー数を指定し、投入した全サブタスクが完了したら自動終了する（--once）
cargo run -- swarm --max-workers 4 --once 'examples/stats_demo に平均・分散・標準偏差を計算する Rust プロジェクトを作成し、cargo test --manifest-path examples/stats_demo/Cargo.toml で検証してください'
```

### 2. 3役合議フロー（Council モード）と Dry-Run 差分確認

```powershell
# 計画 → レビュー → 提案ステージング → 初回 [y/N] 確認（承認済みの不変箇所は Tier-1 自動通過）→ 失敗時は自動自己修復
cargo run -- run 'examples/matrix_calc に転置行列の単体テストを追加し、cargo test --manifest-path examples/matrix_calc/Cargo.toml を実行してください'

# ファイルを書き換えずにステージングと unified diff パッチ生成だけを行う（Dry-Run）
cargo run -- run --dry-run 'examples/demo に挨拶プログラムを作成して'
cargo run -- logs diff
cargo run -- logs apply

# 変更前に戻したい場合（適用前スナップショット復元 / 新規ファイル削除）
cargo run -- logs rollback
```

### 3. 途中再開・SQLite 履歴検索・古いログの整理

```powershell
cargo run -- resume
cargo run -- logs list
cargo run -- logs search matrix_calc
cargo run -- logs stats
cargo run -- logs show latest
cargo run -- logs prune
cargo run -- logs prune --keep-backups 3 --execute
```

---

## Swarm モード：リアルタイム対話コンソール操作一覧

`swarm`（または `run --swarm`）の実行中は、エージェントが裏で推論やコマンド実行を行っている最中でも、ターミナルからリアルタイムに以下の入力を行えます。
あるロールが Tier-2 の承認待ち（`[TIER-2 APPROVAL QUEUED #<ID>]`）に入ると、そのロールは自身の計算スロットを一時解放して待機するため、**あなたが差分を確認している間も他のロールは止まらずに別サブタスクを進めます**。

| コンソール入力 | 動作説明 |
| :--- | :--- |
| `<任意のテキスト>` または `/add <タスク>` | 稼働中のエージェントを止めずに新しいゴールを追加。コーディネーターが裏で専門ロール編成とサブタスク分割を行い、並列キューへ自動投入します。 |
| `/quick <役割名> : <指示>` | LLM による分割を挟まず、指定ロールの単一サブタスクを即座に並列キューへ追加します（例: `/quick Calc : 12, 18, 25 の平均と標準偏差を eval_pure で計算して`）。 |
| `/pending` | 現在 Tier-2 承認待ちで一時停止しているリクエストの一覧を表示します。 |
| `/show <ID>`（別名 `/diff <ID>`） | 承認待ちリクエスト `#<ID>` の unified diff プレビュー・対象コマンド・スコープハッシュ詳細を表示します。 |
| `/y [ID\|all]`（`y` も可） | 指定 ID（保留が1件のみなら省略可、`all` で全件一括）を承認して該当ロールを再開します。承認された `(箇所 + コード + 入力)` はワークスペース外DBへ記録され、不変の間 Tier-1 に自動降格します。 |
| `/n [ID\|all]`（`n` も可） | 指定 ID（または全件）の操作を却下します。 |
| `/status`（別名 `/tasks`） | 現在稼働中のロール数・承認待ちロール数・全サブタスクの状態（`queued` / `running` / `completed` / `failed`）と依存関係を表示します。 |
| `/scale <N>` | 最大並列ワーカー数（`1..=32`）をリアルタイムに増減します。 |
| `/help` | コンソール操作コマンドの一覧を表示します。 |
| `/quit`（別名 `/exit`, `/q`） | 実行ログとサマリーを保存して Swarm セッションを終了します。 |

---

## 実践的な使用例（4パターン）

### 実用例①：複数サブプロジェクトの並列構築とリアルタイム追加（`swarm`）

最初のタスクを走らせながら、思いついた別タスクや純粋計算をリアルタイムに追い足していく使い方です。

```text
PS> cargo run -- swarm "examples/rebalance_sim に目標比率から +200% または -50% 乖離した時点でリバランスする Rust シミュレータを作成し、単体テストを実行してください"

# 稼働中にそのまま別タスクを追加投入（裏で別ロールが立ち上がり並列進行）
/quick PureStats : [100, 112, 95, 130, 124] の平均(mean)と標準偏差(std)を eval_pure で計算して
examples/hello/src/main.rs を読み取って処理内容を1行で要約して

# 承認待ちキューの確認と差分レビュー・一括承認
/pending
/show 1
/y all
```

### 実用例②：段階的な機能追加と引き継ぎ実行（`run` → `--resume`）

合議モードで基本ロジックを作成して承認・ビルド確認した後、完了した Run ID を引き継いで機能や境界値テストを追加する進め方です。

```powershell
# Step 1: 三相3線式回路の計算プロジェクトを作成・テスト実行
cargo run -- run 'examples/power_calc に独立した Rust プロジェクト（Cargo.toml と src/main.rs）を標準ライブラリのみで作成してください。線間電圧(V)・電流(A)・力率・抵抗とリアクタンス(Ω/km)・距離(km)から皮相電力(kVA)・有効電力(kW)・電圧降下を計算し、#[cfg(test)] 単体テストを作成して cargo test --manifest-path examples/power_calc/Cargo.toml を実行してください'

# Step 2: 直前の Run ID を確認し、結果を引き継いでテストケースを追加
cargo run -- logs list --limit 3
cargo run -- run --resume <直前のRUN_ID> 'examples/power_calc/src/main.rs に力率 0.85・距離 5.0km の境界値テストを追加して cargo test --manifest-path examples/power_calc/Cargo.toml を実行してください'
```

※変更のない箇所・コマンド入力は前回の承認キャッシュにより Tier-1 で自動通過し、ソースコードが変更された箇所のみ自動で Tier-2 に戻って差分確認が求められます。

### 実用例③：別フォルダにある既存プロジェクトの調査・差分提案（`-c` 外部設定）

`config.toml` を別名の設定ファイルとしてコピーし、`workspace_dir = "D:/my_rust_app"` のように指定することで、別リポジトリを安全に調査・パッチ生成できます（外部設定利用時もエージェント自身の `src/` 等はバイナリ位置から自動検出され不変ロックされます）。

```powershell
# シェル実行を無効化し、ファイル変更も行わない Dry-Run でリファクタリング案の unified diff のみ生成
cargo run -- -c D:/configs/my_app.toml run --dry-run --deny-shell 'src/lib.rs の長い関数を責務ごとに整理する修正案を出してください'
cargo run -- -c D:/configs/my_app.toml logs diff
```

### 実用例④：承認済み定型パイプラインの無人再実行（`--non-interactive`）

`--non-interactive` モードでは、**無条件 Tier-1 の純粋計算**と、**過去に人間が承認済みでコード・入力データに1バイトも変更がない限定 Tier-1 降格箇所**のみが自動実行されます。未承認の操作やコード変更があった箇所は入力待ちせず安全に自動スキップされます。

```powershell
cargo run -- run --non-interactive 'examples/matrix_calc の cargo test --manifest-path examples/matrix_calc/Cargo.toml を実行して結果を要約してください'
```

---

## CLI コマンド・主要オプション一覧

| コマンド | 主なオプション | 説明 |
| :--- | :--- | :--- |
| `models` | なし | Ollama サーバーで利用可能なモデル一覧を表示 |
| `policy` | `--check "<CMD>"` / `--check-write "<PATH>"` | 2層ロック封印状態・ワークスペース外承認DBパス・Swarm設定の表示、およびコマンド／書き込み先の事前ティア判定 |
| `swarm [TASK]` | `--max-workers <N>` / `--once` / `--dry-run` (`--no-apply`) / `--non-interactive` / `--prompt-all` / `--deny-shell` | 動的ロール増減・非ブロッキング承認キュー・リアルタイムタスク追加コンソールを備えた並列 Swarm モードで実行 |
| `run [TASK]` | `--swarm` / `--once` / `--max-workers <N>` / `--resume <ID\|latest>` / `--dry-run` / `--apply` / `--non-interactive` / `--prompt-all` / `--deny-shell` / `--council` / `--no-council` / `--no-auto-fix` / `--no-stream` | 新規タスクの実行（既定は合議モード、`--swarm` で並列モード、`--no-council` で単体ループ）、または既存ランの再開・引き継ぎ |
| `resume [ID]` | `--note "<補足>"` / `--dry-run` / `--non-interactive` / `--prompt-all` / `--deny-shell` / `--no-auto-fix` | 中断・失敗ランの再開（省略時は直近の `failed` / `running` を自動選択） |
| `logs list` | `--status <状態>` / `--limit <件数>` | SQLite インデックスから実行履歴を一覧表示 |
| `logs search <Q>` | `--limit <件数>` | タスク・変更対象パス・コマンド・発言プレビューから横断検索 |
| `logs stats` | なし | SQLite データベースの件数集計を表示 |
| `logs show [ID]` | なし | 実行サマリー（JST 日時・トークン数・全ターン発言）を Markdown 表示 |
| `logs diff [ID]` | なし | 現在のワークスペース実体とステージング済み提案の最新 unified diff・コマンド・計算案を表示 |
| `logs apply [ID]` | `--force` / `--non-interactive` / `--prompt-all` / `--deny-shell` | 未適用の提案をステージハッシュ検証＆ガードレール判定経由で適用 |
| `logs rollback [ID]` | `--force` | 適用前スナップショットからファイルを変更前の状態へ復元 |
| `logs prune` | `--execute` / `--keep-runs <N>` / `--keep-backups <N>` / `--max-age-days <D>` / `--include-legacy` | 保持ポリシーに基づく古いログ・バックアップのプレビュー／削除と SQLite `VACUUM` |

---

## `config.toml` の Swarm 設定（任意）

`[swarm]` セクションは省略しても既定値で動作しますが、必要に応じて `config.toml` に追記して調整できます。

```toml
[swarm]
enabled = false               # true にすると `run` でも既定で Swarm モードを使用
min_workers = 1               # 最小同時稼働ワーカー数
max_workers = 4               # 最大同時稼働ワーカー数（実行中に `/scale <N>` で変更可能）
ollama_concurrency = 2        # Ollama API への同時推論リクエスト上限（VRAM に合わせて調整）
worker_max_steps = 8          # 1サブタスク（ロール）あたりの最大ツール呼び出しステップ数
max_subtasks_per_goal = 8     # 1つのタスク指示から自動分割するロール・サブタスクの上限数
# coordinator_model = "gemma4:e4b" # 分割担当モデルを別モデルに変える場合のみ指定
```

---

## 2層改ざん防止と「箇所・コード・入力束縛型」3段階ガードレール

### 防御アーキテクチャ

1. **第1層（中枢ハードコード保護 ＋ 実行中 `config.toml` SHA-256 封印照合 ＋ 承認DBの外部隔離）**:
   - エージェント中枢（`config.toml*`, `src/`, `prompts/`, ルート `Cargo.toml`/`Cargo.lock`, `target/`, `data/`, `old_update/`, `.git/`, `.cargo/`, `.env*`, `*.local.toml`, `rust-toolchain*`, 実行スクリプト拡張子 `*.ps1`/`*.sh`/`*.bat`/`*.cmd`/`*.exe` 等）への書き込み、および秘密ファイル（`.env*`, `.git`, `.cargo`, `data` 等）の読み取りをバイナリ内蔵ルールで遮断します。
   - 承認履歴データベース（`tier1_approvals.sqlite`）はワークスペース外の OS ユーザーデータ領域（Windows: `%LOCALAPPDATA%\ollama-agent-rs\guardrails\`、Linux: `~/.local/share/ollama-agent-rs/guardrails/`）に隔離され、エージェント自身による承認キャッシュ書き換えを防ぎます。
2. **第2層（バイナリ内蔵マスターホワイトリスト上限 ＋ シェル非経由の直接実行 ＋ TOCTOU 再検証）**:
   - `sh -lc` や汎用 `cmd /C` を介さず、字句解析した引数配列から子プロセスを `env_clear()`（最小限の安全なツールチェーン環境変数のみ付与）で直接起動します。
   - 実行・書き込みの直前にディスク上のファイル群を再ハッシュし、承認時点から1バイトでも変化（TOCTOU）があれば実行を即座に中止します。

### 3段階ティア判定ルール

| 段階 | 対象となる操作・条件 | 挙動 |
| :--- | :--- | :--- |
| **第1段階：無条件 Tier-1**（純粋計算） | `eval_pure` ツールおよび ````calc```` 提案ブロック（プロセス内メモリのみで完結する数式・配列統計計算、I/O・OS呼び出しゼロ） | **初回から確認なしで即時自動実行** |
| **第1段階：条件付き Tier-1**（承認済み降格） | 過去に人間が Tier-2 で承認済みであり、かつ **`(呼び出し箇所ID + 対象クレート全コードツリーSHA-256 + 入力データ/引数/CWDのSHA-256)`** が完全に一致する操作 | **その箇所のみ確認なしで自動実行**（コード・依存・入力が1バイトでも変わるか別箇所から呼ばれると自動で Tier-2 へ復帰） |
| **第2段階：初期 Tier-2**（人間の手で確認） | ホワイトリスト内の全コマンド（`BUILTIN_PROMPT_WHITELIST` ∩ 設定許可リストの34ルール）、領域内の通常ファイル書き込み（`write_file`）、領域内のファイル／ディレクトリ読み取り（`read_file` / `list_dir`） | **人が差分・コマンドを確認して承認**（通常時は `[y/N]`、Swarm 時は他ロールを止めない `/y <ID>` 非同期キュー、`--non-interactive` 時は自動スキップ） |
| **第3段階：Tier-3**（即時ブロック） | ホワイトリスト外の全コマンド、危険コマンドパターン、シェル演算子・展開（`\| > < ; $ % \`` 等）、禁止フラグ（`cargo --config/-Z/-C`,`git -c/--output` 等）、未閉じコードブロック、秘密パス読み書き、領域外アクセス、第1層ロック対象 | **確認を出さず即ブロック** |

---

## モジュール構成（`src/`）

- `src/main.rs` / `src/cli.rs` / `src/config.rs`: エントリポイント、`clap` CLI 定義、`config.toml`（`[swarm]` 含む）バリデーション
- `src/agent/`
  - `swarm.rs`: 動的ロール編成・DAG サブタスク分割・承認待ちノンブロッキング並列スケジューラ・リアルタイム対話コンソール
  - `orchestrator.rs` / `council.rs`: 新規実行・再開・3役合議（Planner / Reviewer / Executor）・エラー自動自己修復ループ
  - `loop_runner.rs` / `memory.rs` / `prompt.rs` / `workspace.rs`: 単体ツール呼び出しループ、コンテキスト圧縮、秘密情報除外つきワークスペース収集
- `src/guardrails/`
  - `scoped_tier1.rs`: 呼び出し箇所コンテキスト（`CallSiteContext`）、長さプレフィックス付き `DomainHasher`、ローカル依存を含むクレート全コードツリーハッシュ算出、ワークスペース外 SQLite 承認ストア
  - `approval.rs`: 直接 `[y/N]` 確認と並列用ノンブロッキング承認キューを統合管理する `ApprovalBroker`
  - `builtins.rs` / `shell_lexer.rs` / `policy.rs`: 不変ホワイトリスト上限、クォート対応字句解析、`config.toml` SHA-256 封印、読み書き境界検証と秘密マスク
- `src/tools/`
  - `calc_tool.rs`: 無条件 Tier-1 のインメモリ純粋数式・統計評価器（`eval_pure`）
  - `fs_tool.rs`: パス単位の並列排他ロック（`PathLockManager`）と TOCTOU 再検証を備えたファイル読み書きツール
  - `shell_tool.rs` / `registry.rs`: シェル非経由・環境変数サニタイズ済みの直接プロセス実行とツールディスパッチャ
- `src/storage/` & `src/ollama/`: Run/Proposal ステージングハッシュ検証、動的 unified diff 生成、スナップショット復元、SQLite 横断インデックス、世代管理（`VACUUM`）、反復ループ自動切断つき Ollama 通信クライアント
