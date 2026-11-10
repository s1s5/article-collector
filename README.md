# article-collector

「ニュース → 市場心理 → 株価」の上流データを蓄積するコレクタ。**3 系統の収集レーン**を持つ。

| レーン | 何を集めるか | 出力 |
|---|---|---|
| **ニュース収集**（既存） | 月次の日本語・英語ニュースを LLM で構造化 | `data/YYYY/MM/{ja,en}/` |
| **アナリスト・コンセンサス収集** | 2-1 水準 / 2-2 改定 / 2-3 分散 / 2-4 上下修正比率 | `data/expectations/` |
| **RSS/Atom 収集** | 国内市場・海外市場・経済系フィードの見出し＋本文 | `data/feeds/` |

3 系統は独立している。`expectations` は既存の `discover` / `collect` / `verify` に一切触らない。
`feeds` は `config.toml` も読まず、`feeds.toml` だけで動く。

---

## 1. 必要なもの

- Rust（edition 2024）
- ローカルサービス（ニュース収集のみ）
  - Ollama 互換の LLM エンドポイント（既定 `http://100.78.108.50:11434`）
  - Crawl4AI（既定 `http://crawl4ai.localhost/md`）
  - SearXNG（既定 `http://searxng.localhost`）

アナリスト・コンセンサス収集は**ネットワークと SQLite だけ**で動く（LLM 不要）。

---

## 2. ビルド

```bash
cargo build --release
cargo test
```

`rusqlite` を `bundled` で使うため、初回ビルドは C コンパイルを含む（数分）。

---

## 3. ニュース収集レーン

```bash
# フェーズ A+B を通しで実行（例: 2007年1月〜12月、日英）
cargo run --release -- collect --from 2007-01 --to 2007-12 --lang both

# フェーズ A だけ（候補 URL を決めて urls.json を書く）
cargo run --release -- discover --from 2007-01 --to 2007-12 --lang ja

# 単一ユニット
cargo run --release -- collect --unit 2007-09/ja

# 検証（LLM も fetch もしない）
cargo run --release -- verify --unit 2007-09/ja --json

# 台帳の集計
cargo run --release -- status
```

### 主なフラグ

| コマンド | フラグ | 意味 |
|---|---|---|
| `discover` | `--mode static\|agent` | `static` は固定クエリ検索、`agent` は rig-agent がツールで探索 |
| `discover` | `--dry-run` | `urls.json` の中身を表示するだけ |
| `discover` | `--rediscover` | 既存の `urls.json` を無視して作り直す |
| `collect` | `--stage a\|b\|all` | A（URL 決定）/ B（取得・抽出）を分けて実行 |
| `collect` | `--with-portal` | 英語の Portal:Current events を候補に含める |
| `collect` | `--force` | 完了済みでも再実行 |
| `verify` | `--json` | 結果を JSON で出す |

### 出力

```
data/
├── YYYY/MM/ja|en/
│   ├── urls.json        候補 URL と採用理由
│   ├── sources.json     取得元の一覧
│   ├── docs/            取得した本文
│   ├── news.json        抽出した項目（LLM）
│   └── dedup.json       重複排除の判定
└── _ledger.jsonl        実行台帳（1 実行 = 1 行）
```

---

## 4. アナリスト・コンセンサス収集レーン

「2. Investor Expectations」の 4 指標を、**無料ソースだけ**で作る。I/B/E/S などの有料契約は使わない。

```bash
# 初期化（冪等）
cargo run --release -- expectations init

# 過去のバックフィル: Wayback の Yahoo q/ae を米国30銘柄・2003-2016 で取得
cargo run --release -- expectations backfill --market us

# 今日ぶんのスナップショット（米国4ソース / 日本1ソース）
cargo run --release -- expectations snapshot --market us
cargo run --release -- expectations snapshot --market jp
cargo run --release -- expectations snapshot --market us,jp

# 毎時の自動実行本体（今日の未完了ユニットだけを差分実行）
cargo run --release -- expectations tick --market us,jp --derive

# 台帳の状態確認（読み取りのみ）
cargo run --release -- expectations tick --report
cargo run --release -- expectations tick --dry-run

# 派生: 2-1〜2-4 の JSONL を書き出す
cargo run --release -- expectations derive --indicator all

# 状態確認
cargo run --release -- expectations status --json
```

**すべて冪等。** 同じコマンドを 2 回実行しても DB の行数は増えない。

### expectations のフラグ

