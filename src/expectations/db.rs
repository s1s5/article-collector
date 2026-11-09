//! SQLite の接続とスキーマ。**SQL はこのファイルに集約する。**
//!
//! DDL は `data/02-investor-expectations/05-extraction-design.md` §2.3 / §4.1 / §4.2。
//! 差分は 2 点: `raw_snapshot.wayback_timestamp`（プラン §8）と、
//! 一意制約への `period_type` 追加（v2。期末日が年度末と一致する四半期で
//! FY が Q を上書きしていたため）、`fiscal_period_estimated` の追加（v3。
//! 2003-2004 のページは期末月が無く、年度末月から推定しているため）。
//!
//! スキーマ版は `PRAGMA user_version` に記録する。

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::expectations::model::{EstimatePoint, RawSnapshot, RevisionCount};

/// 現在のスキーマ版。`PRAGMA user_version` と一致させる。
///
/// 1: P2 の初版（`period_type` が一意制約に無い）
/// 2: `estimate_point` / `revision_count` の一意制約に `period_type` を追加
/// 3: `estimate_point` / `revision_count` に `fiscal_period_estimated` を追加
/// 4: 日次ティックの台帳（`snapshot_day` / `snapshot_unit` / `snapshot_state`）
pub const SCHEMA_VERSION: i64 = 4;

/// 既存 5 テーブル + 日次台帳 3 テーブル。`IF NOT EXISTS` で `init` を冪等にする。
const SCHEMA: &str = r#"
-- 生スナップショット。取得したという事実を必ず1行残す
CREATE TABLE IF NOT EXISTS raw_snapshot (
  id             INTEGER PRIMARY KEY,
  source         TEXT NOT NULL,      -- 'zacks'|'nasdaq_ef'|'nasdaq_em'|'stockanalysis'|'wayback_qae'
  ticker         TEXT NOT NULL,      -- 正規化前の生シンボル
  source_url     TEXT NOT NULL,
  as_of          TEXT NOT NULL,      -- 'YYYY-MM-DD' そのページが示す基準日
  retrieved_at   TEXT NOT NULL,      -- 'YYYY-MM-DD HH:MM:SS' 取得時刻
  http_status    INTEGER NOT NULL,
  content_hash   TEXT NOT NULL,      -- sha256(body)。同一内容の再取得を弾く
  wayback_digest TEXT,               -- L2 のみ。CDX の digest
  wayback_timestamp TEXT,            -- L2 のみ。CDX のタイムスタンプ
  body_path      TEXT,               -- gzip ファイルパス（NULL 可）
  parser_version TEXT,
  parse_status   TEXT NOT NULL,      -- 'ok'|'partial'|'failed'
  UNIQUE (source, ticker, content_hash)
);

-- 水準（2-1 / 2-2 / 2-3 の入力）。1行 = 1つの数値
CREATE TABLE IF NOT EXISTS estimate_point (
  id             INTEGER PRIMARY KEY,
  raw_id         INTEGER NOT NULL REFERENCES raw_snapshot(id),
  source         TEXT NOT NULL,
  ticker         TEXT NOT NULL,      -- 正規化後
  as_of          TEXT NOT NULL,      -- この推定値が有効だった日付
  fiscal_period  TEXT NOT NULL,      -- 期末日 'YYYY-MM-DD'（'FY2009' 形式は保存しない）
  period_type    TEXT NOT NULL,      -- 'FY'|'Q'
  fiscal_period_estimated INTEGER NOT NULL DEFAULT 0, -- 期末日を年度末月から推定したか
  metric         TEXT NOT NULL,
  lag_days       INTEGER NOT NULL DEFAULT 0,  -- 0/7/30/60/90
  value          REAL,
  unit           TEXT NOT NULL,      -- 'per_share'|'currency'|'count'
  currency       TEXT,               -- 'USD'|'JPY'
  num_estimates  INTEGER,            -- その行の N（分かる場合）
  -- 期末日が年度末と一致する四半期（例: AAPL 2012-09-30）で FY と Q が
  -- 同じキーになるため、`period_type` を必ず含める。
  UNIQUE (source, ticker, as_of, fiscal_period, period_type, metric, lag_days)
);
CREATE INDEX IF NOT EXISTS ix_ep_series ON estimate_point(ticker, fiscal_period, metric, as_of);

-- 改定件数（2-4 の入力）
CREATE TABLE IF NOT EXISTS revision_count (
  id             INTEGER PRIMARY KEY,
  raw_id         INTEGER NOT NULL REFERENCES raw_snapshot(id),
  source         TEXT NOT NULL,
  ticker         TEXT NOT NULL,
  as_of          TEXT NOT NULL,
  fiscal_period  TEXT NOT NULL,
  period_type    TEXT NOT NULL,      -- 'FY'|'Q'（estimate_point と同じ理由で必要）
  fiscal_period_estimated INTEGER NOT NULL DEFAULT 0, -- 期末日を推定したか
  window_days    INTEGER NOT NULL,   -- 7/30/60/90
  up_count       INTEGER,
  down_count     INTEGER,
  UNIQUE (source, ticker, as_of, fiscal_period, period_type, window_days)
);

CREATE TABLE IF NOT EXISTS ticker_identity (
  source        TEXT NOT NULL,
  source_symbol TEXT NOT NULL,     -- 'AAPL', '7203.T'
  local_code    TEXT,              -- '7203'
  isin          TEXT,
  cusip         TEXT,
  exchange      TEXT,              -- 'NASDAQ'|'NYSE'|'TSE'
  company_name  TEXT,
  valid_from    TEXT NOT NULL,
  valid_to      TEXT,              -- NULL = 現在も有効
  PRIMARY KEY (source, source_symbol, valid_from)
);

