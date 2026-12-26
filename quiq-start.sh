# 1. Ollamaの起動とモデル取得
ollama serve
ollama pull qwen2.5-coder:14b

# 2. 設定ファイル作成
cp config.toml.example config.toml

# 3. ビルドと実行
cargo run -- run "src/main.rs のエラーハンドリングを改善して"