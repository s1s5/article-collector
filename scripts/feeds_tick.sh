#!/usr/bin/env bash
# RSS/Atom 収集レーンの 1 ティック。systemd user timer から 1 時間ごとに呼ぶ。
#
# - 見出し（feeds fetch）→ 本文（feeds body --limit 40）の順に実行する
# - 待機は本体側（feeds.toml の feed_interval_ms / body_interval_ms）が持つ
# - ログファイルは作らない。stdout/stderr は journal に落ちる
# - flock で手動実行と自動実行の重なりを防ぐ
# - ビルド禁止のホスト（例: duet3）では ARTICLE_COLLECTOR_SKIP_BUILD=1 を設定する
set -euo pipefail

# systemd user service の PATH には ~/.cargo/bin が入らないことがある。
export PATH="$HOME/.cargo/bin:$PATH"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_DIR"

BIN="$REPO_DIR/target/release/article-collector"
DATA_DIR="$REPO_DIR/data/feeds"
LOCK_FILE="$DATA_DIR/.tick.lock"

mkdir -p "$DATA_DIR"

# release バイナリが無い、またはソースより古いときだけビルドする。
if [[ "${ARTICLE_COLLECTOR_SKIP_BUILD:-0}" == "1" ]]; then
  if [[ ! -x "$BIN" ]]; then
    echo "$(date -Is) binary missing: $BIN (ARTICLE_COLLECTOR_SKIP_BUILD=1)"
    exit 1
  fi
elif [[ ! -x "$BIN" ]] || find src Cargo.toml Cargo.lock -newer "$BIN" -print -quit | grep -q .; then
  cargo build --release
fi

exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "$(date -Is) another feeds tick is running; skip"
  exit 0
fi

status=0
echo "$(date -Is) feeds tick start"
"$BIN" feeds fetch || status=$?
# フィードの失敗があっても本文は進める（取得できた分だけでも貯める）。
"$BIN" feeds body --limit 40 || status=$?
echo "$(date -Is) feeds tick exit=$status"
exit "$status"