CREATE TABLE IF NOT EXISTS split_factor (
  ticker     TEXT NOT NULL,
  ex_date    TEXT NOT NULL,
  factor     REAL NOT NULL,     -- 1株→N株 なら N。7:1 なら 7.0
  source     TEXT NOT NULL,
  PRIMARY KEY (ticker, ex_date)
);

-- 日次ティックの日レベル台帳。1 日 1 市場 1 行。
CREATE TABLE IF NOT EXISTS snapshot_day (
  run_date    TEXT NOT NULL,          -- 'YYYY-MM-DD'（Asia/Tokyo）
  market      TEXT NOT NULL,          -- 'us'|'jp'
  status      TEXT NOT NULL,          -- 'pending'|'partial'|'ok'|'missed'
  started_at  TEXT,
  finished_at TEXT,
  note        TEXT,
  PRIMARY KEY (run_date, market)
);

-- 日次ティックのユニット台帳。差分実行と再開の最小単位。
CREATE TABLE IF NOT EXISTS snapshot_unit (
  run_date    TEXT NOT NULL,
  market      TEXT NOT NULL,
  ticker      TEXT NOT NULL,
  source      TEXT NOT NULL,
  status      TEXT NOT NULL,          -- 'ok'|'partial'|'failed'
  attempts    INTEGER NOT NULL DEFAULT 0,
  last_http   INTEGER,
  last_error  TEXT,
  first_ok_at TEXT,
  last_try_at TEXT NOT NULL,
  PRIMARY KEY (run_date, market, ticker, source)
);
CREATE INDEX IF NOT EXISTS ix_su_date ON snapshot_unit(run_date, market, status);

-- tick をまたいで保持する単一行 state。
CREATE TABLE IF NOT EXISTS snapshot_state (
  key   TEXT PRIMARY KEY,             -- 'last_seen_date'
  value TEXT NOT NULL
);
"#;

/// 各テーブルの行数とスキーマ版。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// `PRAGMA user_version`。未 init なら 0。
    pub schema_version: i64,
    pub raw_snapshot: i64,
    pub estimate_point: i64,
    pub revision_count: i64,
    pub ticker_identity: i64,
    pub split_factor: i64,
}

/// DB を開く。親ディレクトリが無ければ作る。
///
/// WAL は読み書きの同時実行を許すため、日次スナップショットと派生を
/// 別プロセスで走らせても詰まりにくい。`foreign_keys` は既定 OFF なので明示する。
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
        .context("set pragmas")?;
    Ok(conn)
}

/// スキーマを作る。**冪等**（既にあれば何もしない）。
///
/// 旧スキーマ（v1）の DB は一意制約を ALTER で外せないため、テーブルを
/// 作り直して行を引き継ぐ。
pub fn init_schema(conn: &Connection) -> Result<()> {
    let version = schema_version(conn)?;
    if version < SCHEMA_VERSION && has_table(conn, "estimate_point")? {
        if version < 2 {
            migrate_from_v1(conn)?;
        }
        if version < 3 {
            migrate_to_v3(conn)?;
        }
    }
    conn.execute_batch(SCHEMA).context("init schema")?;
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
        .context("set schema version")?;
    Ok(())
}

/// `PRAGMA user_version`。読めない場合は 0。
pub fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn has_table(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// v1 → v2。`estimate_point` は `period_type` を持っていたのでそのまま写す。
///
/// v1 の `revision_count` は `period_type` が無く、FY と Q のどちらが残ったか
/// 判別できない。**再 backfill で作り直せる**ため移行せずに捨てる。
fn migrate_from_v1(conn: &Connection) -> Result<()> {
    eprintln!("スキーマ移行: v1 -> v2（period_type を一意制約に追加）");
    conn.execute_batch(
        "BEGIN;
         ALTER TABLE estimate_point RENAME TO estimate_point_v1;
         ALTER TABLE revision_count RENAME TO revision_count_v1;
         DROP INDEX IF EXISTS ix_ep_series;",
    )
    .context("begin v1 migration")?;

    let copied = conn.execute_batch(SCHEMA).and_then(|()| {
        conn.execute_batch(
            "INSERT INTO estimate_point (
               id, raw_id, source, ticker, as_of, fiscal_period, period_type,
               metric, lag_days, value, unit, currency, num_estimates
             )
             SELECT id, raw_id, source, ticker, as_of, fiscal_period, period_type,
               metric, lag_days, value, unit, currency, num_estimates
             FROM estimate_point_v1;",
        )
    });
    if let Err(error) = copied {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(error).context("migrate estimate_point to v2");
    }

    conn.execute_batch(
        "DROP TABLE estimate_point_v1;
         DROP TABLE revision_count_v1;
         COMMIT;",
    )
    .context("finish v1 migration")?;
    Ok(())
}

/// v2 → v3。`fiscal_period_estimated` を足す。既存行は 0（推定していない）。
///
/// 列の追加だけなので、テーブルの作り直しはしない。
fn migrate_to_v3(conn: &Connection) -> Result<()> {
    eprintln!("スキーマ移行: v2 -> v3（fiscal_period_estimated を追加）");
    for table in ["estimate_point", "revision_count"] {
        if has_column(conn, table, "fiscal_period_estimated")? {
            continue;
        }
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN fiscal_period_estimated INTEGER NOT NULL DEFAULT 0"
        ))
        .with_context(|| format!("add fiscal_period_estimated to {table}"))?;
    }
    Ok(())
}

/// 各テーブルの行数。**読み取り専用。**
pub fn counts(conn: &Connection) -> Result<Counts> {
    Ok(Counts {
        schema_version: schema_version(conn)?,
        raw_snapshot: table_count(conn, "raw_snapshot")?,
        estimate_point: table_count(conn, "estimate_point")?,
        revision_count: table_count(conn, "revision_count")?,
        ticker_identity: table_count(conn, "ticker_identity")?,
        split_factor: table_count(conn, "split_factor")?,
    })
}

