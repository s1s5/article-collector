//! アナリスト・コンセンサスの収集レーン（分岐D）。
//!
//! 既存の `discover` / `collect` / `verify` とは独立したサブコマンド群で、
//! 既存の収集経路には一切触らない。
//!
//! P2 で動くのは `init` / `status` / `backfill --ticker <US 銘柄>`。
//! P4 で `snapshot --market us`、P6 で `snapshot --market jp`（東証）が動く。

pub mod browser;
pub mod db;
pub mod derive;
pub mod live;
pub mod model;
pub mod parse_live;
pub mod parse_qae;
pub mod tick;
pub mod wayback;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::config::ExpectationsCfg;
use crate::expectations::model::RawSnapshot;

/// スキーマを作る（冪等）。作った DB のパスを返す。
pub fn run_init(cfg: &ExpectationsCfg) -> Result<PathBuf> {
    let path = PathBuf::from(&cfg.db_path);
    db::init_schema(&db::open(&path)?)?;
    Ok(path)
}

/// 各テーブルの行数を数える。**読み取り専用。**
pub fn run_status(cfg: &ExpectationsCfg) -> Result<db::Counts> {
    let path = Path::new(&cfg.db_path);
    if !path.exists() {
        // まだ `init` していない。DB ファイルを作らずに 0 件を返す。
        return Ok(db::Counts::default());
    }
    db::counts(&db::open(path)?)
}

/// Wayback を走査して L0 → L1（P2 は米国のみ）。
///
/// `ticker` が `Some` ならカンマ区切りの銘柄だけを対象にする。
/// 省略時は `market` の設定銘柄すべて。`market` は P2 では `us` だけを許す。
pub fn run_backfill(
    cfg: &ExpectationsCfg,
    ticker: Option<&str>,
    market: &str,
    from: &str,
    to: &str,
    refresh: bool,
) -> Result<()> {
    if market != "us" {
        anyhow::bail!("backfill は market=us のみ対応（P2）。jp は P6 以降");
    }
    let tickers = resolve_tickers(cfg, ticker, market)?;
    if tickers.is_empty() {
        anyhow::bail!("対象ティッカーが空");
    }

    let mut conn = db::open(Path::new(&cfg.db_path))?;
    db::init_schema(&conn)?;

    let state_path = wayback::state_path(&cfg.raw_dir);
    let mut state = wayback::load_state(&state_path)?;

    let runtime = tokio::runtime::Runtime::new().context("create tokio runtime")?;
    let mut pages_written = 0_usize;
    let mut points_written = 0_usize;
    let mut failed: Vec<String> = Vec::new();
    let range = BackfillRange { from, to, refresh };

    runtime.block_on(async {
        let mut wayback = wayback::Wayback::new(
            &cfg.raw_dir,
            Duration::from_millis(cfg.cdx_interval_ms),
            Duration::from_millis(cfg.fetch_interval_ms),
            Duration::from_secs(cfg.http_timeout_sec),
        )?;

        for ticker in &tickers {
            let finished = state
                .tickers
                .get(ticker)
                .is_some_and(|progress| progress.done);
            if finished && !refresh {
                // 取得は完了している。L0 キャッシュだけで再パースする
                // （2003-2004 の期末月の推定を反映するため）。
                match reparse_cached_ticker(&mut conn, cfg, ticker) {
                    Ok((0, 0)) => {
                        let progress = &state.tickers[ticker];
                        eprintln!(
                            "{ticker}: 完了済み（{} pages, last_ts={}）、スキップ",
                            progress.pages,
                            progress.last_ts.as_deref().unwrap_or("-")
                        );
                    }
                    Ok((pages, points)) => {
                        eprintln!("{ticker}: キャッシュから再パース {pages} ページ / {points} 行");
                        pages_written += pages;
                        points_written += points;
                    }
                    Err(error) => {
                        eprintln!("{ticker}: 再パース失敗（次回再開）: {error:#}");
                        failed.push(ticker.clone());
                    }
                }
                continue;
            }

            // 1 銘柄の失敗で全体を止めない。進捗はページ単位で残っているので次回再開できる。
            match backfill_ticker(
                &mut conn,
                &mut wayback,
                &mut state,
                &state_path,
                ticker,
                &range,
            )
            .await
            {
                Ok((pages, points)) => {
                    pages_written += pages;
                    points_written += points;
                }
                Err(error) => {
                    eprintln!("{ticker}: 失敗（次回再開）: {error:#}");
                    failed.push(ticker.clone());
                }
            }
        }

        Ok::<(), anyhow::Error>(())
    })?;

    eprintln!(
        "backfill: 書き込み {pages_written} ページ（新規 raw_snapshot + 再パース） / \
         estimate_point {points_written} 行"
    );
    if failed.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "backfill: {} 銘柄が失敗（他は完了）: {}",
        failed.len(),
        failed.join(", ")
    )
}

/// 1 銘柄ぶんの走査条件。
struct BackfillRange<'a> {
    from: &'a str,
    to: &'a str,
    refresh: bool,
}