| コマンド | フラグ | 既定 | 意味 |
|---|---|---|---|
| `backfill` | `--ticker aapl,msft` | 設定の全銘柄 | 対象を絞る |
| `backfill` | `--market us` | `us` | 対象市場 |
| `backfill` | `--from 2003` / `--to 2016` | `2003` / `2016` | バックフィル範囲（年） |
| `backfill` | `--refresh` | false | L0 キャッシュを無視して取り直す |
| `snapshot` | `--market us\|jp\|us,jp` | — | 対象市場（カンマ区切り可） |
| `tick` | `--market us\|jp\|us,jp` | `us,jp` | 対象市場（カンマ区切り可） |
| `tick` | `--derive` | false | 取得後に派生 JSONL も更新する |
| `tick` | `--max-attempts N` | 設定値（3） | 1 日の最大試行回数 |
| `tick` | `--report` / `--dry-run` | false | 台帳の表示 / 実行計画の表示（通信しない） |
| `derive` | `--indicator 2-1,2-2` | — | 出力する指標。`all` も可 |
| `status` | `--json` | false | JSON で出す |

### 何が取れて、何が取れないか

| 対象 | 期間 | 状態 |
|---|---|---|
| 米国 30 銘柄 | **2003-10 〜 2016-06** | ○（Wayback。月次被覆 約 66%） |
| 米国 30 銘柄 | 2026-11-09 〜 | ○（日次 4 ソース） |
| 日本 6 銘柄 | 2026-11-09 〜 | ○（当年度 1 期分・円建て） |
| **日本 2000年代** | — | **×（存在しない）** |

### 既知の制約

- **2010 年はほぼ欠測**、**2007 年に 33% が集中**（年をまたぐ比較ではサンプル数を併記する）
- **2003-2004 の 140 ページは期末月の表記が無い** → ティッカーの年度末月から推定し `fiscal_period_estimated=true`
- **分割調整をしていない**（生値）。AAPL の 2014 年 7:1 分割などで段差が出る
- **2-3 は近似**（`STDEV` が無いため `(High−Low)/d2(N)`。主指標は N 非依存の `range_over_mean`）
- **2-4 の 90 日窓は 2008 年で切れる**
- 日次スナップショットは `expectations tick` で自動化（systemd user timer、毎時・差分実行）。
  今日の未完了ユニットだけを取得し、取り逃した日は `snapshot_day.status = 'missed'` として残す
- **本番は duet3（aarch64）**。バイナリは dev 側で
  `cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.41` で作り、
  duet3 ではビルドしない（systemd drop-in で `ARTICLE_COLLECTOR_SKIP_BUILD=1`）。
  dev の timer は停止 + mask 済み

詳細は `data/expectations/README.md`。

### 出力

```
data/expectations/
├── expectations.db          SQLite（schema_version 4）
├── raw/                     生レスポンス（gzip。content-addressed で再取得しない）
├── logs/tick-YYYYMMDD.log   毎時ティックのログ（30 日保持）
├── last_tick.json           直近ティックの結果（監視用）
├── derived/
│   ├── 2-1/{ticker}.jsonl   水準
│   ├── 2-2/{ticker}.jsonl   改定
│   ├── 2-3/{ticker}.jsonl   分散
│   ├── 2-4/{ticker}.jsonl   上下修正比率
│   └── README.md            定義・分割段差・近似の限界
└── README.md
```

---

## 5. RSS/Atom 収集レーン

国内市場・海外市場・経済系の RSS/Atom から**見出し＋URL**を貯め、本文は
ゆっくり後追いで取る。LLM による構造化・要約はしない。既存 2 レーンとは独立している。

```bash
# フィード一覧（通信しない）
cargo run --release -- feeds list
cargo run --release -- feeds list --json

# 各フィードを 1 回 GET し、200 / パース / 件数 / 最新日時を確認する
cargo run --release -- feeds check

# 見出し＋URL を items.jsonl に追記する（--dry-run は取得のみで書き込まない）
cargo run --release -- feeds fetch
cargo run --release -- feeds fetch --feed "ITmedia NEWS"

# 本文待ちキューから取得する（1 本ごとに 4 秒 ±30% 待つ）
cargo run --release -- feeds body
cargo run --release -- feeds body --limit 10 --dry-run

# 状態（読み取りのみ）
cargo run --release -- feeds status --json
```

フィードの追加・停止は `feeds.toml` の編集だけで済む。`enabled = false` で一時停止、
`body = false` で見出しのみ。`config.toml` は読まない。
`--feed NAME` は一時停止中のフィードでも明示指定すれば実行する（動作確認用）。

