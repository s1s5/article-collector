//! RSS/Atom 収集レーン。
//!
//! 既存の `discover` / `collect` / `verify` / `expectations` とは独立した
//! 第 3 のレーン。`config.toml` は読まず、`feeds.toml` だけを見る。
//!
//! 出力は `data/feeds/`:
//!
//! ```text
//! data/feeds/
//! ├── state.json            既読キー・本文待ち・直近の実行
//! └── YYYY-MM-DD/
//!     ├── items.jsonl       1 行 1 記事（追記）
//!     └── bodies/<key16>.txt
//! ```

pub mod body;
pub mod config;
pub mod rss;
pub mod state;

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;

use crate::cli::FeedsCmd;
use crate::store;
use config::{FeedEntry, FeedsCfg};
use state::{Pending, RunInfo, Seen, State};

/// `feeds` サブコマンドの入口。
pub async fn run(cfg: &FeedsCfg, cmd: FeedsCmd) -> Result<bool, String> {
    match cmd {
        FeedsCmd::List { json } => list(cfg, json),
        FeedsCmd::Check { json } => check(cfg, json).await,
        FeedsCmd::Fetch { dry_run, feed } => fetch(cfg, dry_run, feed.as_deref()).await,
        FeedsCmd::Body { limit, dry_run } => run_body(cfg, limit, dry_run).await,
        FeedsCmd::Status { json } => status(cfg, json),
    }
}

fn list(cfg: &FeedsCfg, json: bool) -> Result<bool, String> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&cfg.feed).map_err(|e| e.to_string())?
        );
        return Ok(true);
    }
    if cfg.feed.is_empty() {
        println!("no feeds ({} に [[feed]] を追加する)", config::DEFAULT_PATH);
        return Ok(true);
    }
    for feed in &cfg.feed {
        let state = match (feed.enabled, feed.body) {
            (false, _) => "disabled",
            (true, true) => "body",
            (true, false) => "headings",
        };
        let tags = feed.tags.join(",");
        println!(
            "{:<28} {:<3} {:<8} {:<16} {}",
            feed.name, feed.lang, state, tags, feed.url
        );
    }
    Ok(true)
}

#[derive(serde::Serialize)]
struct CheckReport {
    name: String,
    url: String,
    ok: bool,
    items: usize,
    bytes: usize,
    charset: String,
    latest: Option<String>,
    first_title: String,
    error: Option<String>,
}

async fn check(cfg: &FeedsCfg, json: bool) -> Result<bool, String> {
    let client = build_client(cfg)?;
    let feeds: Vec<_> = cfg.enabled().collect();
    let mut reports = Vec::with_capacity(feeds.len());
    let mut all_ok = true;

    for (i, feed) in feeds.iter().enumerate() {
        if i > 0 {
            pause(cfg.feeds.feed_interval_ms, cfg.feeds.jitter_percent).await;
        }
        let report = match rss::fetch(&client, feed).await {
            Ok(parsed) => {
                let latest = parsed
                    .items
                    .iter()
                    .filter_map(|item| item.published)
                    .max()
                    .map(rss::format_local);
                CheckReport {
                    name: feed.name.clone(),
                    url: feed.url.clone(),
                    ok: true,
                    items: parsed.items.len(),
                    bytes: parsed.bytes,
                    charset: parsed.charset,
                    latest,
                    first_title: parsed
                        .items
                        .first()
                        .map(|item| item.title.clone())
                        .unwrap_or_default(),
                    error: None,
                }
            }
            Err(error) => {
                all_ok = false;
                CheckReport {
                    name: feed.name.clone(),
                    url: feed.url.clone(),
                    ok: false,
                    items: 0,
                    bytes: 0,
                    charset: String::new(),
                    latest: None,
                    first_title: String::new(),
                    error: Some(error),
                }
            }
        };
        reports.push(report);
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).map_err(|e| e.to_string())?
        );
        return Ok(all_ok);
    }

    for report in &reports {
        if report.ok {
            let latest = report.latest.as_deref().unwrap_or("-");
            println!(
                "ok   {:<28} {:>4} items {:>7}B {:<10} latest {}",
                report.name, report.items, report.bytes, report.charset, latest
            );
            if !report.first_title.is_empty() {
                println!("     first: {}", report.first_title);
            }
        } else {
            println!(
                "FAIL {:<28} {}",
                report.name,
                report.error.as_deref().unwrap_or("unknown error")
            );
        }
    }
    Ok(all_ok)
}