/// 1 銘柄ぶんの backfill。進捗はページ単位で `backfill_state.json` に残す。
///
/// 戻り値は (新規 raw_snapshot, upsert した estimate_point)。
async fn backfill_ticker(
    conn: &mut rusqlite::Connection,
    wayback: &mut wayback::Wayback,
    state: &mut wayback::BackfillState,
    state_path: &Path,
    ticker: &str,
    range: &BackfillRange<'_>,
) -> Result<(usize, usize)> {
    let entries = wayback
        .query_cdx(ticker, range.from, range.to)
        .await
        .with_context(|| format!("{ticker} の CDX 取得"))?;
    let total = entries.len();
    if total == 0 {
        eprintln!("{ticker}: CDX にスナップショットが無い");
        let progress = state.progress_mut(ticker);
        progress.done = true;
        progress.pages = 0;
        wayback::save_state(state_path, state)?;
        return Ok((0, 0));
    }

    let mut pages = 0_usize;
    let mut points = 0_usize;

    // 1 パス目: 月表記のあるページから年度末月を集計する。
    // 2003-2004 のページは列見出しに期末月が無いので、この月で期末日を組み立てる。
    let mut months = Vec::new();
    for entry in entries.iter() {
        let snapshot = wayback
            .fetch_snapshot(entry, ticker, range.refresh)
            .await
            .with_context(|| format!("{ticker} {} の取得", entry.timestamp))?;
        if let Some(month) = parse_qae::current_year_month(&snapshot.body) {
            months.push(month);
        }
    }
    let fiscal_year_end_month = parse_qae::fiscal_year_end_month(months.iter().copied());
    match fiscal_year_end_month {
        Some(month) => eprintln!(
            "{ticker}: 年度末月 {month} 月（{} ページの見出しから集計）",
            months.len()
        ),
        None => eprintln!("{ticker}: 年度末月が分からない（期末月の無い列は出さない）"),
    }

    for (index, entry) in entries.iter().enumerate() {
        let snapshot = wayback
            .fetch_snapshot(entry, ticker, range.refresh)
            .await
            .with_context(|| format!("{ticker} {} の取得", entry.timestamp))?;
        let content_hash = sha256_hex(snapshot.body.as_bytes());
        let as_of = timestamp_date(&entry.timestamp)?;

        let (mut estimate_points, mut revision_counts, parse_status) =
            match parse_qae::parse_qae_with_fiscal_year_end(
                &snapshot.body,
                ticker,
                &entry.timestamp,
                fiscal_year_end_month,
            ) {
                Ok(parsed) => {
                    let status = if parsed.estimate_points.is_empty() {
                        "partial"
                    } else {
                        "ok"
                    };
                    (parsed.estimate_points, parsed.revision_counts, status)
                }
                Err(error) => {
                    // 取得したという事実は残す。読めなかったことは parse_status に書く。
                    eprintln!("{ticker} {}: パース失敗: {error:#}", entry.timestamp);
                    (Vec::new(), Vec::new(), "failed")
                }
            };

        let raw = RawSnapshot {
            id: None,
            source: parse_qae::SOURCE.to_owned(),
            ticker: ticker.to_owned(),
            source_url: format!(
                "http://web.archive.org/web/{}id_/http://finance.yahoo.com/q/ae?s={ticker}",
                entry.timestamp
            ),
            as_of,
            retrieved_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            http_status: i64::from(snapshot.http_status),
            content_hash,
            wayback_digest: Some(entry.digest.clone()),
            wayback_timestamp: Some(entry.timestamp.clone()),
            body_path: Some(snapshot.path.to_string_lossy().into_owned()),
            parser_version: Some(parse_qae::PARSER_VERSION.to_owned()),
            parse_status: parse_status.to_owned(),
        };

        let outcome = db::insert_page(conn, &raw, &mut estimate_points, &mut revision_counts)
            .with_context(|| format!("{ticker} {} の DB 書き込み", entry.timestamp))?;
        if outcome.inserted {
            pages += 1;
        }
        points += outcome.points;

        let progress = state.progress_mut(ticker);
        progress.done = false;
        progress.last_ts = Some(entry.timestamp.clone());
        progress.pages = index + 1;
        wayback::save_state(state_path, state)?;

        if (index + 1) % 10 == 0 {
            eprintln!("{ticker} {}/{} pages, {} points", index + 1, total, points);
        }
    }

    let progress = state.progress_mut(ticker);
    progress.done = true;
    progress.pages = total;
    wayback::save_state(state_path, state)?;
    eprintln!("{ticker} {}/{} pages, {} points", total, total, points);
    Ok((pages, points))
}