/// `init` 前の DB でも 0 を返す（`status` を先に叩けるように）。
fn table_count(conn: &Connection, table: &str) -> Result<i64> {
    let exists: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(0);
    }
    // `table` は上の 5 つの固定文字列だけ。外から来た値は渡さない。
    Ok(
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })?,
    )
}

/// `snapshot_day.status` の語彙。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayStatus {
    Pending,
    Partial,
    Ok,
    Missed,
}

impl DayStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Partial => "partial",
            Self::Ok => "ok",
            Self::Missed => "missed",
        }
    }
}

/// `snapshot_day` の 1 行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotDay {
    pub run_date: String,
    pub market: String,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub note: Option<String>,
}

impl SnapshotDay {
    pub fn new(run_date: &str, market: &str, status: DayStatus) -> Self {
        Self {
            run_date: run_date.to_owned(),
            market: market.to_owned(),
            status: status.as_str().to_owned(),
            started_at: None,
            finished_at: None,
            note: None,
        }
    }
}

/// `snapshot_unit` の 1 行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotUnit {
    pub run_date: String,
    pub market: String,
    pub ticker: String,
    pub source: String,
    pub status: String,
    pub attempts: i64,
    pub last_http: Option<i64>,
    pub last_error: Option<String>,
    pub first_ok_at: Option<String>,
    pub last_try_at: String,
}

impl SnapshotUnit {
    pub fn new(
        run_date: &str,
        market: &str,
        ticker: &str,
        source: &str,
        last_try_at: &str,
    ) -> Self {
        Self {
            run_date: run_date.to_owned(),
            market: market.to_owned(),
            ticker: ticker.to_owned(),
            source: source.to_owned(),
            status: "failed".to_owned(),
            attempts: 0,
            last_http: None,
            last_error: None,
            first_ok_at: None,
            last_try_at: last_try_at.to_owned(),
        }
    }
}

/// 日レベル台帳を upsert する。`started_at` は最初の値を保つ。
pub fn upsert_day(conn: &Connection, day: &SnapshotDay) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO snapshot_day (run_date, market, status, started_at, finished_at, note)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT (run_date, market) DO UPDATE SET
          status = excluded.status,
          started_at = COALESCE(snapshot_day.started_at, excluded.started_at),
          finished_at = COALESCE(excluded.finished_at, snapshot_day.finished_at),
          note = excluded.note
        "#,
        params![
            day.run_date,
            day.market,
            day.status,
            day.started_at,
            day.finished_at,
            day.note,
        ],
    )
    .context("upsert snapshot_day")?;
    Ok(())
}

/// ユニット台帳を upsert する。`first_ok_at` は最初の成功時刻を保つ。
pub fn upsert_unit(conn: &Connection, unit: &SnapshotUnit) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO snapshot_unit (
          run_date, market, ticker, source, status, attempts,
          last_http, last_error, first_ok_at, last_try_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT (run_date, market, ticker, source) DO UPDATE SET
          status = excluded.status,
          attempts = excluded.attempts,
          last_http = excluded.last_http,
          last_error = excluded.last_error,
          first_ok_at = COALESCE(snapshot_unit.first_ok_at, excluded.first_ok_at),
          last_try_at = excluded.last_try_at
        "#,
        params![
            unit.run_date,
            unit.market,
            unit.ticker,
            unit.source,
            unit.status,
            unit.attempts,
            unit.last_http,
            unit.last_error,
            unit.first_ok_at,
            unit.last_try_at,
        ],
    )
    .context("upsert snapshot_unit")?;
    Ok(())
}

/// 指定日の市場状態。行が無ければ `None`。
pub fn day_status(conn: &Connection, run_date: &str, market: &str) -> Result<Option<String>> {
    let mut statement = conn
        .prepare("SELECT status FROM snapshot_day WHERE run_date = ?1 AND market = ?2")
        .context("prepare day_status")?;
    let mut rows = statement
        .query(params![run_date, market])
        .context("query day_status")?;
    match rows.next().context("read day_status")? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// 指定日の市場の台帳行。
pub fn select_day(conn: &Connection, run_date: &str, market: &str) -> Result<Option<SnapshotDay>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT run_date, market, status, started_at, finished_at, note
            FROM snapshot_day WHERE run_date = ?1 AND market = ?2
            "#,
        )
        .context("prepare select_day")?;
    let mut rows = statement
        .query(params![run_date, market])
        .context("query select_day")?;
    match rows.next().context("read select_day")? {
        Some(row) => Ok(Some(SnapshotDay {
            run_date: row.get(0)?,
            market: row.get(1)?,
            status: row.get(2)?,
            started_at: row.get(3)?,
            finished_at: row.get(4)?,
            note: row.get(5)?,
        })),
        None => Ok(None),
    }
}

/// 指定日の市場の全ユニット。並びは `ticker, source` で固定する。
pub fn select_units(conn: &Connection, run_date: &str, market: &str) -> Result<Vec<SnapshotUnit>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT run_date, market, ticker, source, status, attempts,
                   last_http, last_error, first_ok_at, last_try_at
            FROM snapshot_unit
            WHERE run_date = ?1 AND market = ?2
            ORDER BY ticker, source
            "#,
        )
        .context("prepare select_units")?;
    let rows = statement
        .query_map(params![run_date, market], |row| {
            Ok(SnapshotUnit {
                run_date: row.get(0)?,
                market: row.get(1)?,
                ticker: row.get(2)?,
                source: row.get(3)?,
                status: row.get(4)?,
                attempts: row.get(5)?,
                last_http: row.get(6)?,
                last_error: row.get(7)?,
                first_ok_at: row.get(8)?,
                last_try_at: row.get(9)?,
            })
        })
        .context("select_units")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("read snapshot_unit rows")
}

