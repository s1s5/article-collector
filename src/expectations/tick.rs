//! 日次ティック（差分実行・欠測台帳・再開）。
//!
//! 1 時間ごとに呼ばれる想定。**今日の未完了ユニットだけ**を取得し、
//! 同じ日に何度走っても通信・ディスク・DB が増えないようにする。
//!
//! 過去日を現在値で埋めることはしない。取得できなかった日は
//! `snapshot_day.status = 'missed'` として順番に残す（プラン D1）。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use serde::Serialize;

use crate::config::ExpectationsCfg;
use crate::expectations::db::{self, DayStatus, SnapshotDay, SnapshotUnit};
use crate::expectations::{self, Market, live, parse_snapshot_markets, process_fetched};

/// 2 回目以降の失敗を再試行するまでの間隔（プラン D4）。
const RETRY_BACKOFF_HOURS: i64 = 3;

/// `tick` の CLI オプション。
#[derive(Debug, Clone)]
pub struct TickOptions {
    pub market: String,
    pub derive: bool,
    pub max_attempts: Option<u32>,
    pub dry_run: bool,
    pub report: bool,
    pub json: bool,
}

impl Default for TickOptions {
    fn default() -> Self {
        Self {
            market: "us,jp".to_owned(),
            derive: false,
            max_attempts: None,
            dry_run: false,
            report: false,
            json: false,
        }
    }
}