/// 完了済みティッカーのページを、L0 キャッシュだけで再パースする。
///
/// ネットワークには出ない。`parser_version` が現在の版と違うページだけを対象にし、
/// 同じ銘柄の月表記つきページから年度末月を決めて期末日を組み立て直す。
/// 戻り値は (再パースしたページ数, 書き込んだ estimate_point 行数)。
fn reparse_cached_ticker(
    conn: &mut rusqlite::Connection,
    cfg: &ExpectationsCfg,
    ticker: &str,
) -> Result<(usize, usize)> {
    let pages = db::select_qae_pages(conn, ticker)?;
    if pages.is_empty() {
        return Ok((0, 0));
    }
    let pending: Vec<&db::CachedPage> = pages
        .iter()
        .filter(|page| page.parser_version.as_deref() != Some(parse_qae::PARSER_VERSION))
        .collect();
    if pending.is_empty() {
        return Ok((0, 0));
    }

    // 年度末月は、版に関係なく全ページの見出しから集計する。
    let mut months = Vec::new();
    for page in &pages {
        let Ok(body) = read_cached_body(cfg, page) else {
            continue;
        };
        if let Some(month) = parse_qae::current_year_month(&body) {
            months.push(month);
        }
    }
    let fiscal_year_end_month = parse_qae::fiscal_year_end_month(months);
    if let Some(month) = fiscal_year_end_month {
        eprintln!("{ticker}: 年度末月 {month} 月（再パース）");
    }

    let mut reparsed = 0_usize;
    let mut points_written = 0_usize;
    for page in pending {
        let body = match read_cached_body(cfg, page) {
            Ok(body) => body,
            Err(error) => {
                // 本文が無いページは据え置く（次回もう一度試す）。
                eprintln!("{ticker} {}: L0 の本文が読めない: {error:#}", page.as_of);
                continue;
            }
        };
        // 同じ本文を別の日付で取得したページは raw_snapshot が 1 行のまま
        // as_of だけが増える。その全 as_of を作り直す。
        let mut as_ofs = db::select_page_as_ofs(conn, page.id)?;
        if !as_ofs.iter().any(|as_of| as_of == &page.as_of) {
            as_ofs.push(page.as_of.clone());
            as_ofs.sort();
        }
        for as_of in as_ofs {
            let (mut points, mut revisions, parse_status) =
                match parse_qae::parse_qae_with_fiscal_year_end(
                    &body,
                    ticker,
                    &as_of,
                    fiscal_year_end_month,
                ) {
                    Ok(parsed) => {
                        let status = if parsed.estimate_points.is_empty() {
                            "partial"
                        } else {
                            "ok"
                        };
                        (parsed.estimate_points, parsed.revision_counts, status)
                    }
                    Err(error) => {
                        eprintln!("{ticker} {as_of}: 再パース失敗: {error:#}");
                        (Vec::new(), Vec::new(), "failed")
                    }
                };
            let (point_count, _) = db::replace_page_rows(
                conn,
                page.id,
                &as_of,
                &mut points,
                &mut revisions,
                parse_qae::PARSER_VERSION,
                parse_status,
            )
            .with_context(|| format!("{ticker} {as_of} の再パース書き込み"))?;
            points_written += point_count;
        }
        reparsed += 1;
    }
    Ok((reparsed, points_written))
}

