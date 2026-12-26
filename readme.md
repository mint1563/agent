# ollama-agent-rs

Rustで実装する、ローカルLLM（[Ollama](https://ollama.com/)）ベースの自律型AIエージェントソフトです。
外部APIへの依存を最小限に抑え、ローカル環境でのツール実行（ファイル操作・コマンド実行・検索等）、タスク分解、実行ログ管理、安全ガードレールを一体化した構成を目指します。

## 特徴（Planned / Core Design）

- **完全ローカル推論**: Ollama HTTP API（`/api/chat`, `/api/tags`, `/api/embeddings` 等）経由でローカルモデル（例: `qwen2.5-coder`, `llama3.3`, `deepseek-r1`, `gemma` 系など）を利用
- **厳格な型安全性と非同期実行**: `tokio` + `serde` + `reqwest` による非同期オーケストレーションと構造化出力（JSON Schema / Tool Calling）の検証
- **ツール実行基盤（Function Calling / MCP互換設計）**:
  - ファイル読み書き・差分確認（ワークスペース外アクセス制限）
  - シェルコマンド実行（許可リスト・タイムアウト・承認フロー）
  - プロジェクト内検索・ログ参照
- **エージェントループ制御**:
  - Plan → Act → Observe → Reflect の反復制御
  - 最大ステップ数・トークン/ループ上限・コンテキスト圧縮（要約/ウィンドウ管理）
- **運用・可観測性**:
  - セッション履歴の永続化（SQLite / JSONL）
  - 実行トレースとツール呼び出し結果の監査ログ

## ディレクトリ構成案

```text
ollama-agent-rs/
├── Cargo.toml
├── README.md
├── config.toml.example
├── src/
│   ├── main.rs              # CLIエントリポイント / サブコマンド
│   ├── config.rs            # 設定読み込み・バリデーション
│   ├── ollama/
│   │   ├── mod.rs
│   │   ├── client.rs        # Ollama APIクライアント（ストリーミング対応）
│   │   └── types.rs         # リクエスト/レスポンス/ツール定義型
│   ├── agent/
│   │   ├── mod.rs
│   │   ├── loop_runner.rs   # ReAct / Plan-Execute ループ制御
│   │   ├── memory.rs        # 会話履歴・コンテキストウィンドウ管理
│   │   └── prompt.rs        # システムプロンプト・役割定義
│   ├── tools/
│   │   ├── mod.rs
│   │   ├── registry.rs      # ツール登録・JSON Schema生成・ディスパッチ
│   │   ├── fs_tool.rs       # ファイル操作ツール
│   │   └── shell_tool.rs    # コマンド実行ツール（承認・サンドボックス）
│   ├── guardrails/
│   │   └── policy.rs        # パス制限・危険コマンド検知・承認ゲート
│   └── storage/
│       └── store.rs         # セッション・監査ログの保存
└── tests/