/// `items.jsonl` の 1 行。
#[derive(serde::Serialize)]
struct ItemRecord<'a> {
    key: &'a str,
    feed: &'a str,
    lang: &'a str,
    tags: &'a [String],
    title: &'a str,
    url: &'a str,
    published: Option<String>,
    summary: &'a str,
    fetched_at: &'a str,
    body_path: Option<&'a str>,
    body_status: &'a str,
}

async fn fetch(cfg: &FeedsCfg, dry_run: bool, only: Option<&str>) -> Result<bool, String> {
    let feeds = select(cfg, only)?;
    if feeds.is_empty() {
        println!("no feeds selected");
        return Ok(true);
    }

    let client = build_client(cfg)?;
    let data_dir = cfg.data_dir();
    let state_path = data_dir.join("state.json");
    let mut state = State::load(&state_path)?;

    let day = rss::today();
    let items_path = data_dir.join(&day).join("items.jsonl");
    let mut seen_this_run: HashSet<String> = HashSet::new();
    let mut new_count = 0usize;
    let mut failed = 0usize;

    for (i, feed) in feeds.iter().enumerate() {
        if i > 0 {
            pause(cfg.feeds.feed_interval_ms, cfg.feeds.jitter_percent).await;
        }
        let parsed = match rss::fetch(&client, feed).await {
            Ok(parsed) => parsed,
            Err(error) => {
                failed += 1;
                eprintln!("[{}] fetch failed: {error}", feed.name);
                continue;
            }
        };

        let fetched_at = rss::now_local();
        let mut records = Vec::new();
        let mut pending_items = Vec::new();

        for item in &parsed.items {
            if state.seen.contains_key(&item.key) || !seen_this_run.insert(item.key.clone()) {
                continue;
            }
            let published = item.published.map(rss::format_local);
            records.push(ItemRecord {
                key: &item.key,
                feed: &feed.name,
                lang: &feed.lang,
                tags: &feed.tags,
                title: &item.title,
                url: &item.url,
                published: published.clone(),
                summary: &item.summary,
                fetched_at: &fetched_at,
                body_path: None,
                body_status: if feed.body { "pending" } else { "skipped" },
            });
            if feed.body {
                pending_items.push(Pending {
                    key: item.key.clone(),
                    feed: feed.name.clone(),
                    lang: feed.lang.clone(),
                    tags: feed.tags.clone(),
                    title: item.title.clone(),
                    url: item.url.clone(),
                    published,
                    summary: item.summary.clone(),
                    day: day.clone(),
                    added_at: fetched_at.clone(),
                    attempts: 0,
                });
            }
        }

        if !dry_run {
            let values: Vec<serde_json::Value> = records
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            append_items(&items_path, &values)?;
            for record in &records {
                state.seen.insert(
                    record.key.to_owned(),
                    Seen {
                        first_seen: fetched_at.clone(),
                        body: !feed.body,
                    },
                );
            }
            // `body = false` のフィードは pending を作らない（seen.body = true で完了扱い）。
            state.pending.extend(pending_items);
        }

        new_count += records.len();
        println!(
            "[{}] {} items, {} new",
            feed.name,
            parsed.items.len(),
            records.len()
        );
    }

    if !dry_run {
        state.prune(cfg.feeds.state_retention_days, Utc::now());
        state.last_run.insert(
            "fetch".to_owned(),
            RunInfo {
                at: rss::now_local(),
                feeds: feeds.len(),
                new_items: new_count,
                bodies: 0,
                failed,
            },
        );
        state.save(&state_path)?;
    }

    println!(
        "fetch: {} feed(s), {} new item(s), {} failed{}",
        feeds.len(),
        new_count,
        failed,
        if dry_run { " (dry-run)" } else { "" }
    );
    Ok(failed == 0)
}