/// 1 市場ぶんの結果。
#[derive(Debug, Clone, Serialize)]
pub struct MarketTickReport {
    pub market: String,
    pub status: String,
    pub units_total: usize,
    pub units_ok: usize,
    pub units_run: usize,
    pub units_failed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `tick` 全体の結果。`last_tick.json` にもこの形で書く。
#[derive(Debug, Clone, Serialize)]
pub struct TickReport {
    pub date: String,
    pub status: String,
    pub markets: Vec<MarketTickReport>,
    pub new_raw: usize,
    pub new_points: usize,
    pub failures: Vec<String>,
    pub missed_days: Vec<String>,
    pub derive_ran: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

impl TickReport {
    fn new(date: &str) -> Self {
        Self {
            date: date.to_owned(),
            status: "ok".to_owned(),
            markets: Vec::new(),
            new_raw: 0,
            new_points: 0,
            failures: Vec::new(),
            missed_days: Vec::new(),
            derive_ran: false,
            note: None,
            finished_at: None,
        }
    }
}

/// ティックを 1 回実行する。
pub fn run_tick(cfg: &ExpectationsCfg, opts: &TickOptions) -> Result<TickReport> {
    let now = Local::now();
    let today = now.date_naive();
    let naive = now.naive_local();

    if opts.report || opts.dry_run {
        return run_readonly(cfg, opts, today);
    }

    let runtime = tokio::runtime::Runtime::new().context("create tokio runtime")?;
    let mut fetcher = live::Fetcher::new(
        Path::new(&cfg.raw_dir),
        StdDuration::from_millis(cfg.live_interval_min_ms),
        StdDuration::from_millis(cfg.live_interval_max_ms),
        StdDuration::from_secs(cfg.http_timeout_sec),
        cfg.zacks_retry,
        live::BrowserConfig::from_cfg(cfg),
    )?;

    let result = run_tick_at(cfg, opts, today, naive, |market, ticker, source| {
        runtime.block_on(async {
            match market {
                Market::Us => fetcher.fetch(source, ticker).await,
                Market::Jp => fetcher.fetch_tyo(source, ticker).await,
            }
        })
    });
    // D3: tick 終了時にブラウザセッションを必ず停止する（Err で抜けた経路でも通す）。
    runtime.block_on(fetcher.shutdown());
    result
}

/// テスト用に日付・時刻・取得関数を差し替えた本体。
fn run_tick_at<F>(
    cfg: &ExpectationsCfg,
    opts: &TickOptions,
    today: NaiveDate,
    now: NaiveDateTime,
    mut fetch: F,
) -> Result<TickReport>
where
    F: FnMut(Market, &str, live::Source) -> Result<live::Fetched>,
{
    let markets = parse_snapshot_markets(&opts.market)?;
    let today_s = format_date(today);
    let now_s = format_datetime(now);
    let max_attempts = opts.max_attempts.unwrap_or(cfg.tick_max_attempts).max(1);
    let started = Instant::now();

    let mut report = TickReport::new(&today_s);

    if !not_before_reached(now.time(), cfg.tick_not_before.as_deref())? {
        report.status = "skipped".to_owned();
        report.note = Some(format!(
            "tick_not_before={} のため実行しない",
            cfg.tick_not_before.as_deref().unwrap_or("-")
        ));
        report.finished_at = Some(now_s);
        write_last_tick(cfg, &report)?;
        print_report(&report, opts.json);
        return Ok(report);
    }

    let mut conn = db::open(Path::new(&cfg.db_path))?;
    db::init_schema(&conn)?;
    let _lock = TickLock::acquire(&tick_lock_path(cfg))?;

    // 前日以前に途中で落ちたティックを `missed` に落とす。
    // `last_seen_date` の更新は全市場を処理した後に行う（途中終了で穴を開けないため）。
    db::mark_stale_pending_as_missed(&conn, &today_s)?;

    // 保持期限切れのライブ raw を片付ける（wayback は対象外）。
    if let Err(error) = live::cleanup_live_raw(
        Path::new(&cfg.raw_dir),
        SystemTime::now(),
        cfg.raw_retention_days,
    ) {
        eprintln!("raw の保持期限処理に失敗（続行）: {error:#}");
    }

    report.missed_days = record_gaps(&conn, today, &markets)?;

    let mut did_work = false;
    for market in &markets {
        let tickers = market.tickers(cfg);
        if tickers.is_empty() {
            report.markets.push(MarketTickReport {
                market: market.name().to_owned(),
                status: "skipped".to_owned(),
                units_total: 0,
                units_ok: 0,
                units_run: 0,
                units_failed: 0,
                note: Some("対象ティッカーが空".to_owned()),
            });
            continue;
        }

        let total = tickers.len() * market.sources().len();
        if db::day_status(&conn, &today_s, market.name())?.as_deref()
            == Some(DayStatus::Ok.as_str())
        {
            report.markets.push(MarketTickReport {
                market: market.name().to_owned(),
                status: "ok".to_owned(),
                units_total: total,
                units_ok: total,
                units_run: 0,
                units_failed: 0,
                note: Some("実行済み".to_owned()),
            });
            continue;
        }

        let mut day = SnapshotDay::new(&today_s, market.name(), DayStatus::Pending);
        day.started_at = Some(now_s.clone());
        db::upsert_day(&conn, &day)?;

        let existing: BTreeMap<(String, String), SnapshotUnit> =
            db::select_units(&conn, &today_s, market.name())?
                .into_iter()
                .map(|unit| ((unit.ticker.clone(), unit.source.clone()), unit))
                .collect();

        let mut pending: Vec<(String, live::Source)> = Vec::new();
        for ticker in &tickers {
            for &source in market.sources() {
                let key = (ticker.clone(), source.as_str().to_owned());
                match existing.get(&key) {
                    Some(unit) if unit.status == "ok" => {}
                    Some(unit) if !is_ready(unit, now, max_attempts) => {}
                    _ => pending.push((ticker.clone(), source)),
                }
            }
        }

        let mut ran = 0_usize;
        let shuffled = shuffle(&mut pending, &mut rand::rng());
        let browser_sources: BTreeSet<live::Source> = live::BrowserConfig::from_cfg(cfg).sources;
        let selected = select_units(shuffled, &browser_sources, cfg.browser_batch_units);
        let browser_selected = selected
            .iter()
            .filter(|(_, source)| browser_sources.contains(source))
            .count();
        let deferred = pending.len().saturating_sub(selected.len());
        // S4.3: ブラウザ取得時間と待機が追える 1 行。
        eprintln!(
            "tick {}: pending {} / selected {} (browser {} / batch_cap {}) / deferred {}",
            market.name(),
            pending.len(),
            selected.len(),
            browser_selected,
            cfg.browser_batch_units,
            deferred,
        );
        for (ticker, source) in selected {
            let fetch_started = Instant::now();
            let result = fetch(*market, &ticker, source);
            let fetch_elapsed = fetch_started.elapsed();
            eprintln!(
                "tick {} {} {}: fetch {:.1} s",
                market.name(),
                ticker,
                source.as_str(),
                fetch_elapsed.as_secs_f64()
            );
            let (status, http, error) = match result {
                Ok(fetched) => {
                    let http = i64::from(fetched.http_status);
                    let outcome = process_fetched(
                        &mut conn,
                        *market,
                        &ticker,
                        source,
                        fetched,
                        &today_s,
                        Path::new(&cfg.raw_dir),
                    )?;
                    if outcome.inserted {
                        report.new_raw += 1;
                    }
                    report.new_points += outcome.new_points;
                    let status = match outcome.parse_status {
                        "ok" => "ok",
                        "partial" => "partial",
                        _ => "failed",
                    };
                    let error = (status == "failed")
                        .then(|| format!("parse_status={}", outcome.parse_status));
                    (status, Some(http), error)
                }
                Err(error) => ("failed", None, Some(format!("{error:#}"))),
            };

            let previous_attempts = existing
                .get(&(ticker.clone(), source.as_str().to_owned()))
                .map(|unit| unit.attempts)
                .unwrap_or(0);
            let mut unit =
                SnapshotUnit::new(&today_s, market.name(), &ticker, source.as_str(), &now_s);
            unit.status = status.to_owned();
            unit.attempts = previous_attempts + 1;
            unit.last_http = http;
            unit.last_error = error.clone();
            if status == "ok" {
                unit.first_ok_at = Some(now_s.clone());
            }
            db::upsert_unit(&conn, &unit)?;
            ran += 1;
            did_work = true;

            if let Some(message) = error {
                report.failures.push(format!(
                    "{} {} {}: {message}",
                    market.name(),
                    ticker,
                    source.as_str()
                ));
            }
        }

        let units = db::select_units(&conn, &today_s, market.name())?;
        let ok_count = units.iter().filter(|unit| unit.status == "ok").count();
        let failed_count = units.len().saturating_sub(ok_count);
        let status = if units.len() == total && ok_count == total {
            DayStatus::Ok
        } else {
            DayStatus::Partial
        };
        day.status = status.as_str().to_owned();
        day.finished_at = Some(current_timestamp());
        db::upsert_day(&conn, &day)?;

        if status == DayStatus::Partial {
            report.status = "partial".to_owned();
        }
        report.markets.push(MarketTickReport {
            market: market.name().to_owned(),
            status: status.as_str().to_owned(),
            units_total: total,
            units_ok: ok_count,
            units_run: ran,
            units_failed: failed_count,
            note: None,
        });
    }

    if opts.derive && did_work {
        match expectations::run_derive(cfg, "all") {
            Ok(()) => report.derive_ran = true,
            Err(error) => {
                report.failures.push(format!("derive: {error:#}"));
                report.status = "partial".to_owned();
            }
        }
    }

    // ここまで来たら「今日」は処理済み（ok / partial）。次回の欠測判定の起点を進める。
    // 途中で落ちた場合はここに到達しないので、翌日以降に missed として拾える。
    db::set_last_seen_date(&conn, &today_s)?;

    report.finished_at = Some(current_timestamp());
    if !report.failures.is_empty() && report.status == "ok" {
        report.status = "partial".to_owned();
    }
    write_last_tick(cfg, &report)?;
    print_report(&report, opts.json);
    eprintln!(
        "tick: {} ms, {} ユニット実行 / 新規 raw {} / 新規 point {}",
        started.elapsed().as_millis(),
        report
            .markets
            .iter()
            .map(|market| market.units_run)
            .sum::<usize>(),
        report.new_raw,
        report.new_points
    );
    Ok(report)
}

/// 未完了ユニットを Fisher–Yates でシャッフルする（D5）。
///
/// `pending` を消費してシャッフル済みの Vec を返す。同じ入力でも毎回順が変わる。
pub fn shuffle<'a, T>(items: &'a mut [T], rng: &mut impl rand::Rng) -> &'a mut [T] {
    for i in (1..items.len()).rev() {
        let j = rng.random_range(0..=i);
        items.swap(i, j);
    }
    items
}