/// 欠測日を `missed` として足す。既に `ok` / `partial` の日は上書きしない。
/// 新しく足したら `true`。
pub fn mark_missed(conn: &Connection, run_date: &str, market: &str) -> Result<bool> {
    let changed = conn
        .execute(
            r#"
            INSERT INTO snapshot_day (run_date, market, status, note)
            VALUES (?1, ?2, ?3, 'tick が実行されなかった日')
            ON CONFLICT (run_date, market) DO NOTHING
            "#,
            params![run_date, market, DayStatus::Missed.as_str()],
        )
        .context("insert missed day")?;
    Ok(changed > 0)
}

/// 今日より前の `pending` を `missed` に落とす。
///
/// ティックが途中で落ちた日は `snapshot_day.status = 'pending'` のまま残る。
/// 翌日以降のティックでこれを `missed` に昇格させないと、台帳上「実行中」に
/// 見え続けてしまう。`ok` / `partial` / `missed` は触らない。
pub fn mark_stale_pending_as_missed(conn: &Connection, today: &str) -> Result<usize> {
    let changed = conn
        .execute(
            r#"
            UPDATE snapshot_day
               SET status = 'missed',
                   note = 'tick が完了しなかった日'
             WHERE run_date < ?1 AND status = 'pending'
            "#,
            [today],
        )
        .context("mark stale pending days as missed")?;
    Ok(changed)
}

/// `snapshot_state.last_seen_date`。未初期化なら `None`。
pub fn last_seen_date(conn: &Connection) -> Result<Option<String>> {
    let mut statement = conn
        .prepare("SELECT value FROM snapshot_state WHERE key = 'last_seen_date'")
        .context("prepare last_seen_date")?;
    let mut rows = statement.query([]).context("query last_seen_date")?;
    match rows.next().context("read last_seen_date")? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// `snapshot_state.last_seen_date` を更新する。
pub fn set_last_seen_date(conn: &Connection, run_date: &str) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO snapshot_state (key, value) VALUES ('last_seen_date', ?1)
        ON CONFLICT (key) DO UPDATE SET value = excluded.value
        "#,
        [run_date],
    )
    .context("upsert last_seen_date")?;
    Ok(())
}

/// 同じ `(source, ticker, content_hash)` の raw があれば、その `body_path` を返す。
///
/// 外側の `Option` は「行があるか」、内側は `body_path` が NULL かどうか。
/// 行があれば生ファイルを書き直さない判定に使う。
pub fn find_raw_body_path(
    conn: &Connection,
    source: &str,
    ticker: &str,
    content_hash: &str,
) -> Result<Option<Option<String>>> {
    let mut statement = conn
        .prepare(
            "SELECT body_path FROM raw_snapshot \
             WHERE source = ?1 AND ticker = ?2 AND content_hash = ?3",
        )
        .context("prepare find_raw_body_path")?;
    let mut rows = statement
        .query(params![source, ticker, content_hash])
        .context("query find_raw_body_path")?;
    match rows.next().context("read find_raw_body_path")? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

/// 1 ページ分の書き込み結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageInsert {
    pub raw_id: i64,
    /// `raw_snapshot` を新しく作ったか（既存の content_hash なら false）。
    pub inserted: bool,
    pub points: usize,
    pub revisions: usize,
}

/// 1 ページ（raw + 抽出行）を 1 トランザクションで書く。
///
/// 同じページを何度流しても件数は増えない。`points` / `revisions` の
/// `raw_id` はここで確定した値に書き換える。
pub fn insert_page(
    conn: &mut Connection,
    raw: &RawSnapshot,
    points: &mut [EstimatePoint],
    revisions: &mut [RevisionCount],
) -> Result<PageInsert> {
    let transaction = conn.transaction().context("begin page transaction")?;
    let existing = count_raw_matches(&transaction, raw)?;
    let raw_id = insert_raw_snapshot(&transaction, raw)?;
    for point in points.iter_mut() {
        point.raw_id = raw_id;
    }
    for revision in revisions.iter_mut() {
        revision.raw_id = raw_id;
    }
    let point_count = upsert_estimate_points(&transaction, points)?;
    let revision_count = upsert_revision_counts(&transaction, revisions)?;
    transaction.commit().context("commit page transaction")?;

    Ok(PageInsert {
        raw_id,
        inserted: existing == 0,
        points: point_count,
        revisions: revision_count,
    })
}

fn count_raw_matches(conn: &Connection, raw: &RawSnapshot) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM raw_snapshot WHERE source = ?1 AND ticker = ?2 AND content_hash = ?3",
        params![raw.source, raw.ticker, raw.content_hash],
        |row| row.get(0),
    )?)
}

