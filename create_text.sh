cd ~/agent
{
  echo "=== DIRECTORY TREE ==="
  find . -maxdepth 3 -not -path '*/target*' -not -path '*/.git*'
  echo ""
  find Cargo.toml config.toml config.toml.example readme.md prompts src -type f 2>/dev/null | sort | while read -r f; do
    echo "========================================"
    echo "FILE: $f"
    echo "========================================"
    cat "$f"
    echo ""
  done
} > project_bundle.txt