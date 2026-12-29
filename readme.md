# ollama-agent-rs

ローカルLLM（[Ollama](https://ollama.com/)）を利用した、Rust製の自律型AIコーディングエージェントです。
外部APIキー不要の完全ローカル環境で、**3役合議（Planner / Reviewer / Executor）** または **単体ツール実行ループ** による計画作成・差分確認・ファイル編集・コマンド実行・ロールバックを行えます。

---

## よく使うコマンド早見表（チートシート）

日常の作業でよく使うコマンドの最小セットです（PowerShell）。

### 0. 起動前の疎通確認（Ollama が動いているか確認）

```powershell
cargo run -- models
```

### 1. 安全な基本フロー（案の作成 → 差分確認 → 適用 → ロールバック）

まずは変更を適用せず（`--apply` なし）に合議させてから、差分を見て適用する一番安全な手順です。

```powershell
# ① 合議を実行して提案とログだけ保存する（ファイルはまだ書き換えない）
cargo run -- run "タスク内容（例: examples/demo/src/main.rs に挨拶プログラムを作成して）"

# ② 直近（latest）の提案差分（unified diff）とコマンド案を確認する
cargo run -- logs diff

# ③ 会議の全文・ハッシュ情報を Markdown で確認する
cargo run -- logs show

# ④ 問題なければ提案を適用する（ファイル作成・編集のみ）
cargo run -- logs apply

# ④' シェルコマンド提案もあわせて実行する場合（実行前に [y/N] 確認が出ます）
cargo run -- logs apply --allow-shell

# ⑤ 適用したファイル編集を元に戻す（スナップショットから復元 / 新規ファイル削除）
cargo run -- logs rollback
```

### 2. 合議から適用まで一発で実行する

```powershell
# ファイル編集のみ即適用
cargo run -- run --apply "タスク内容"

# ファイル編集＋シェルコマンド（[y/N] 承認付き）まで即適用
cargo run -- run --apply --allow-shell "タスク内容"
```

### 3. 過去の実行ログを一覧・ID指定で操作する

```powershell
# 保存済みの実行ログ一覧（新しい順）
cargo run -- logs list

# 特定の run ID を指定して確認・適用・ロールバック（省略時は latest）
cargo run -- logs show run-1798530178
cargo run -- logs diff run-1798530178
cargo run -- logs apply run-1798530178 --allow-shell
cargo run -- logs rollback run-1798530178
```

### 4. 単体エージェント（自律ツール呼び出しループ）モードで動かす

合議ではなく、モデル自身が `list_dir` / `read_file` / `write_file` / `run_shell` を順番に呼び出しながら調査・作業するモードです。

```powershell
cargo run -- run --no-council "src フォルダの構成を確認して概要を日本語でまとめて"
```

---

## CLI コマンド・オプション一覧

基本構文:

```powershell
cargo run -- [-c <CONFIG_PATH>] <SUBCOMMAND>
```

- `-c, --config <PATH>`: 設定ファイルのパス（デフォルト: `config.toml`）

### `models`

接続中の Ollama サーバーで利用可能なモデル一覧を表示します。

### `run <TASK>`

指定したタスクを実行します。

| オプション | 説明 |
| :--- | :--- |
| `--council` | 合議モード（Planner → Reviewer → Executor）を有効化（`config.toml` で `council.enabled = true` の場合は省略時も有効） |
| `--no-council` | `council.enabled = true` の場合でも、単体エージェント（ツール呼び出しループ）モードで実行 |
| `--apply` | 合議で提案されたファイル編集（`file:`）やコマンド（`cmd`）をその場で適用 |
| `--allow-shell` | シェルコマンドの実行を許可（`require_shell_approval = true` の場合は実行前に `[y/N]` の確認プロンプトを表示） |
| `--no-stream` | トークンのリアルタイム出力を無効化し、各ターン完了後にまとめて表示 |

### `logs <ACTION>`

保存された実行ログ（`./data/runs/run-*` および旧 `./data/meetings/meeting-*`）を参照・操作します。`<ID>` を省略すると自動的に直近の `latest` が選ばれます。

| サブコマンド | 説明 |
| :--- | :--- |
| `logs list` | 保存済みの実行履歴（ID・ステータス・モード・ターン数・提案適用数・タスク概要）を新しい順に表示 |
| `logs show [ID]` | 実行サマリー（会話ログ・提案ハッシュ・結果）を Markdown 形式で表示 |
| `logs diff [ID]` | 提案されたファイル変更の unified diff（`.patch`）とコマンド案を表示 |
| `logs apply [ID]` | 未適用の提案を適用（オプション: `--allow-shell` でコマンド許可、`--force` で適用済み提案も強制再適用） |
| `logs rollback [ID]` | 適用済みのファイル編集を実行前スナップショットから復元（オプション: `--force` で適用後の手動変更を上書きして復元） |

---

## 短縮コマンド（PowerShell 関数）の登録メモ

毎回 `cargo run --` を打つのが長い場合は、PowerShell で以下を実行しておくと `agent` だけで呼び出せます（永続化する場合は `$PROFILE` に追記）。

```powershell
function agent { cargo run --quiet -- @args }

# 使用例
agent models
agent logs list
agent logs diff
agent run "readme.md の内容を確認して要約して"
```

また、`cargo build --release` でビルドした `.\target\release\ollama-agent-rs.exe` を直接使うと、毎回の Cargo ビルドチェック待ちがなくなります。

---

## トラブルシューティング

- **`os error 10061`（対象のコンピューターによって拒否されたため、接続できませんでした）が出る**
  - Ollama サーバーが起動していません。スタートメニューから **Ollama** を起動するか、別ターミナルで `ollama serve` を実行してから `cargo run -- models` で疎通を確認してください。
- **エージェント自身のコードが上書きされそうになる**
  - サンプルコードを作らせるときは、タスク文に「`examples/xxx` フォルダに作成し、既存の `src/main.rs` は変更しないこと」と明記するか、`--apply` を付けずに実行して `cargo run -- logs diff` で対象パスを確認してから適用してください。
- **プロジェクト全体を1ファイルにまとめて共有したい**
  - PowerShell で以下を実行すると、`target/` や `.git/` を除いた `project_bundle.txt` が生成されます。

    ```powershell
    powershell -ExecutionPolicy Bypass -File .\create_text.ps1
    ```

---

## ディレクトリ構成

```text
ollama-agent-rs/
├── Cargo.toml
├── config.toml              # 実行設定（モデル名・タイムアウト・ガードレール・合議設定）
├── config.toml.example      # 設定テンプレート
├── readme.md                # 本ドキュメント（使い方・コマンド早見表）
├── create_text.ps1          # プロジェクト共有バンドル生成スクリプト
├── prompts/
│   ├── planner.md           # 計画担当システムプロンプト
│   ├── reviewer.md          # レビュー担当システムプロンプト
│   └── executor.md          # 実行まとめ・提案ブロック出力プロンプト
├── data/                    # 実行時データ（Git管理外）
│   ├── audit.jsonl          # ツール実行・ロールバック監査ログ
│   ├── backups/             # 更新スクリプト実行時の自動バックアップ
│   ├── meetings/            # 旧形式の会議ログ（後方互換で参照可能）
│   └── runs/                # Phase 1 実行データ（meta.json / turns.jsonl / summary.md / staged / diffs / snapshots）
└── src/
    ├── main.rs              # CLI エントリポイント・サブコマンド定義
    ├── config.rs            # config.toml 読み込み・バリデーション
    ├── ollama/
    │   ├── client.rs        # Ollama API クライアント（ストリーミング・アイドル監視・反復ループ切断）
    │   └── types.rs         # API リクエスト/レスポンス型
    ├── agent/
    │   ├── council.rs       # 3役合議ループ制御・逐次ターン記録
    │   ├── loop_runner.rs   # 単体エージェント ReAct / Tool Calling ループ制御
    │   ├── memory.rs        # 会話履歴・コンテキストウィンドウ管理
    │   └── prompt.rs        # 単体エージェント用システムプロンプト
    ├── tools/
    │   ├── registry.rs      # ツール定義・引数正規化・ディスパッチ
    │   ├── fs_tool.rs       # ファイル読み書き・一覧取得（親フォルダ自動作成対応）
    │   └── shell_tool.rs    # シェルコマンド実行（承認プロンプト・タイムアウト付き）
    ├── guardrails/
    │   ├── approval.rs      # シェル実行時の [y/N] 承認ゲート
    │   └── policy.rs        # ワークスペース境界検証・危険コマンド拒否・秘密情報マスク
    └── storage/
        ├── audit.rs         # JSONL 監査ロガー
        ├── council_log.rs   # 旧 meetings/ ログ読み書き互換ストア
        ├── diff.rs          # unified diff (.patch) 生成
        ├── hash.rs          # FIPS 180-4 SHA-256 ハッシュ計算
        └── run_store.rs     # runs/ 階層管理・ステージング・冪等適用・ロールバック
```