/// `raw_snapshot` を 1 行足す。同じ `(source, ticker, content_hash)` があれば
/// その `id` を返す（**重複行は作らない**）。
pub fn insert_raw_snapshot(conn: &Connection, raw: &RawSnapshot) -> Result<i64> {
    conn.execute(
        r#"
        INSERT INTO raw_snapshot (
          source, ticker, source_url, as_of, retrieved_at, http_status,
          content_hash, wayback_digest, wayback_timestamp, body_path,
          parser_version, parse_status
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
        ON CONFLICT (source, ticker, content_hash) DO NOTHING
        "#,
        params![
            raw.source,
            raw.ticker,
            raw.source_url,
            raw.as_of,
            raw.retrieved_at,
            raw.http_status,
            raw.content_hash,
            raw.wayback_digest,
            raw.wayback_timestamp,
            raw.body_path,
            raw.parser_version,
            raw.parse_status,
        ],
    )
    .context("insert raw_snapshot")?;

    if conn.changes() > 0 {
        return Ok(conn.last_insert_rowid());
    }
    conn.query_row(
        "SELECT id FROM raw_snapshot WHERE source = ?1 AND ticker = ?2 AND content_hash = ?3",
        params![raw.source, raw.ticker, raw.content_hash],
        |row| row.get(0),
    )
    .context("select existing raw_snapshot id")
}

/// `estimate_point` をまとめて upsert する。
///
/// トランザクションは呼び出し側が張る（1 ページ = 1 トランザクションにするため）。
pub fn upsert_estimate_points(conn: &Connection, points: &[EstimatePoint]) -> Result<usize> {
    let mut statement = conn
        .prepare(
            r#"
            INSERT INTO estimate_point (
              raw_id, source, ticker, as_of, fiscal_period, period_type,
              fiscal_period_estimated, metric, lag_days, value, unit, currency,
              num_estimates
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            ON CONFLICT (source, ticker, as_of, fiscal_period, period_type, metric, lag_days)
            DO UPDATE SET
              raw_id = excluded.raw_id,
              period_type = excluded.period_type,
              fiscal_period_estimated = excluded.fiscal_period_estimated,
              value = excluded.value,
              unit = excluded.unit,
              currency = excluded.currency,
              num_estimates = excluded.num_estimates
            "#,
        )
        .context("prepare estimate upsert")?;

    let mut count = 0;
    for point in points {
        count += statement
            .execute(params![
                point.raw_id,
                point.source,
                point.ticker,
                point.as_of,
                point.fiscal_period,
                point.period_type,
                point.fiscal_period_estimated,
                point.metric.as_str(),
                point.lag_days,
                point.value,
                point.unit,
                point.currency,
                point.num_estimates,
            ])
            .context("upsert estimate_point")?;
    }
    Ok(count)
}

/// `revision_count` をまとめて upsert する。
///
/// トランザクションは呼び出し側が張る（1 ページ = 1 トランザクションにするため）。
pub fn upsert_revision_counts(conn: &Connection, revisions: &[RevisionCount]) -> Result<usize> {
    let mut statement = conn
        .prepare(
            r#"
            INSERT INTO revision_count (
              raw_id, source, ticker, as_of, fiscal_period, period_type,
              fiscal_period_estimated, window_days, up_count, down_count
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT (source, ticker, as_of, fiscal_period, period_type, window_days)
            DO UPDATE SET
              raw_id = excluded.raw_id,
              fiscal_period_estimated = excluded.fiscal_period_estimated,
              up_count = excluded.up_count,
              down_count = excluded.down_count
            "#,
        )
        .context("prepare revision upsert")?;

    let mut count = 0;
    for revision in revisions {
        count += statement
            .execute(params![
                revision.raw_id,
                revision.source,
                revision.ticker,
                revision.as_of,
                revision.fiscal_period,
                revision.period_type,
                revision.fiscal_period_estimated,
                revision.window_days,
                revision.up_count,
                revision.down_count,
            ])
            .context("upsert revision_count")?;
    }
    Ok(count)
}

/// 派生（L2）用に `estimate_point` を全件読む。**読み取り専用。**
///
/// 並び順は固定する（呼び出し側でも安定ソートするが、入力順に依存しないため）。
pub fn select_estimate_points(conn: &Connection) -> Result<Vec<EstimatePoint>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT id, raw_id, source, ticker, as_of, fiscal_period, period_type,
                   fiscal_period_estimated, metric, lag_days, value, unit, currency,
                   num_estimates
            FROM estimate_point
            ORDER BY ticker, source, as_of, fiscal_period, period_type, metric, lag_days
            "#,
        )
        .context("prepare estimate_point select")?;

    let rows = statement
        .query_map([], |row| {
            Ok(EstimatePoint {
                id: row.get(0)?,
                raw_id: row.get(1)?,
                source: row.get(2)?,
                ticker: row.get(3)?,
                as_of: row.get(4)?,
                fiscal_period: row.get(5)?,
                period_type: row.get(6)?,
                fiscal_period_estimated: row.get::<_, i64>(7)? != 0,
                metric: metric_column(row, 8)?,
                lag_days: row.get(9)?,
                value: row.get(10)?,
                unit: row.get(11)?,
                currency: row.get(12)?,
                num_estimates: row.get(13)?,
            })
        })
        .context("select estimate_point")?;

    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("read estimate_point rows")
}

/// 派生（L2）用に `revision_count` を全件読む。**読み取り専用。**
pub fn select_revision_counts(conn: &Connection) -> Result<Vec<RevisionCount>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT id, raw_id, source, ticker, as_of, fiscal_period, period_type,
                   fiscal_period_estimated, window_days, up_count, down_count
            FROM revision_count
            ORDER BY ticker, source, as_of, fiscal_period, period_type, window_days
            "#,
        )
        .context("prepare revision_count select")?;

    let rows = statement
        .query_map([], |row| {
            Ok(RevisionCount {
                id: row.get(0)?,
                raw_id: row.get(1)?,
                source: row.get(2)?,
                ticker: row.get(3)?,
                as_of: row.get(4)?,
                fiscal_period: row.get(5)?,
                period_type: row.get(6)?,
                fiscal_period_estimated: row.get::<_, i64>(7)? != 0,
                window_days: row.get(8)?,
                up_count: row.get(9)?,
                down_count: row.get(10)?,
            })
        })
        .context("select revision_count")?;

    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("read revision_count rows")
}

/// 再パース対象の 1 ページ（L0 キャッシュ済みの Wayback ページ）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPage {
    pub id: i64,
    pub ticker: String,
    /// 'YYYY-MM-DD'
    pub as_of: String,
    pub wayback_timestamp: Option<String>,
    pub body_path: Option<String>,
    pub parser_version: Option<String>,
}