fn status(cfg: &FeedsCfg, json: bool) -> Result<bool, String> {
    let data_dir = cfg.data_dir();
    let state = State::load(&data_dir.join("state.json"))?;
    let day = rss::today();
    let today_items = count_lines(&data_dir.join(&day).join("items.jsonl"));
    let today_bodies = count_files(&data_dir.join(&day).join("bodies"));
    let enabled = cfg.enabled().count();
    let total = cfg.feed.len();
    let with_body = state.seen.values().filter(|seen| seen.body).count();

    if json {
        let value = serde_json::json!({
            "feeds": { "total": total, "enabled": enabled },
            "seen": { "total": state.seen.len(), "with_body": with_body },
            "pending": state.pending.len(),
            "today": { "day": day, "items": today_items, "bodies": today_bodies },
            "last_run": state.last_run,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?
        );
        return Ok(true);
    }

    println!("feeds:   {enabled} enabled / {total} total");
    println!("seen:    {} ({with_body} with body)", state.seen.len());
    println!("pending: {}", state.pending.len());
    println!("today:   {day} items={today_items} bodies={today_bodies}");
    for (name, run) in &state.last_run {
        println!(
            "last {name}: {} feeds={} new={} bodies={} failed={}",
            run.at, run.feeds, run.new_items, run.bodies, run.failed
        );
    }
    Ok(true)
}

/// 本文待ちキューの先頭から `limit` 件を取得する。
///
/// 1 件ごとに `body_interval_ms`（±ジッター）待つ。**「ゆっくり」の実体はここ。**
async fn run_body(cfg: &FeedsCfg, limit: Option<usize>, dry_run: bool) -> Result<bool, String> {
    let data_dir = cfg.data_dir();
    let state_path = data_dir.join("state.json");
    let mut state = State::load(&state_path)?;

    let limit = limit.unwrap_or(cfg.feeds.body_limit);
    if limit == 0 {
        println!("body: limit is 0; nothing to do");
        return Ok(true);
    }
    if state.pending.is_empty() {
        println!("body: no pending items");
        return Ok(true);
    }

    let client = build_client(cfg)?;
    let take = limit.min(state.pending.len());
    let targets: Vec<Pending> = state.pending.drain(..take).collect();
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut retry = Vec::new();

    for (i, item) in targets.into_iter().enumerate() {
        if i > 0 {
            pause(cfg.feeds.body_interval_ms, cfg.feeds.jitter_percent).await;
        }
        let position = format!("[{}/{}]", i + 1, take);
        match body::fetch_text(&client, &item.url, &cfg.feeds).await {
            Ok(doc) => {
                let chars = doc.text.chars().count();
                println!("{position} ok    {} {chars} chars ({})", item.feed, doc.charset);
                if !dry_run {
                    let rel = format!("bodies/{}.txt", rss::short_key(&item.key));
                    let path = data_dir.join(&item.day).join(&rel);
                    store::write_atomic(&path, doc.text.as_bytes())
                        .map_err(|e| format!("write {}: {e}", path.display()))?;
                    update_item(&data_dir, &item.day, &item.key, Some(&rel), "ok")?;
                    if let Some(seen) = state.seen.get_mut(&item.key) {
                        seen.body = true;
                    }
                }
                ok += 1;
            }
            Err(error) => {
                println!("{position} FAIL  {} {error}", item.feed);
                failed += 1;
                if !dry_run {
                    update_item(
                        &data_dir,
                        &item.day,
                        &item.key,
                        None,
                        &format!("failed:{}", error.code),
                    )?;
                    // 失敗はキューの末尾へ回す（先頭に残すと毎回同じ URL で詰まる）。
                    let mut item = item;
                    item.attempts += 1;
                    retry.push(item);
                }
            }
        }
    }

    if !dry_run {
        state.pending.extend(retry);
        state.prune(cfg.feeds.state_retention_days, Utc::now());
        state.last_run.insert(
            "body".to_owned(),
            RunInfo {
                at: rss::now_local(),
                feeds: 0,
                new_items: 0,
                bodies: ok,
                failed,
            },
        );
        state.save(&state_path)?;
    }

    println!(
        "body: {} ok, {} failed{}",
        ok,
        failed,
        if dry_run { " (dry-run)" } else { "" }
    );
    Ok(failed == 0)
}

/// 当日の `items.jsonl` の該当行の `body_status` / `body_path` を更新する。
///
/// 追記専用のファイルを 1 行単位で書き換えるのではなく、全体を組み直して
/// `write_atomic` で置き換える（1 行 1 記事の形は保つ）。
fn update_item(
    data_dir: &Path,
    day: &str,
    key: &str,
    body_path: Option<&str>,
    status: &str,
) -> Result<(), String> {
    let path = data_dir.join(day).join("items.jsonl");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };

    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(mut value) => {
                if value.get("key").and_then(|v| v.as_str()) == Some(key)
                    && let Some(object) = value.as_object_mut()
                {
                    object.insert("body_status".to_owned(), serde_json::json!(status));
                    if let Some(body_path) = body_path {
                        object.insert("body_path".to_owned(), serde_json::json!(body_path));
                    }
                    changed = true;
                }
                out.push_str(&value.to_string());
                out.push('\n');
            }
            Err(_) => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    if changed {
        store::write_atomic(&path, out.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// `--feed NAME` は一時停止中でも明示指定なら実行する（動作確認用）。
fn select<'a>(cfg: &'a FeedsCfg, only: Option<&str>) -> Result<Vec<&'a FeedEntry>, String> {
    match only {
        Some(name) => cfg
            .feed
            .iter()
            .find(|feed| feed.name == name)
            .map(|feed| vec![feed])
            .ok_or_else(|| format!("unknown feed: {name} (feeds list で確認する)")),
        None => Ok(cfg.enabled().collect()),
    }
}

fn append_items(path: &Path, records: &[serde_json::Value]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut text = String::new();
    for record in records {
        text.push_str(&record.to_string());
        text.push('\n');
    }
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("append {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync {}: {e}", path.display()))
}

fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
                .count()
        })
        .unwrap_or(0)
}

/// 待機（ジッター付き）。フィード間・本文間の両方で使う。
pub(crate) async fn pause(base_ms: u64, jitter_percent: u32) {
    let ms = jittered_ms(base_ms, jitter_percent);
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// `base_ms` を ±`percent`% の範囲でばらす。
///
/// 乱数クレートを足さないため、時刻のナノ秒と PID から作る。
/// 暗号用途ではないので分布の厳密さまでは求めない。
pub(crate) fn jittered_ms(base_ms: u64, percent: u32) -> u64 {
    if base_ms == 0 || percent == 0 {
        return base_ms;
    }
    let percent = percent.min(100) as u64;
    let span = base_ms * percent / 100;
    if span == 0 {
        return base_ms;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let seed = nanos ^ (u64::from(std::process::id()) << 17);
    let span2 = span * 2 + 1;
    let offset = (seed % span2) as i64 - span as i64;
    (base_ms as i64 + offset).max(0) as u64
}

pub(crate) fn build_client(cfg: &FeedsCfg) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(cfg.feeds.user_agent.clone())
        .timeout(Duration::from_secs(cfg.feeds.timeout_sec.max(1)))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_within_bounds() {
        for _ in 0..200 {
            let ms = jittered_ms(5_000, 30);
            assert!((3_500..=6_500).contains(&ms), "{ms} out of range");
        }
    }

    #[test]
    fn jitter_is_disabled_by_zero_percent() {
        assert_eq!(jittered_ms(4_000, 0), 4_000);
        assert_eq!(jittered_ms(0, 30), 0);
    }

    #[test]
    fn append_items_creates_daily_file() {
        let dir = std::env::temp_dir().join(format!("ac-feeds-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("2026-11-10").join("items.jsonl");
        let record = serde_json::json!({"key": "sha256:aa", "title": "見出し"});
        append_items(&path, std::slice::from_ref(&record)).expect("append 1");
        append_items(&path, &[record]).expect("append 2");
        assert_eq!(count_lines(&path), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_finds_named_feed_even_if_disabled() {
        let mut cfg = FeedsCfg::default();
        cfg.feed.push(FeedEntry {
            name: "A".to_owned(),
            url: "https://example.com/a".to_owned(),
            enabled: false,
            ..FeedEntry::default()
        });
        assert_eq!(select(&cfg, Some("A")).expect("found").len(), 1);
        assert!(select(&cfg, Some("B")).is_err());
        assert!(select(&cfg, None).expect("enabled only").is_empty());
    }
}