/// L0 キャッシュの本文を読む。`body_path` が読めなければ保存規則から組み立てる。
fn read_cached_body(cfg: &ExpectationsCfg, page: &db::CachedPage) -> Result<String> {
    if let Some(path) = &page.body_path
        && let Ok(body) = std::fs::read_to_string(path)
    {
        return Ok(body);
    }
    let timestamp = page
        .wayback_timestamp
        .as_deref()
        .with_context(|| format!("{}: wayback_timestamp が無い", page.as_of))?;
    let path = Path::new(&cfg.raw_dir)
        .join("wayback")
        .join(&page.ticker)
        .join(format!("{timestamp}.html"));
    std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

fn resolve_tickers(
    cfg: &ExpectationsCfg,
    ticker: Option<&str>,
    market: &str,
) -> Result<Vec<String>> {
    match ticker {
        Some(list) => {
            let tickers: Vec<String> = list
                .split(',')
                .map(|item| item.trim().to_ascii_lowercase())
                .filter(|item| !item.is_empty())
                .collect();
            Ok(tickers)
        }
        None => match market {
            "us" => Ok(cfg.us_tickers.clone()),
            other => anyhow::bail!("未知の market: {other}"),
        },
    }
}

/// `YYYYMMDDhhmmss` -> `YYYY-MM-DD`。
fn timestamp_date(timestamp: &str) -> Result<String> {
    if !timestamp.is_ascii()
        || timestamp.len() < 8
        || !timestamp.as_bytes()[..8].iter().all(u8::is_ascii_digit)
    {
        anyhow::bail!("Wayback タイムスタンプが不正: {timestamp}");
    }
    Ok(format!(
        "{}-{}-{}",
        &timestamp[0..4],
        &timestamp[4..6],
        &timestamp[6..8]
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 今日ぶんの日次スナップショット（米国 4 ソース + 東証 1 ソース）。
///
/// `market` は `us` / `jp` / `us,jp`（カンマ区切り。順序は指定順、重複は落とす）。
/// 1 銘柄 × 1 ソースを 1 トランザクションで書く。取得に失敗しても
/// `raw_snapshot` に HTTP 状態と `parse_status='failed'` を残す
/// （「取得したが読めなかった」を消さない）。同じ内容なら `content_hash` で
/// 弾かれ、2 回実行しても行は増えない。
pub fn run_snapshot(cfg: &ExpectationsCfg, market: &str) -> Result<()> {
    let markets = parse_snapshot_markets(market)?;
    if markets.iter().all(|market| market.tickers(cfg).is_empty()) {
        anyhow::bail!("対象ティッカーが空（config.toml の us_tickers / jp_tickers を確認）");
    }

    let mut conn = db::open(Path::new(&cfg.db_path))?;
    db::init_schema(&conn)?;
    let as_of = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();

    let runtime = tokio::runtime::Runtime::new().context("create tokio runtime")?;
    let mut fetcher = live::Fetcher::new(
        &cfg.raw_dir,
        Duration::from_millis(cfg.live_interval_min_ms),
        Duration::from_millis(cfg.live_interval_max_ms),
        Duration::from_secs(cfg.http_timeout_sec),
        cfg.zacks_retry,
        live::BrowserConfig::from_cfg(cfg),
    )?;
    let result = runtime.block_on(async {
        for market in &markets {
            let tickers = market.tickers(cfg);
            if tickers.is_empty() {
                eprintln!("{}: 対象ティッカーが空、スキップ", market.name());
                continue;
            }

            let mut summary = SnapshotSummary::default();
            for ticker in &tickers {
                for &source in market.sources() {
                    let target = market.target(ticker);
                    summary.total_source(source);
                    match snapshot_one(
                        &mut conn,
                        &mut fetcher,
                        target,
                        source,
                        &as_of,
                        Path::new(&cfg.raw_dir),
                    )
                    .await
                    {
                        Ok(outcome) => {
                            if outcome.parse_status != "failed" {
                                summary.ok_source(source);
                            } else if source == live::Source::Zacks {
                                summary.zacks_failed += 1;
                            }
                            summary.record(&outcome);
                            eprintln!(
                                "{} {} {}: {} {} new / {} parsed",
                                market.name(),
                                ticker,
                                source.as_str(),
                                outcome.parse_status,
                                outcome.new_points,
                                outcome.points
                            );
                        }
                        Err(error) => {
                            // 1 ソースの失敗で全体を止めない（日次は欠測を残して次回に回す）。
                            eprintln!(
                                "{} {} {} 失敗: {error:#}",
                                market.name(),
                                ticker,
                                source.as_str()
                            );
                            summary.failures.push(format!(
                                "{} {} {}",
                                market.name(),
                                ticker,
                                source.as_str()
                            ));
                            if source == live::Source::Zacks {
                                summary.zacks_failed += 1;
                            }
                        }
                    }
                }
            }
            summary.report(*market, tickers.len());
        }
        // `shutdown()` は Err で抜けた経路でも呼ぶ（下の result の外で実行する）。
        Ok::<(), anyhow::Error>(())
    });
    // D3: snapshot 終了時にブラウザセッションを必ず停止する。
    runtime.block_on(fetcher.shutdown());
    result?;

    Ok(())
}

/// `--market` の 1 要素。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Market {
    /// 米国。stockanalysis は `stocks/{ticker}`。4 ソース。
    Us,
    /// 東証。stockanalysis は `quote/tyo/{code}`。stockanalysis の 1 ソースだけ。
    Jp,
}

impl Market {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Us => "us",
            Self::Jp => "jp",
        }
    }

    pub(crate) fn sources(self) -> &'static [live::Source] {
        match self {
            Self::Us => &live::ALL_SOURCES,
            Self::Jp => &live::TYO_SOURCES,
        }
    }

    pub(crate) fn tickers(self, cfg: &ExpectationsCfg) -> Vec<String> {
        match self {
            Self::Us => cfg.us_tickers.clone(),
            Self::Jp => cfg.jp_tickers.clone(),
        }
    }

    fn target(self, code: &str) -> Target<'_> {
        match self {
            Self::Us => Target::Us(code),
            Self::Jp => Target::Tyo(code),
        }
    }
}

/// `us,jp` のような指定を市場の一覧にする。**未知の市場はエラー**（黙って無視しない）。
pub(crate) fn parse_snapshot_markets(spec: &str) -> Result<Vec<Market>> {
    let mut markets: Vec<Market> = Vec::new();
    for requested in spec
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let market = match requested {
            "us" => Market::Us,
            "jp" => Market::Jp,
            other => anyhow::bail!("未知の market: {other}（us / jp / us,jp）"),
        };
        if !markets.contains(&market) {
            markets.push(market);
        }
    }
    if markets.is_empty() {
        anyhow::bail!("market が空（--market us / jp / us,jp）");
    }
    Ok(markets)
}

/// 1 回の取得対象。市場によって URL・通貨・パーサ版が変わる。
#[derive(Debug, Clone, Copy)]
enum Target<'a> {
    /// 米国株（`stocks/{ticker}`、通貨 USD）。
    Us(&'a str),
    /// 東証（`quote/tyo/{code}`、通貨 JPY）。
    Tyo(&'a str),
}

impl<'a> Target<'a> {
    fn ticker(self) -> &'a str {
        match self {
            Self::Us(ticker) | Self::Tyo(ticker) => ticker,
        }
    }

    async fn fetch(
        self,
        fetcher: &mut live::Fetcher,
        source: live::Source,
    ) -> Result<live::Fetched> {
        match self {
            Self::Us(ticker) => fetcher.fetch(source, ticker).await,
            Self::Tyo(code) => fetcher.fetch_tyo(source, code).await,
        }
    }

    fn parse(
        self,
        source: live::Source,
        body: &str,
        as_of: &str,
    ) -> Result<parse_live::ParsedLive> {
        match self {
            Self::Us(ticker) => parse_live::parse(source, body, ticker, as_of),
            Self::Tyo(code) => parse_live::parse_tyo(source, body, code, as_of),
        }
    }

    fn parser_version(self, source: live::Source) -> &'static str {
        match self {
            Self::Us(_) => parse_live::parser_version(source),
            Self::Tyo(_) => parse_live::parser_version_tyo(source),
        }
    }
}

