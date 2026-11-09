#!/usr/bin/env bash
# 日次スナップショットの 1 ティック。systemd user timer から 1 時間ごとに呼ぶ。
#
# - 同じ日の 2 回目以降は tick 側が即終了する（通信 0）
# - flock で手動実行と自動実行の重なりを防ぐ
# - ログは data/expectations/logs/tick-YYYYMMDD.log（30 日で削除）
# - 結果は tick が data/expectations/last_tick.json に書く
set -euo pipefail

# systemd user service の PATH には ~/.cargo/bin が入らないことがある。
export PATH="$HOME/.cargo/bin:$PATH"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_DIR"

BIN="$REPO_DIR/target/release/article-collector"
DATA_DIR="$REPO_DIR/data/expectations"
LOG_DIR="$DATA_DIR/logs"
LOCK_FILE="$DATA_DIR/.tick.lock"
LOG="$LOG_DIR/tick-$(date +%Y%m%d).log"

mkdir -p "$LOG_DIR"

# release バイナリが無い、またはソースより古いときだけビルドする。
# ビルド禁止のホスト（例: duet3）では ARTICLE_COLLECTOR_SKIP_BUILD=1 を設定する。
if [[ "${ARTICLE_COLLECTOR_SKIP_BUILD:-0}" == "1" ]]; then
  if [[ ! -x "$BIN" ]]; then
    echo "$(date -Is) binary missing: $BIN (ARTICLE_COLLECTOR_SKIP_BUILD=1)" >>"$LOG"
    exit 1
  fi
elif [[ ! -x "$BIN" ]] || find src Cargo.toml Cargo.lock -newer "$BIN" -print -quit | grep -q .; then
  cargo build --release >>"$LOG" 2>&1
fi

# 30 日より古いログを削除する。
find "$LOG_DIR" -maxdepth 1 -type f -name 'tick-*.log' -mtime +30 -delete

# スクリプトと tick で同じロックを使う。tick 側は環境変数で二重取得を避ける。
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
  echo "$(date -Is) another tick is running; skip" >>"$LOG"
  exit 0
fi

export ARTICLE_COLLECTOR_TICK_LOCK_HELD=1
set +e
"$BIN" expectations tick --market us,jp --derive --json >>"$LOG" 2>&1
status=$?
set -e
echo "$(date -Is) tick exit=$status" >>"$LOG"
exit "$status"