/// シャッフル済みの `pending` から、今回実行する分を選ぶ。
///
/// browser 対象ユニットは先頭から `browser_batch_units` 件まで（0 は無制限）。
/// 非 browser ユニットは上限を掛けない（従来どおり全部実行）。
/// 返す順序は「シャッフル順のまま」。
fn select_units(
    pending: &[(String, live::Source)],
    browser_sources: &BTreeSet<live::Source>,
    browser_batch_units: usize,
) -> Vec<(String, live::Source)> {
    let mut selected = Vec::with_capacity(pending.len());
    let mut browser_taken = 0_usize;
    for (ticker, source) in pending {
        let is_browser = browser_sources.contains(source);
        if is_browser {
            if browser_batch_units > 0 && browser_taken >= browser_batch_units {
                continue;
            }
            browser_taken += 1;
        }
        selected.push((ticker.clone(), *source));
    }
    selected
}

/// `--report` / `--dry-run`。**DB を書き換えない。**
fn run_readonly(cfg: &ExpectationsCfg, opts: &TickOptions, today: NaiveDate) -> Result<TickReport> {
    let markets = parse_snapshot_markets(&opts.market)?;
    let today_s = format_date(today);
    let mut report = TickReport::new(&today_s);
    report.note = Some(if opts.report {
        "report（読み取りのみ）".to_owned()
    } else {
        "dry-run（通信しない）".to_owned()
    });

    let db_path = Path::new(&cfg.db_path);
    if !db_path.exists() {
        for market in &markets {
            let total = market.tickers(cfg).len() * market.sources().len();
            report.markets.push(MarketTickReport {
                market: market.name().to_owned(),
                status: "uninitialized".to_owned(),
                units_total: total,
                units_ok: 0,
                units_run: 0,
                units_failed: total,
                note: Some("DB が無い".to_owned()),
            });
        }
        report.status = "uninitialized".to_owned();
        print_report(&report, opts.json);
        return Ok(report);
    }

    let conn = db::open(db_path)?;
    // 既存 DB に v4 の台帳が無い場合は、読むだけで作らない。
    let initialized = db::schema_version(&conn)? >= db::SCHEMA_VERSION;
    for market in &markets {
        let total = market.tickers(cfg).len() * market.sources().len();
        if !initialized {
            report.markets.push(MarketTickReport {
                market: market.name().to_owned(),
                status: "uninitialized".to_owned(),
                units_total: total,
                units_ok: 0,
                units_run: 0,
                units_failed: total,
                note: Some("v4 未初期化".to_owned()),
            });
            continue;
        }
        let day = db::select_day(&conn, &today_s, market.name())?.map(|day| day.status);
        let units = db::select_units(&conn, &today_s, market.name())?;
        let ok_count = units.iter().filter(|unit| unit.status == "ok").count();
        let pending = total.saturating_sub(ok_count);
        report.markets.push(MarketTickReport {
            market: market.name().to_owned(),
            status: day.unwrap_or_else(|| "pending".to_owned()),
            units_total: total,
            units_ok: ok_count,
            units_run: 0,
            units_failed: pending,
            note: None,
        });
    }

    if report
        .markets
        .iter()
        .any(|market| market.status == DayStatus::Partial.as_str())
    {
        report.status = "partial".to_owned();
    } else if report
        .markets
        .iter()
        .any(|market| market.status == "uninitialized")
    {
        report.status = "uninitialized".to_owned();
    }

    if !opts.json {
        println!("{} のティック計画", report.date);
        for market in &report.markets {
            println!(
                "  {}: status={} / ok {}/{} / 未処理 {}",
                market.market,
                market.status,
                market.units_ok,
                market.units_total,
                market.units_failed
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| anyhow::anyhow!(error))?
        );
    }
    Ok(report)
}