/// 1 ソース分の書き込み結果。
pub(crate) struct SourceOutcome {
    pub inserted: bool,
    /// 実際に増えた行数（upsert で更新だけなら 0）。
    pub new_points: usize,
    pub new_revisions: usize,
    /// パースできた行数（upsert の実行数）。
    pub points: usize,
    pub parse_status: &'static str,
}

/// 1 銘柄 × 1 ソース。取得 → パース → 1 トランザクションで書き込み。
async fn snapshot_one(
    conn: &mut rusqlite::Connection,
    fetcher: &mut live::Fetcher,
    target: Target<'_>,
    source: live::Source,
    as_of: &str,
    raw_dir: &Path,
) -> Result<SourceOutcome> {
    let fetched = target.fetch(fetcher, source).await?;
    process_target(conn, target, source, fetched, as_of, raw_dir)
}

/// 取得済みの 1 ページをパースして DB と L0 に書く。
///
/// `tick` は `Fetcher` を直接持たず、この関数に `Fetched` を渡す。
pub(crate) fn process_fetched(
    conn: &mut rusqlite::Connection,
    market: Market,
    ticker: &str,
    source: live::Source,
    fetched: live::Fetched,
    as_of: &str,
    raw_dir: &Path,
) -> Result<SourceOutcome> {
    process_target(conn, market.target(ticker), source, fetched, as_of, raw_dir)
}

fn process_target(
    conn: &mut rusqlite::Connection,
    target: Target<'_>,
    source: live::Source,
    fetched: live::Fetched,
    as_of: &str,
    raw_dir: &Path,
) -> Result<SourceOutcome> {
    let ticker = target.ticker();
    let (mut points, mut revisions, parse_status, fingerprint) = if fetched.http_status == 200 {
        match target.parse(source, &fetched.body, as_of) {
            Ok(parsed) => {
                let status =
                    if parsed.estimate_points.is_empty() && parsed.revision_counts.is_empty() {
                        "partial"
                    } else {
                        "ok"
                    };
                let fingerprint = parse_live::fingerprint(&parsed);
                (
                    parsed.estimate_points,
                    parsed.revision_counts,
                    status,
                    fingerprint,
                )
            }
            Err(error) => {
                eprintln!("{ticker} {}: パース失敗: {error:#}", source.as_str());
                (
                    Vec::new(),
                    Vec::new(),
                    "failed",
                    live::content_fingerprint(source, &fetched.body),
                )
            }
        }
    } else {
        (
            Vec::new(),
            Vec::new(),
            "failed",
            live::content_fingerprint(source, &fetched.body),
        )
    };

    // 同じ指紋の raw が既にあれば生ファイルを書き直さない（プラン D3 の第 3 層）。
    // 新規のときだけ gzip を 1 個作る。
    let content_hash = sha256_hex(format!("{as_of}\n{fingerprint}").as_bytes());
    let body_path = match db::find_raw_body_path(conn, source.as_str(), ticker, &content_hash)? {
        Some(path) => path,
        None => Some(
            live::save_body_gz(raw_dir, source, ticker, as_of, &content_hash, &fetched.body)?
                .to_string_lossy()
                .into_owned(),
        ),
    };

    let raw = RawSnapshot {
        id: None,
        source: source.as_str().to_owned(),
        ticker: ticker.to_owned(),
        source_url: fetched.url.clone(),
        as_of: as_of.to_owned(),
        retrieved_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        http_status: i64::from(fetched.http_status),
        // 意味的指紋に取得日を前置する。同じ日の再実行は同じハッシュ、
        // 翌日は内容が同じでも別の観測として残る。
        content_hash,
        wayback_digest: None,
        wayback_timestamp: None,
        body_path,
        parser_version: Some(target.parser_version(source).to_owned()),
        parse_status: parse_status.to_owned(),
    };

    let before = db::counts(conn).context("count rows before insert")?;
    let outcome = db::insert_page(conn, &raw, &mut points, &mut revisions)
        .with_context(|| format!("{ticker} {} の DB 書き込み", source.as_str()))?;
    let after = db::counts(conn).context("count rows after insert")?;
    Ok(SourceOutcome {
        inserted: outcome.inserted,
        new_points: (after.estimate_point - before.estimate_point).max(0) as usize,
        new_revisions: (after.revision_count - before.revision_count).max(0) as usize,
        points: outcome.points,
        parse_status,
    })
}

/// 実行中の集計。`source` ごとの成功率を最後に出す。
#[derive(Debug, Default)]
struct SnapshotSummary {
    new_raw: usize,
    points: usize,
    revisions: usize,
    ok_sources: BTreeMap<&'static str, usize>,
    total_sources: BTreeMap<&'static str, usize>,
    failures: Vec<String>,
    zacks_failed: usize,
}

impl SnapshotSummary {
    fn total_source(&mut self, source: live::Source) {
        *self.total_sources.entry(source.as_str()).or_default() += 1;
    }

    fn ok_source(&mut self, source: live::Source) {
        *self.ok_sources.entry(source.as_str()).or_default() += 1;
    }

    fn record(&mut self, outcome: &SourceOutcome) {
        if outcome.inserted {
            self.new_raw += 1;
        }
        self.points += outcome.new_points;
        self.revisions += outcome.new_revisions;
    }