/// 1 銘柄の `wayback_qae` ページを、L0 の本文を読める形で返す。**読み取り専用。**
///
/// 並びは `as_of` → `id` で固定する（再パースを決定的にする）。
pub fn select_qae_pages(conn: &Connection, ticker: &str) -> Result<Vec<CachedPage>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT id, ticker, as_of, wayback_timestamp, body_path, parser_version
            FROM raw_snapshot
            WHERE source = ?1 AND ticker = ?2
            ORDER BY as_of, id
            "#,
        )
        .context("prepare qae page select")?;
    let rows = statement
        .query_map(
            params![crate::expectations::parse_qae::SOURCE, ticker],
            |row| {
                Ok(CachedPage {
                    id: row.get(0)?,
                    ticker: row.get(1)?,
                    as_of: row.get(2)?,
                    wayback_timestamp: row.get(3)?,
                    body_path: row.get(4)?,
                    parser_version: row.get(5)?,
                })
            },
        )
        .context("select qae pages")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("read qae pages")
}

/// `raw_id` に紐づく `as_of` の一覧（`estimate_point` と `revision_count` の和）。
///
/// 同じ内容のページが別の日付で取得されると `raw_snapshot` は 1 行のまま
/// `as_of` だけが増える。再パースではその全 `as_of` を作り直す必要がある。
pub fn select_page_as_ofs(conn: &Connection, raw_id: i64) -> Result<Vec<String>> {
    let mut statement = conn
        .prepare(
            r#"
            SELECT as_of FROM estimate_point WHERE raw_id = ?1
            UNION
            SELECT as_of FROM revision_count WHERE raw_id = ?1
            ORDER BY as_of
            "#,
        )
        .context("prepare as_of select")?;
    let rows = statement
        .query_map([raw_id], |row| row.get::<_, String>(0))
        .context("select as_of")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("read as_of rows")
}

/// 1 ページ（`raw_id` × `as_of`）の抽出行を**入れ替える**（再パース用）。
///
/// 期末日の推定を変えるとキーが変わり、upsert だけでは古い行が残る。
/// そのため同じ `(raw_id, as_of)` の行を消してから書き直す。`as_of` を条件に
/// 入れるのは、同じ本文を別の日付で取得したページの行を巻き込まないため。
/// `raw_snapshot` の `parser_version` / `parse_status` も更新する。
/// 返すのは (水準行数, 改定行数)。
pub fn replace_page_rows(
    conn: &mut Connection,
    raw_id: i64,
    as_of: &str,
    points: &mut [EstimatePoint],
    revisions: &mut [RevisionCount],
    parser_version: &str,
    parse_status: &str,
) -> Result<(usize, usize)> {
    let transaction = conn.transaction().context("begin replace transaction")?;
    transaction
        .execute(
            "DELETE FROM estimate_point WHERE raw_id = ?1 AND as_of = ?2",
            params![raw_id, as_of],
        )
        .context("delete estimate_point")?;
    transaction
        .execute(
            "DELETE FROM revision_count WHERE raw_id = ?1 AND as_of = ?2",
            params![raw_id, as_of],
        )
        .context("delete revision_count")?;
    for point in points.iter_mut() {
        point.raw_id = raw_id;
    }
    for revision in revisions.iter_mut() {
        revision.raw_id = raw_id;
    }
    let point_count = upsert_estimate_points(&transaction, points)?;
    let revision_count = upsert_revision_counts(&transaction, revisions)?;
    transaction
        .execute(
            "UPDATE raw_snapshot SET parser_version = ?1, parse_status = ?2 WHERE id = ?3",
            params![parser_version, parse_status, raw_id],
        )
        .context("update raw_snapshot parser_version")?;
    transaction.commit().context("commit replace transaction")?;
    Ok((point_count, revision_count))
}