/// 前回 `last_seen_date` から今日-1 までの平日を `missed` として残す。
fn record_gaps(
    conn: &rusqlite::Connection,
    today: NaiveDate,
    markets: &[Market],
) -> Result<Vec<String>> {
    let Some(last) = db::last_seen_date(conn)? else {
        return Ok(Vec::new());
    };
    let last = NaiveDate::parse_from_str(&last, "%Y-%m-%d")
        .with_context(|| format!("last_seen_date が不正: {last}"))?;
    if last >= today {
        return Ok(Vec::new());
    }

    let mut missed = BTreeSet::new();
    let mut date = last + ChronoDuration::days(1);
    while date < today {
        if is_weekday(date) {
            let text = format_date(date);
            for market in markets {
                db::mark_missed(conn, &text, market.name())?;
            }
            missed.insert(text);
        }
        date += ChronoDuration::days(1);
    }
    Ok(missed.into_iter().collect())
}

fn is_weekday(date: NaiveDate) -> bool {
    date.weekday().num_days_from_monday() < 5
}

/// その日の未完了ユニットを実行してよいか。
fn is_ready(unit: &SnapshotUnit, now: NaiveDateTime, max_attempts: u32) -> bool {
    if unit.status == "ok" {
        return false;
    }
    if unit.attempts >= i64::from(max_attempts) {
        return false;
    }
    // 2 回目以降の失敗は 3 時間空ける。ただし上限に達したら永久に止める。
    if unit.attempts >= 2
        && let Ok(last) = NaiveDateTime::parse_from_str(&unit.last_try_at, "%Y-%m-%d %H:%M:%S")
    {
        return now >= last + ChronoDuration::hours(RETRY_BACKOFF_HOURS);
    }
    true
}

fn not_before_reached(now: NaiveTime, spec: Option<&str>) -> Result<bool> {
    let Some(spec) = spec.map(str::trim).filter(|spec| !spec.is_empty()) else {
        return Ok(true);
    };
    let not_before = NaiveTime::parse_from_str(spec, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(spec, "%H:%M:%S"))
        .with_context(|| format!("tick_not_before が不正（HH:MM）: {spec}"))?;
    Ok(now >= not_before)
}