    fn report(&self, market: Market, tickers: usize) {
        eprintln!(
            "snapshot[{}]: 新規 raw_snapshot {} 件 / 新規 estimate_point {} 件 / 新規 revision_count {} 件",
            market.name(),
            self.new_raw,
            self.points,
            self.revisions
        );
        for source in market.sources() {
            let name = source.as_str();
            let ok = self.ok_sources.get(name).copied().unwrap_or(0);
            let total = self.total_sources.get(name).copied().unwrap_or(0);
            eprintln!("  {name}: {ok}/{total} 成功");
        }
        if self.zacks_failed > 0 {
            eprintln!(
                "  zacks が {} 銘柄で失敗（nasdaq_ef / nasdaq_em が代替）",
                self.zacks_failed
            );
        }
        if !self.failures.is_empty() {
            eprintln!(
                "  失敗一覧（{} 件、raw_snapshot に残したものを含む）:",
                self.failures.len()
            );
            for failure in &self.failures {
                eprintln!("    {failure}");
            }
        }
        eprintln!("  対象銘柄（{}）: {tickers}", market.name());
    }
}

/// L1 → L2（2-1〜2-4 の JSONL）。
///
/// `indicator` は `all` かカンマ区切りの `2-1`〜`2-4`。**冪等**で、同じ DB から
/// 2 回実行すると同じファイルがバイト一致でできる（生成時刻を出力しない）。
///
/// データが無い銘柄も空ファイルを作る（ファイルの有無でカバレッジを数えられる）。
pub fn run_derive(cfg: &ExpectationsCfg, indicator: &str) -> Result<()> {
    let requested = derive::parse_indicators(indicator)?;
    let db_path = Path::new(&cfg.db_path);
    if !db_path.exists() {
        anyhow::bail!(
            "DB が無い: {}（先に `expectations init` / `backfill` / `snapshot`）",
            db_path.display()
        );
    }
    let conn = db::open(db_path)?;
    db::init_schema(&conn)?;

    let points = db::select_estimate_points(&conn)?;
    let revisions = db::select_revision_counts(&conn)?;
    eprintln!(
        "derive: estimate_point {} 行 / revision_count {} 行",
        points.len(),
        revisions.len()
    );

    // 設定の銘柄 + DB に出てくる銘柄。DB が空でも設定ぶんの空ファイルは作る。
    // 日本株（`jp_tickers`）もファイルの有無でカバレッジを数えられるよう含める。
    let mut ticker_set: BTreeSet<String> = cfg
        .us_tickers
        .iter()
        .chain(cfg.jp_tickers.iter())
        .map(|ticker| ticker.trim().to_ascii_lowercase())
        .filter(|ticker| !ticker.is_empty())
        .collect();
    for point in &points {
        ticker_set.insert(point.ticker.to_ascii_lowercase());
    }
    for revision in &revisions {
        ticker_set.insert(revision.ticker.to_ascii_lowercase());
    }
    let tickers: Vec<String> = ticker_set
        .into_iter()
        .filter(|ticker| !ticker.is_empty())
        .collect();
    if tickers.is_empty() {
        anyhow::bail!("対象ティッカーが空（config.toml の us_tickers / jp_tickers か DB を確認）");
    }

    // 4 指標は常に計算する（README の分割検出と行数表が指標指定に依存しないため）。
    let levels = derive::level_rows(&points);
    let revision_rows = derive::revision_rows(&points);
    let dispersions = derive::dispersion_rows(&points);
    let revision_ratios = derive::revision_ratio_rows(&revisions);

    let derived_dir = Path::new(&cfg.derived_dir);
    std::fs::create_dir_all(derived_dir)
        .with_context(|| format!("create {}", derived_dir.display()))?;

    let mut totals: Vec<(&'static str, usize)> = Vec::new();
    for name in &requested {
        let dir = derived_dir.join(name);
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let mut total = 0_usize;
        for (index, ticker) in tickers.iter().enumerate() {
            let path = dir.join(format!("{ticker}.jsonl"));
            let rows = match *name {
                derive::INDICATOR_LEVEL => derive::write_jsonl(
                    &path,
                    levels.iter().filter(|row| row.ticker == ticker.as_str()),
                )?,
                derive::INDICATOR_REVISION => derive::write_jsonl(
                    &path,
                    revision_rows
                        .iter()
                        .filter(|row| row.ticker == ticker.as_str()),
                )?,
                derive::INDICATOR_DISPERSION => derive::write_jsonl(
                    &path,
                    dispersions
                        .iter()
                        .filter(|row| row.ticker == ticker.as_str()),
                )?,
                derive::INDICATOR_REVISION_RATIO => derive::write_jsonl(
                    &path,
                    revision_ratios
                        .iter()
                        .filter(|row| row.ticker == ticker.as_str()),
                )?,
                other => anyhow::bail!("未知の指標: {other}"),
            };
            total += rows;
            if (index + 1) % 10 == 0 {
                eprintln!("{name}: {}/{} 銘柄", index + 1, tickers.len());
            }
        }
        eprintln!("{name}: {} ファイル / {total} 行", tickers.len());
        totals.push((name, total));
    }

    let splits = derive::split_candidates(&levels);
    let readme = derive::render_readme(
        &requested,
        &tickers,
        &levels,
        &revision_rows,
        &dispersions,
        &revision_ratios,
        &splits,
    );
    let readme_path = derived_dir.join("README.md");
    std::fs::write(&readme_path, readme)
        .with_context(|| format!("write {}", readme_path.display()))?;

    eprintln!("derive: 分割らしき段差 {} グループ", splits.len());
    eprintln!(
        "derive: 完了（{} 指標 × {} 銘柄 = {} ファイル）",
        requested.len(),
        tickers.len(),
        requested.len() * tickers.len()
    );
    for (name, rows) in totals {
        eprintln!("  {name}: {rows} 行");
    }
    eprintln!("  README: {}", readme_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cfg(name: &str) -> ExpectationsCfg {
        ExpectationsCfg {
            db_path: std::env::temp_dir()
                .join("article-collector-tests")
                .join(name)
                .to_string_lossy()
                .into_owned(),
            ..ExpectationsCfg::default()
        }
    }

    #[test]
    fn init_then_status_reads_zero() -> Result<()> {
        let cfg = temp_cfg("mod-init.sqlite");
        let _ = std::fs::remove_file(&cfg.db_path);
        let path = run_init(&cfg)?;
        assert_eq!(path, PathBuf::from(&cfg.db_path));
        assert_eq!(run_status(&cfg)?.raw_snapshot, 0);
        let _ = std::fs::remove_file(&cfg.db_path);
        Ok(())
    }

    /// `status` は init 前でも 0 件を返し、DB ファイルを作らない。
    #[test]
    fn status_is_read_only_before_init() -> Result<()> {
        let cfg = temp_cfg("status-missing.sqlite");
        let _ = std::fs::remove_file(&cfg.db_path);
        assert_eq!(run_status(&cfg)?.split_factor, 0);
        assert!(!std::path::Path::new(&cfg.db_path).exists());
        Ok(())
    }

    /// DB が無ければ、ファイルを作らずにエラーにする。
    #[test]
    fn derive_requires_existing_db() {
        let cfg = temp_cfg("derive-missing.sqlite");
        let _ = std::fs::remove_file(&cfg.db_path);
        let error = run_derive(&cfg, "2-1").expect_err("DB が無い");
        assert!(error.to_string().contains("DB が無い"));
    }

    /// 4 指標を書き出し、2 回目がバイト一致すること（V7）。
    #[test]
    fn derive_writes_four_indicators_and_is_idempotent() -> Result<()> {
        use crate::expectations::model::{EstimatePoint, Metric, RawSnapshot, RevisionCount};

        let dir = std::env::temp_dir().join("article-collector-tests/derive-e2e");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let cfg = ExpectationsCfg {
            db_path: dir.join("expectations.db").to_string_lossy().into_owned(),
            derived_dir: dir.join("derived").to_string_lossy().into_owned(),
            us_tickers: vec!["aapl".to_owned()],
            ..ExpectationsCfg::default()
        };

        {
            let mut conn = db::open(Path::new(&cfg.db_path))?;
            db::init_schema(&conn)?;
            let raw = RawSnapshot {
                id: None,
                source: "wayback_qae".to_owned(),
                ticker: "aapl".to_owned(),
                source_url: "http://example.invalid/aapl".to_owned(),
                as_of: "2007-01-03".to_owned(),
                retrieved_at: "2026-11-09 10:00:00".to_owned(),
                http_status: 200,
                content_hash: "derive-e2e".to_owned(),
                wayback_digest: Some("DIGEST".to_owned()),
                wayback_timestamp: Some("20070103000000".to_owned()),
                body_path: None,
                parser_version: Some("qae-1".to_owned()),
                parse_status: "ok".to_owned(),
            };
            let point = |metric: Metric, lag_days: i64, value: f64| EstimatePoint {
                id: None,
                raw_id: 0,
                source: "wayback_qae".to_owned(),
                ticker: "aapl".to_owned(),
                as_of: "2007-01-03".to_owned(),
                fiscal_period: "2006-12-31".to_owned(),
                period_type: "FY".to_owned(),
                fiscal_period_estimated: false,
                metric,
                lag_days,
                value: Some(value),
                unit: if metric == Metric::EpsN {
                    "count".to_owned()
                } else {
                    "per_share".to_owned()
                },
                currency: Some("USD".to_owned()),
                num_estimates: None,
            };
            let mut points = vec![
                point(Metric::EpsMean, 0, 5.0),
                point(Metric::EpsMean, 30, 5.5),
                point(Metric::EpsHigh, 0, 6.0),
                point(Metric::EpsLow, 0, 4.0),
                point(Metric::EpsN, 0, 4.0),
            ];
            let mut revisions = vec![RevisionCount {
                id: None,
                raw_id: 0,
                source: "wayback_qae".to_owned(),
                ticker: "aapl".to_owned(),
                as_of: "2007-01-03".to_owned(),
                fiscal_period: "2006-12-31".to_owned(),
                period_type: "FY".to_owned(),
                fiscal_period_estimated: false,
                window_days: 30,
                up_count: Some(4),
                down_count: Some(1),
            }];
            db::insert_page(&mut conn, &raw, &mut points, &mut revisions)?;
        }

        let indicators = ["2-1", "2-2", "2-3", "2-4"];
        let path_for = |indicator: &str| dir.join("derived").join(indicator).join("aapl.jsonl");
        let readme_path = dir.join("derived").join("README.md");

        run_derive(&cfg, "all")?;
        let first: Vec<Vec<u8>> = indicators
            .iter()
            .map(|indicator| std::fs::read(path_for(indicator)).expect("read derived"))
            .collect();
        let readme_first = std::fs::read(&readme_path)?;
        for (index, indicator) in indicators.iter().enumerate() {
            assert!(!first[index].is_empty(), "{indicator} に 1 行も無い");
        }

        run_derive(&cfg, "all")?;
        for (index, indicator) in indicators.iter().enumerate() {
            assert_eq!(
                first[index],
                std::fs::read(path_for(indicator))?,
                "{indicator} が 2 回目で変わった"
            );
        }
        assert_eq!(
            readme_first,
            std::fs::read(&readme_path)?,
            "README が変わった"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// `--market` はカンマ区切り。順序は指定順、重複は落とす。
    #[test]
    fn parses_snapshot_markets() -> Result<()> {
        assert_eq!(parse_snapshot_markets("us")?, vec![Market::Us]);
        assert_eq!(parse_snapshot_markets("jp")?, vec![Market::Jp]);
        assert_eq!(
            parse_snapshot_markets("us,jp")?,
            vec![Market::Us, Market::Jp]
        );
        assert_eq!(
            parse_snapshot_markets(" jp , us ,jp")?,
            vec![Market::Jp, Market::Us]
        );
        assert!(parse_snapshot_markets("uk").is_err());
        assert!(parse_snapshot_markets(" , ").is_err());
        Ok(())
    }

    /// 東証の銘柄は `quote/tyo` の URL と JPY のパーサになる。
    #[test]
    fn jp_market_targets_tyo_and_uses_jpy_parser() {
        let target = Market::Jp.target("7203");
        assert_eq!(target.ticker(), "7203");
        assert_eq!(
            target.parser_version(live::Source::StockAnalysis),
            "stockanalysis-jp-1"
        );
        assert!(target.parse(live::Source::Zacks, "", "2026-11-09").is_err());
        assert_eq!(Market::Jp.sources(), &[live::Source::StockAnalysis][..]);
        assert_eq!(Market::Us.sources().len(), live::ALL_SOURCES.len());
    }

    #[test]
    fn snapshot_rejects_unknown_market() {
        let cfg = temp_cfg("snapshot-unknown.sqlite");
        assert!(run_snapshot(&cfg, "uk").is_err());
    }

    /// 同じ指紋のライブ raw は 2 回処理してもファイルが増えない（Slice 2）。
    #[test]
    fn live_raw_is_content_addressed() -> Result<()> {
        let dir = std::env::temp_dir().join("article-collector-tests/live-content-addressed");
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = ExpectationsCfg {
            db_path: dir.join("expectations.db").to_string_lossy().into_owned(),
            raw_dir: dir.join("raw").to_string_lossy().into_owned(),
            ..ExpectationsCfg::default()
        };
        let mut conn = db::open(Path::new(&cfg.db_path))?;
        db::init_schema(&conn)?;
        let fetched = live::Fetched {
            source: live::Source::NasdaqEarningsForecast,
            url: "https://api.nasdaq.com/api/analyst/AAPL/earnings-forecast".to_owned(),
            body: include_str!("fixtures/live_nasdaq_ef_aapl.json").to_owned(),
            http_status: 200,
        };
        let first = process_fetched(
            &mut conn,
            Market::Us,
            "aapl",
            live::Source::NasdaqEarningsForecast,
            fetched.clone(),
            "2026-11-09",
            Path::new(&cfg.raw_dir),
        )?;
        assert!(first.inserted);
        let second = process_fetched(
            &mut conn,
            Market::Us,
            "aapl",
            live::Source::NasdaqEarningsForecast,
            fetched,
            "2026-11-09",
            Path::new(&cfg.raw_dir),
        )?;
        assert!(!second.inserted);
        assert_eq!(db::counts(&conn)?.raw_snapshot, 1);

        let files: Vec<_> =
            std::fs::read_dir(dir.join("raw/nasdaq_ef/2026/11"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(files.len(), 1, "gzip は 1 個だけ");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// 日本市場は P2 の対象外。ネットワークに出る前に弾く。
    #[test]
    fn backfill_rejects_jp_market() {
        let cfg = temp_cfg("jp.sqlite");
        assert!(run_backfill(&cfg, Some("7203"), "jp", "2003", "2016", false).is_err());
    }

    #[test]
    fn resolves_ticker_list() -> Result<()> {
        let cfg = temp_cfg("tickers.sqlite");
        assert_eq!(
            resolve_tickers(&cfg, Some("AAPL, msft,, "), "us")?,
            vec!["aapl".to_owned(), "msft".to_owned()]
        );
        assert_eq!(resolve_tickers(&cfg, None, "us")?.len(), 30);
        Ok(())
    }

    #[test]
    fn timestamp_to_date() -> Result<()> {
        assert_eq!(timestamp_date("20070103000000")?, "2007-01-03");
        assert!(timestamp_date("abc").is_err());
        Ok(())
    }

    #[test]
    fn sha256_is_stable() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