/// `metric` 列を語彙へ戻す。未知の語彙は**黙って捨てず**エラーにする。
fn metric_column(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<crate::expectations::model::Metric> {
    use std::str::FromStr;

    let text: String = row.get(index)?;
    crate::expectations::model::Metric::from_str(&text).map_err(|message| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            )),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("article-collector-tests");
        dir.join(name)
    }

    #[test]
    fn init_creates_tables_and_is_idempotent() -> Result<()> {
        let path = temp_db("init.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;
        // 2 回目が落ちないこと = 冪等。
        init_schema(&conn)?;

        let tables: BTreeSet<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(
            tables,
            [
                "estimate_point",
                "raw_snapshot",
                "revision_count",
                "snapshot_day",
                "snapshot_state",
                "snapshot_unit",
                "split_factor",
                "ticker_identity",
            ]
            .map(str::to_owned)
            .into_iter()
            .collect::<BTreeSet<_>>()
        );
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn counts_start_at_zero_for_every_table() -> Result<()> {
        let path = temp_db("counts.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;
        let counts = counts(&conn)?;
        assert_eq!(counts.raw_snapshot, 0);
        assert_eq!(counts.estimate_point, 0);
        assert_eq!(counts.revision_count, 0);
        assert_eq!(counts.ticker_identity, 0);
        assert_eq!(counts.split_factor, 0);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn counts_before_init_are_zero() -> Result<()> {
        let path = temp_db("before-init.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        assert_eq!(counts(&conn)?.raw_snapshot, 0);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// `open` は接続ごとに WAL と外部キー制約を有効にする。
    #[test]
    fn open_enables_wal_and_foreign_keys() -> Result<()> {
        let path = temp_db("pragmas.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(foreign_keys, 1);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn open_creates_parent_directory() -> Result<()> {
        let dir = std::env::temp_dir().join("article-collector-tests/nested/deep");
        let _ =
            std::fs::remove_dir_all(std::env::temp_dir().join("article-collector-tests/nested"));
        let path = dir.join("x.sqlite");
        let conn = open(&path)?;
        init_schema(&conn)?;
        assert!(path.exists());
        drop(conn);
        let _ =
            std::fs::remove_dir_all(std::env::temp_dir().join("article-collector-tests/nested"));
        Ok(())
    }

    /// `wayback_timestamp` はプラン §8 の追加列。
    #[test]
    fn raw_snapshot_has_wayback_timestamp() -> Result<()> {
        let path = temp_db("columns.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;
        let has: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('raw_snapshot') WHERE name = 'wayback_timestamp'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(has, 1);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    fn sample_raw(hash: &str) -> RawSnapshot {
        RawSnapshot {
            id: None,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            source_url:
                "http://web.archive.org/web/20070103000000id_/http://finance.yahoo.com/q/ae?s=aapl"
                    .to_owned(),
            as_of: "2007-01-03".to_owned(),
            retrieved_at: "2026-11-09 10:00:00".to_owned(),
            http_status: 200,
            content_hash: hash.to_owned(),
            wayback_digest: Some("DIGEST".to_owned()),
            wayback_timestamp: Some("20070103000000".to_owned()),
            body_path: None,
            parser_version: Some("qae-1".to_owned()),
            parse_status: "ok".to_owned(),
        }
    }

    fn sample_point(raw_id: i64) -> EstimatePoint {
        EstimatePoint {
            id: None,
            raw_id,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2007-01-03".to_owned(),
            fiscal_period: "2006-12-31".to_owned(),
            period_type: "Q".to_owned(),
            fiscal_period_estimated: false,
            metric: crate::expectations::model::Metric::EpsMean,
            lag_days: 0,
            value: Some(0.78),
            unit: "per_share".to_owned(),
            currency: Some("USD".to_owned()),
            num_estimates: Some(24),
        }
    }

    fn sample_revision() -> RevisionCount {
        RevisionCount {
            id: None,
            raw_id: 0,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2007-01-03".to_owned(),
            fiscal_period: "2006-12-31".to_owned(),
            period_type: "Q".to_owned(),
            fiscal_period_estimated: false,
            window_days: 30,
            up_count: Some(4),
            down_count: Some(0),
        }
    }

    /// 期末日が年度末と一致する四半期は FY と Q が同じキーになる。
    /// v1 では FY が Q を上書きしていた。v2 では両方が残る。
    #[test]
    fn fy_and_q_coexist_at_the_same_period_end() -> Result<()> {
        let path = temp_db("fy-q.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut conn = open(&path)?;
        init_schema(&conn)?;

        let raw = sample_raw("hash-fyq");
        let mut points = vec![sample_point(0), sample_point(0)];
        points[0].value = Some(8.75);
        points[1].period_type = "FY".to_owned();
        points[1].value = Some(44.29);
        let mut revisions = vec![sample_revision(), sample_revision()];
        revisions[1].period_type = "FY".to_owned();
        revisions[1].up_count = Some(9);

        insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        assert_eq!(counts(&conn)?.estimate_point, 2);
        assert_eq!(counts(&conn)?.revision_count, 2);

        let values: Vec<(String, f64)> = conn
            .prepare("SELECT period_type, value FROM estimate_point ORDER BY period_type DESC")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(values, [("Q".to_owned(), 8.75), ("FY".to_owned(), 44.29)]);

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn init_records_schema_version() -> Result<()> {
        let path = temp_db("version.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        assert_eq!(schema_version(&conn)?, 0);
        init_schema(&conn)?;
        assert_eq!(schema_version(&conn)?, SCHEMA_VERSION);
        assert_eq!(counts(&conn)?.schema_version, SCHEMA_VERSION);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// v1 の DB（user_version=1）を init し直すと行を保ったまま v2 になる。
    #[test]
    fn migrates_v1_rows_and_drops_old_revisions() -> Result<()> {
        let path = temp_db("migrate.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut conn = open(&path)?;
        init_schema(&conn)?;
        let raw = sample_raw("hash-migrate");
        let mut points = vec![sample_point(0)];
        let mut revisions = vec![sample_revision()];
        insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        conn.execute_batch("PRAGMA user_version = 1")?;

        init_schema(&conn)?;
        assert_eq!(schema_version(&conn)?, SCHEMA_VERSION);
        assert_eq!(counts(&conn)?.estimate_point, 1);
        // v1 の revision_count は period_type 不明なので移行しない。
        assert_eq!(counts(&conn)?.revision_count, 0);
        let leftover: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE '%_v1'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(leftover, 0);
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// v2 の DB を v3 に移行できる。列が増え、既存行は 0（未推定）のまま残る。
    #[test]
    fn migrates_v2_to_v3_adding_estimated_column() -> Result<()> {
        let path = temp_db("migrate-v3.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut conn = open(&path)?;
        init_schema(&conn)?;
        let raw = sample_raw("hash-migrate-v3");
        let mut points = vec![sample_point(0)];
        let mut revisions = vec![sample_revision()];
        insert_page(&mut conn, &raw, &mut points, &mut revisions)?;

        // v2 の形（列が無い）に戻す。
        conn.execute_batch(
            "ALTER TABLE estimate_point DROP COLUMN fiscal_period_estimated;
             ALTER TABLE revision_count DROP COLUMN fiscal_period_estimated;
             PRAGMA user_version = 2;",
        )?;
        assert!(!has_column(
            &conn,
            "estimate_point",
            "fiscal_period_estimated"
        )?);

        init_schema(&conn)?;
        assert_eq!(schema_version(&conn)?, SCHEMA_VERSION);
        assert!(has_column(
            &conn,
            "estimate_point",
            "fiscal_period_estimated"
        )?);
        assert!(has_column(
            &conn,
            "revision_count",
            "fiscal_period_estimated"
        )?);
        assert_eq!(counts(&conn)?.estimate_point, 1);
        assert_eq!(counts(&conn)?.revision_count, 1);
        let estimated: Vec<i64> = conn
            .prepare("SELECT fiscal_period_estimated FROM estimate_point")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(estimated, vec![0]);

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// 同じ raw を 2 回入れても行数は 1。返る id は同じ。
    #[test]
    fn insert_raw_snapshot_is_idempotent() -> Result<()> {
        let path = temp_db("raw-idempotent.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;

        let raw = sample_raw("hash-1");
        let first = insert_raw_snapshot(&conn, &raw)?;
        let second = insert_raw_snapshot(&conn, &raw)?;
        assert_eq!(first, second);
        assert_eq!(counts(&conn)?.raw_snapshot, 1);

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// 同じ内容のページを 2 回流しても estimate_point / revision_count は増えない。
    #[test]
    fn insert_page_is_idempotent() -> Result<()> {
        let path = temp_db("page-idempotent.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut conn = open(&path)?;
        init_schema(&conn)?;

        let raw = sample_raw("hash-2");
        let revision = RevisionCount {
            id: None,
            raw_id: 0,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2007-01-03".to_owned(),
            fiscal_period: "2006-12-31".to_owned(),
            period_type: "Q".to_owned(),
            fiscal_period_estimated: false,
            window_days: 30,
            up_count: Some(4),
            down_count: Some(0),
        };

        let mut points = vec![sample_point(0)];
        let mut revisions = vec![revision];
        let first = insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        assert!(first.inserted);
        assert_eq!(first.points, 1);

        let mut points = vec![sample_point(0)];
        let mut revisions = vec![RevisionCount {
            id: None,
            raw_id: 0,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2007-01-03".to_owned(),
            fiscal_period: "2006-12-31".to_owned(),
            period_type: "Q".to_owned(),
            fiscal_period_estimated: false,
            window_days: 30,
            up_count: Some(4),
            down_count: Some(0),
        }];
        let second = insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        assert!(!second.inserted);

        let counts = counts(&conn)?;
        assert_eq!(counts.raw_snapshot, 1);
        assert_eq!(counts.estimate_point, 1);
        assert_eq!(counts.revision_count, 1);

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// v4 の台帳は同じキーを upsert でき、`first_ok_at` と開始時刻を保つ。
    #[test]
    fn snapshot_ledger_is_idempotent_and_keeps_first_success() -> Result<()> {
        let path = temp_db("ledger.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;

        let mut day = SnapshotDay::new("2026-11-09", "us", DayStatus::Pending);
        day.started_at = Some("2026-11-09 09:00:00".to_owned());
        upsert_day(&conn, &day)?;
        day.status = DayStatus::Partial.as_str().to_owned();
        day.started_at = Some("2026-11-09 10:00:00".to_owned());
        upsert_day(&conn, &day)?;

        let stored = select_day(&conn, "2026-11-09", "us")?.expect("day exists");
        assert_eq!(stored.status, "partial");
        assert_eq!(stored.started_at.as_deref(), Some("2026-11-09 09:00:00"));

        let mut unit =
            SnapshotUnit::new("2026-11-09", "us", "aapl", "zacks", "2026-11-09 09:10:00");
        unit.status = "ok".to_owned();
        unit.attempts = 1;
        unit.first_ok_at = Some("2026-11-09 09:10:00".to_owned());
        upsert_unit(&conn, &unit)?;
        unit.status = "failed".to_owned();
        unit.attempts = 2;
        unit.first_ok_at = Some("2026-11-09 09:30:00".to_owned());
        upsert_unit(&conn, &unit)?;

        let units = select_units(&conn, "2026-11-09", "us")?;
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].status, "failed");
        assert_eq!(units[0].attempts, 2);
        assert_eq!(units[0].first_ok_at.as_deref(), Some("2026-11-09 09:10:00"));

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// 欠測は `missed` を足すだけで、既存の `ok` を上書きしない。
    #[test]
    fn mark_missed_does_not_overwrite_existing_day() -> Result<()> {
        let path = temp_db("missed.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;

        assert!(mark_missed(&conn, "2026-11-07", "us")?);
        assert!(!mark_missed(&conn, "2026-11-07", "us")?);
        assert_eq!(
            day_status(&conn, "2026-11-07", "us")?.as_deref(),
            Some("missed")
        );

        let ok = SnapshotDay::new("2026-11-08", "us", DayStatus::Ok);
        upsert_day(&conn, &ok)?;
        assert!(!mark_missed(&conn, "2026-11-08", "us")?);
        assert_eq!(
            day_status(&conn, "2026-11-08", "us")?.as_deref(),
            Some("ok")
        );

        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn last_seen_date_roundtrips() -> Result<()> {
        let path = temp_db("last-seen.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path)?;
        init_schema(&conn)?;
        assert_eq!(last_seen_date(&conn)?, None);
        set_last_seen_date(&conn, "2026-11-09")?;
        assert_eq!(last_seen_date(&conn)?.as_deref(), Some("2026-11-09"));
        set_last_seen_date(&conn, "2026-11-10")?;
        assert_eq!(last_seen_date(&conn)?.as_deref(), Some("2026-11-10"));
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    /// 既知の指紋は body_path を返し、無い指紋は `None` を返す。
    #[test]
    fn find_raw_body_path_distinguishes_missing_row() -> Result<()> {
        let path = temp_db("find-raw.sqlite");
        let _ = std::fs::remove_file(&path);
        let mut conn = open(&path)?;
        init_schema(&conn)?;
        assert_eq!(find_raw_body_path(&conn, "zacks", "aapl", "h")?, None);

        let mut raw = sample_raw("h");
        raw.source = "zacks".to_owned();
        raw.body_path = Some("/tmp/x.html.gz".to_owned());
        let mut points = Vec::new();
        let mut revisions = Vec::new();
        insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        assert_eq!(
            find_raw_body_path(&conn, "zacks", "aapl", "h")?,
            Some(Some("/tmp/x.html.gz".to_owned()))
        );
        let _ = std::fs::remove_file(&path);
        Ok(())
    }
}