### 出力

```
data/feeds/
├── state.json             既読キー（90 日で剪定）・本文待ち・直近の実行
└── YYYY-MM-DD/
    ├── items.jsonl        1 行 1 記事（追記）
    └── bodies/<key16>.txt 抽出済み本文
```

`items.jsonl` の 1 行は `key` / `feed` / `lang` / `tags` / `title` / `url` /
`published` / `summary` / `fetched_at` / `body_path` / `body_status` を持つ。
`key` は正規化した URL（`#fragment` と `utm_*` を落とし、末尾 `/` を除く）の SHA-256。

### 待機と取得

- フィード間 5 秒、本文間 4 秒（いずれも ±30% のジッター）。1 回の実行で本文は最大 40 本
- 本文は Crawl4AI を使わず `reqwest` で直接 GET し、`scraper` で
  `<script>/<style>/<nav>/<header>/<footer>` を除いた `<article>`
  （無ければ `<main>` / `<body>`）からテキストを抜く
- 文字コードは `Content-Type` の charset に従う（無ければ UTF-8）。
  置換文字が 1% を超えたら化けているとみなし `body_status = "failed:charset"` を残す
- 失敗した記事は `body_status = "failed:<code>"` を残してキューの末尾へ回し、次回再試行する

### 自動実行

`scripts/systemd/article-collector-feeds.{service,timer}` を user unit として置く。
毎時 `scripts/feeds_tick.sh` が `feeds fetch` → `feeds body --limit 40` を実行する。
`daily_snapshot.sh` と同じく flock で重なりを防ぎ、duet3 では
`ARTICLE_COLLECTOR_SKIP_BUILD=1` でビルドをスキップする。ログは journal に出る。

追加クレートは `feed-rs` 1 本のみ（純 Rust・C 依存なし）。zigbuild の構成は変えていない。

---

## 6. 設定（`config.toml`）

| セクション | 主なキー | 用途 |
|---|---|---|
| `[llm]` | `base_url` / `model` / `concurrency` | ニュース抽出に使う LLM |
| `[fetch]` | `crawl4ai_url` / `interval_ms` | ページ取得 |
| `[items]` | `min` / `max` / `search_hit_ratio` | 1 ユニットあたりの件数制御 |
| `[dedup]` | `jaccard` | 重複排除の閾値 |
| `[store]` | `data_dir` | 出力ルート |
| `[search]` | `base_url` / `pageno` | 検索エンジン |
| `[discover]` | `mode` / `max_turns` / `with_portal` | 候補 URL の探索方針 |
| `[expectations]` | `db_path` / `cdx_interval_ms` / `us_tickers` / `jp_tickers` | コンセンサス収集 |

`--config <path>` で差し替えられる。

**注意**: `[expectations] cdx_interval_ms` は既定 6000。Wayback の CDX は 1.5 秒間隔で叩くと HTTP 000 が約 2 分続く（実測）。下げないこと。

RSS レーンの設定は `config.toml` ではなく `feeds.toml` にある
（`data_dir` / 待機時間 / 上限 / `[[feed]]` の一覧）。`config.toml` を変える必要はない。

---

## 7. テスト

```bash
cargo test
```

280 件。`src/expectations/fixtures/` に実ページ・実 JSON を置いており、ネットワークなしでパーサを検証できる。
`feeds` のテストは RSS/Atom のパース・URL 正規化・本文抽出・charset（Shift_JIS）・状態の剪定を
ネットワークなしで検証する。

`cargo clippy --all-targets -- -D warnings` は**既存モジュールに 19 件の警告が残っている**ため通らない（`expectations` の追加分は 0 件）。

---

## 8. 調査ドキュメント

`data/` 配下にデータ取得方法の調査レポートがある（`data/` は `.gitignore` 対象）。

| パス | 内容 |
|---|---|
| `data/01-capital-concentration/report.md` | 資金集中度（8 指標） |
| `data/02-investor-expectations/` | 期待の集中度（9 サブ項目＋README） |
| `data/03-positioning-imbalance/` | ポジションの偏り（9 サブ項目＋README） |
| `data/04-speculative-intensity/` | 投機強度（11 サブ項目＋README） |
| `data/00-review/2026-11-06-content-audit.md` | 上記の精査結果 |

設計判断の経緯は `thoughts/` にある（`.gitignore` 対象）。