fn format_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn format_datetime(datetime: NaiveDateTime) -> String {
    datetime.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn current_timestamp() -> String {
    format_datetime(Local::now().naive_local())
}

fn tick_dir(cfg: &ExpectationsCfg) -> PathBuf {
    Path::new(&cfg.db_path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn tick_lock_path(cfg: &ExpectationsCfg) -> PathBuf {
    tick_dir(cfg).join(".tick.lock")
}

fn write_last_tick(cfg: &ExpectationsCfg, report: &TickReport) -> Result<()> {
    let dir = tick_dir(cfg);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("last_tick.json");
    let text = serde_json::to_string_pretty(report).context("serialize last_tick")?;
    let temp = dir.join(format!(".last_tick.{}.tmp", std::process::id()));
    fs::write(&temp, text).with_context(|| format!("write {}", temp.display()))?;
    fs::rename(&temp, &path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

fn print_report(report: &TickReport, json: bool) {
    if json {
        if let Ok(text) = serde_json::to_string_pretty(report) {
            println!("{text}");
        }
        return;
    }
    println!(
        "tick {}: status={} / 新規 raw {} / 新規 point {}",
        report.date, report.status, report.new_raw, report.new_points
    );
    for market in &report.markets {
        println!(
            "  {}: {} / ok {}/{} / 実行 {} / 失敗 {}",
            market.market,
            market.status,
            market.units_ok,
            market.units_total,
            market.units_run,
            market.units_failed
        );
    }
    if !report.missed_days.is_empty() {
        println!("  欠測として記録: {}", report.missed_days.join(", "));
    }
    if !report.failures.is_empty() {
        println!("  失敗 {} 件:", report.failures.len());
        for failure in &report.failures {
            println!("    {failure}");
        }
    }
}

/// 実行中の多重起動を防ぐ `flock`。
///
/// スクリプト側が同じロックを保持して起動する場合は
/// `ARTICLE_COLLECTOR_TICK_LOCK_HELD=1` で二重取得を避ける。
struct TickLock {
    file: Option<fs::File>,
}

impl TickLock {
    fn acquire(path: &Path) -> Result<Self> {
        if std::env::var_os("ARTICLE_COLLECTOR_TICK_LOCK_HELD").is_some() {
            return Ok(Self { file: None });
        }
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            anyhow::bail!(
                "tick のロックを取得できない（別の tick が実行中）: {}",
                path.display()
            );
        }
        Ok(Self { file: Some(file) })
    }
}

impl Drop for TickLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    use crate::expectations::db;

    const ZACKS_AAPL: &str = include_str!("fixtures/live_zacks_aapl.html");
    const NASDAQ_EF_AAPL: &str = include_str!("fixtures/live_nasdaq_ef_aapl.json");
    const NASDAQ_EM_AAPL: &str = include_str!("fixtures/live_nasdaq_em_aapl.json");
    const STOCKANALYSIS_AAPL: &str = include_str!("fixtures/live_stockanalysis_aapl.html");

    fn temp_cfg(name: &str) -> ExpectationsCfg {
        let dir = std::env::temp_dir()
            .join("article-collector-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        ExpectationsCfg {
            db_path: dir.join("expectations.db").to_string_lossy().into_owned(),
            raw_dir: dir.join("raw").to_string_lossy().into_owned(),
            derived_dir: dir.join("derived").to_string_lossy().into_owned(),
            us_tickers: vec!["aapl".to_owned()],
            jp_tickers: Vec::new(),
            fetch_interval_ms: 0,
            ..ExpectationsCfg::default()
        }
    }

    fn fixture(source: live::Source) -> &'static str {
        match source {
            live::Source::Zacks => ZACKS_AAPL,
            live::Source::NasdaqEarningsForecast => NASDAQ_EF_AAPL,
            live::Source::NasdaqEstimateMomentum => NASDAQ_EM_AAPL,
            live::Source::StockAnalysis => STOCKANALYSIS_AAPL,
        }
    }

    fn fetched(source: live::Source, http_status: u16) -> live::Fetched {
        live::Fetched {
            source,
            url: format!("https://example.invalid/{}", source.as_str()),
            body: if http_status == 200 {
                fixture(source).to_owned()
            } else {
                "error".to_owned()
            },
            http_status,
        }
    }

    fn us_options() -> TickOptions {
        TickOptions {
            market: "us".to_owned(),
            ..TickOptions::default()
        }
    }

    fn files_under(dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() { files_under(&path) } else { 1 }
            })
            .sum()
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn at(date: NaiveDate, hour: u32) -> NaiveDateTime {
        date.and_hms_opt(hour, 0, 0).expect("valid time")
    }

    /// 受け入れ基準 1: 同じ日の 2 回目は HTTP 0・新規ファイル 0・DB 行数不変・1 秒未満。
    #[test]
    fn second_tick_on_the_same_day_does_nothing() -> Result<()> {
        let cfg = temp_cfg("tick-second");
        let today = date(2026, 11, 10);
        let options = us_options();
        let first_calls = Cell::new(0_usize);
        let first = run_tick_at(&cfg, &options, today, at(today, 9), |_, _, source| {
            first_calls.set(first_calls.get() + 1);
            Ok(fetched(source, 200))
        })?;
        assert_eq!(first_calls.get(), 4);
        assert_eq!(first.status, "ok");
        assert_eq!(first.markets[0].units_ok, 4);

        let conn = db::open(Path::new(&cfg.db_path))?;
        let counts_before = db::counts(&conn)?;
        drop(conn);
        let files_before = files_under(Path::new(&cfg.raw_dir));
        assert_eq!(files_before, 4, "ライブ 4 ソース = gzip 4 個");

        let second_calls = Cell::new(0_usize);
        let started = Instant::now();
        let second = run_tick_at(&cfg, &options, today, at(today, 10), |_, _, source| {
            second_calls.set(second_calls.get() + 1);
            Ok(fetched(source, 200))
        })?;
        let elapsed = started.elapsed();

        assert_eq!(second_calls.get(), 0, "2 回目は HTTP 0");
        assert_eq!(second.markets[0].units_run, 0);
        assert_eq!(second.status, "ok");
        assert_eq!(
            files_under(Path::new(&cfg.raw_dir)),
            files_before,
            "新規ファイル 0"
        );
        let conn = db::open(Path::new(&cfg.db_path))?;
        assert_eq!(db::counts(&conn)?, counts_before, "DB 行数不変");
        drop(conn);
        assert!(
            elapsed < StdDuration::from_secs(1),
            "2 回目は 1 秒未満: {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }

    /// 受け入れ基準 2: 失敗した 3 ユニットだけが次のティックで再取得される。
    #[test]
    fn failed_units_resume_without_refetching_ok_units() -> Result<()> {
        let cfg = temp_cfg("tick-resume");
        let today = date(2026, 11, 10);
        let options = us_options();
        run_tick_at(&cfg, &options, today, at(today, 9), |_, _, source| {
            let status = if source == live::Source::StockAnalysis {
                200
            } else {
                500
            };
            Ok(fetched(source, status))
        })?;

        let conn = db::open(Path::new(&cfg.db_path))?;
        assert_eq!(
            db::day_status(&conn, "2026-11-10", "us")?.as_deref(),
            Some("partial")
        );
        let failed: Vec<_> = db::select_units(&conn, "2026-11-10", "us")?
            .into_iter()
            .filter(|unit| unit.status != "ok")
            .collect();
        assert_eq!(failed.len(), 3);
        drop(conn);

        let calls = Cell::new(0_usize);
        let mut seen = Vec::new();
        let second = run_tick_at(&cfg, &options, today, at(today, 10), |_, ticker, source| {
            calls.set(calls.get() + 1);
            seen.push((ticker.to_owned(), source.as_str().to_owned()));
            Ok(fetched(source, 200))
        })?;
        assert_eq!(calls.get(), 3, "失敗した 3 件だけ");
        assert!(
            seen.iter()
                .all(|(_, source)| source != live::Source::StockAnalysis.as_str())
        );
        assert_eq!(second.status, "ok");
        assert_eq!(second.markets[0].units_ok, 4);

        let conn = db::open(Path::new(&cfg.db_path))?;
        assert_eq!(
            db::day_status(&conn, "2026-11-10", "us")?.as_deref(),
            Some("ok")
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }

    /// 受け入れ基準 3: 3 日空くと平日 2 日が missed、今日だけ実行、過去の as_of は無い。
    #[test]
    fn gaps_are_recorded_as_missed_without_backfilling_as_of() -> Result<()> {
        let cfg = temp_cfg("tick-gaps");
        {
            let conn = db::open(Path::new(&cfg.db_path))?;
            db::init_schema(&conn)?;
            db::set_last_seen_date(&conn, "2026-11-06")?;
        }

        let today = date(2026, 11, 11); // 水曜
        let report = run_tick_at(&cfg, &us_options(), today, at(today, 9), |_, _, source| {
            Ok(fetched(source, 500))
        })?;
        assert_eq!(report.missed_days, vec!["2026-11-09", "2026-11-10"]);

        let conn = db::open(Path::new(&cfg.db_path))?;
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT run_date, status FROM snapshot_day ORDER BY run_date")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(
            rows,
            vec![
                ("2026-11-09".to_owned(), "missed".to_owned()),
                ("2026-11-10".to_owned(), "missed".to_owned()),
                ("2026-11-11".to_owned(), "partial".to_owned()),
            ]
        );

        let as_ofs: Vec<String> = conn
            .prepare("SELECT DISTINCT as_of FROM raw_snapshot ORDER BY as_of")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(as_ofs, vec!["2026-11-11"], "過去の as_of を作らない");
        assert_eq!(db::last_seen_date(&conn)?.as_deref(), Some("2026-11-11"));
        drop(conn);
        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }

    /// 途中で落ちた前日が `pending` のまま残っていても、翌日のティックで
    /// `missed` に昇格する。`last_seen_date` は完走後にだけ進む。
    #[test]
    fn stale_pending_day_is_promoted_to_missed() -> Result<()> {
        let cfg = temp_cfg("tick-stale-pending");
        {
            let conn = db::open(Path::new(&cfg.db_path))?;
            db::init_schema(&conn)?;
            db::upsert_day(
                &conn,
                &db::SnapshotDay::new("2026-11-09", "us", db::DayStatus::Pending),
            )?;
            db::set_last_seen_date(&conn, "2026-11-09")?;
        }

        let today = date(2026, 11, 10);
        let report = run_tick_at(&cfg, &us_options(), today, at(today, 9), |_, _, source| {
            Ok(fetched(source, 200))
        })?;
        assert!(report.missed_days.is_empty(), "前日は last_seen の範囲外");

        let conn = db::open(Path::new(&cfg.db_path))?;
        assert_eq!(
            db::day_status(&conn, "2026-11-09", "us")?.as_deref(),
            Some("missed")
        );
        assert_eq!(
            db::day_status(&conn, "2026-11-10", "us")?.as_deref(),
            Some("ok")
        );
        assert_eq!(db::last_seen_date(&conn)?.as_deref(), Some("2026-11-10"));
        drop(conn);
        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }

    /// 受け入れ基準 6: Zacks が 403 でも全体は完走し、day は partial で残る。
    /// 3 回失敗したらその日は打ち切る（通知は未実装。プラン §5 Slice 5）。
    #[test]
    fn zacks_403_leaves_partial_and_stops_after_max_attempts() -> Result<()> {
        let cfg = temp_cfg("tick-partial");
        let today = date(2026, 11, 10);
        let options = TickOptions {
            max_attempts: Some(3),
            ..us_options()
        };
        let tick = |hour: u32| {
            let calls = Cell::new(0_usize);
            let report = run_tick_at(&cfg, &options, today, at(today, hour), |_, _, source| {
                calls.set(calls.get() + 1);
                let status = if source == live::Source::Zacks {
                    403
                } else {
                    200
                };
                Ok(fetched(source, status))
            })?;
            Ok::<_, anyhow::Error>((calls.get(), report))
        };

        let (calls1, first) = tick(9)?;
        assert_eq!(calls1, 4);
        assert_eq!(first.status, "partial");
        {
            let conn = db::open(Path::new(&cfg.db_path))?;
            assert_eq!(
                db::day_status(&conn, "2026-11-10", "us")?.as_deref(),
                Some("partial")
            );
            assert_eq!(
                db::select_units(&conn, "2026-11-10", "us")?
                    .into_iter()
                    .find(|unit| unit.source == "zacks")
                    .expect("zacks unit")
                    .attempts,
                1
            );
        }

        let (calls2, _) = tick(10)?;
        assert_eq!(calls2, 1, "1 回目の失敗は次ティックで再試行");
        let (calls3, _) = tick(14)?;
        assert_eq!(calls3, 1, "2 回目の失敗は 3 時間後に再試行");
        let (calls4, fourth) = tick(18)?;
        assert_eq!(calls4, 0, "3 回失敗したらその日は打ち切り");
        assert_eq!(fourth.status, "partial");

        let conn = db::open(Path::new(&cfg.db_path))?;
        let zacks = db::select_units(&conn, "2026-11-10", "us")?
            .into_iter()
            .find(|unit| unit.source == "zacks")
            .expect("zacks unit");
        assert_eq!(zacks.attempts, 3);
        assert_eq!(zacks.last_http, Some(403));
        drop(conn);
        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }

    #[test]
    fn not_before_gate_skips_without_network() -> Result<()> {
        let cfg = ExpectationsCfg {
            tick_not_before: Some("15:30".to_owned()),
            ..temp_cfg("tick-not-before")
        };
        let today = date(2026, 11, 10);
        let calls = Cell::new(0_usize);
        let report = run_tick_at(&cfg, &us_options(), today, at(today, 9), |_, _, source| {
            calls.set(calls.get() + 1);
            Ok(fetched(source, 200))
        })?;
        assert_eq!(report.status, "skipped");
        assert_eq!(calls.get(), 0);
        assert!(!Path::new(&cfg.db_path).exists(), "DB も作らない");
        assert!(not_before_reached(
            NaiveTime::from_hms_opt(16, 0, 0).expect("time"),
            Some("15:30")
        )?);
        assert!(!not_before_reached(
            NaiveTime::from_hms_opt(9, 0, 0).expect("time"),
            Some("15:30")
        )?);
        assert!(not_before_reached(
            NaiveTime::from_hms_opt(0, 0, 0).expect("time"),
            None
        )?);
        Ok(())
    }

    #[test]
    fn tick_lock_is_exclusive() -> Result<()> {
        let dir = std::env::temp_dir().join("article-collector-tests/tick-lock");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".tick.lock");
        let first = TickLock::acquire(&path)?;
        assert!(TickLock::acquire(&path).is_err(), "2 本目は失敗する");
        drop(first);
        assert!(TickLock::acquire(&path).is_ok(), "解放後は取得できる");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// S4: browser 対象 10 件・batch 3 で 3 件だけ選ばれる。集合は毎回同じではない。
    #[test]
    fn browser_batch_selects_at_most_cap_and_is_not_fixed() {
        let pending: Vec<(String, live::Source)> = (0..10)
            .map(|i| (format!("t{i}"), live::Source::Zacks))
            .collect();
        let browser_sources: BTreeSet<live::Source> = [live::Source::Zacks].into_iter().collect();
        let mut rng = rand::rng();

        let mut sets = BTreeSet::new();
        for _ in 0..50 {
            let mut order = pending.clone();
            let shuffled = shuffle(&mut order, &mut rng);
            let selected = select_units(shuffled, &browser_sources, 3);
            assert_eq!(selected.len(), 3, "batch 3 で 3 件だけ");
            let set: Vec<String> = selected.into_iter().map(|(ticker, _)| ticker).collect();
            sets.insert(set.join(","));
        }
        assert!(sets.len() > 1, "選ばれる集合が毎回同じ: {sets:?}");

        // 非 browser は上限を掛けない
        let mixed: Vec<(String, live::Source)> = (0..4)
            .map(|i| (format!("s{i}"), live::Source::StockAnalysis))
            .chain((0..10).map(|i| (format!("z{i}"), live::Source::Zacks)))
            .collect();
        let selected = select_units(&mixed, &browser_sources, 3);
        assert_eq!(selected.len(), 4 + 3);
        assert_eq!(
            selected
                .iter()
                .filter(|(_, source)| *source == live::Source::StockAnalysis)
                .count(),
            4
        );

        // 0 は無制限
        assert_eq!(select_units(&pending, &browser_sources, 0).len(), 10);
        // browser_sources が空なら全部（上限無関係）
        let none: BTreeSet<live::Source> = BTreeSet::new();
        assert_eq!(select_units(&pending, &none, 3).len(), 10);
    }

    /// pending 0 件なら fetch は 0 回（既存動作と同じ）。
    #[test]
    fn empty_pending_runs_nothing() -> Result<()> {
        let cfg = ExpectationsCfg {
            browser_sources: Vec::new(),
            ..temp_cfg("tick-empty-pending")
        };
        let today = date(2026, 11, 10);
        // 空の us_tickers は「対象ティッカーが空」でスキップされるので、
        // 既存テストで作る「実行済み」状態を使う。
        run_tick_at(&cfg, &us_options(), today, at(today, 9), |_, _, source| {
            Ok(fetched(source, 200))
        })?;
        let calls = Cell::new(0_usize);
        let report = run_tick_at(&cfg, &us_options(), today, at(today, 10), |_, _, source| {
            calls.set(calls.get() + 1);
            Ok(fetched(source, 200))
        })?;
        assert_eq!(calls.get(), 0);
        assert_eq!(report.markets[0].units_run, 0);
        assert_eq!(report.markets[0].status, "ok");
        let _ = std::fs::remove_dir_all(Path::new(&cfg.db_path).parent().expect("parent"));
        Ok(())
    }
}
