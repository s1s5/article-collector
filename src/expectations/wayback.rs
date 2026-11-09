//! Wayback Machine からの `q/ae` 取得。
//!
//! 役割は 3 つだけ:
//! 1. CDX でスナップショット一覧を引く（6 秒間隔・指数バックオフ）
//! 2. 生 HTML を L0 キャッシュへ保存する（同じタイムスタンプは再取得しない）
//! 3. ティッカー単位の進捗を `backfill_state.json` に残す（再開可能）
//!
//! パースは [`super::parse_qae`] の責務。ここでは HTML を文字列で返すだけ。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const USER_AGENT: &str = "article-collector/0.1 (expectations backfill; contact: local operator)";

/// CDX が 429 / 503 / HTTP 000 を返したときの待ち時間（秒）。
const CDX_BACKOFF_SECS: [u64; 3] = [6, 20, 60];

/// CDX の 1 行。`output=json` の 2 行目以降。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdxEntry {
    /// `YYYYMMDDhhmmss`
    pub timestamp: String,
    pub original: String,
    /// 内容ダイジェスト。`collapse=digest` で一意。
    pub digest: String,
    pub statuscode: u16,
}

/// 取得した 1 ページ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedSnapshot {
    pub body: String,
    pub path: PathBuf,
    pub http_status: u16,
    pub from_cache: bool,
}

/// Wayback への HTTP クライアント。間隔を自分で守る。
pub struct Wayback {
    client: reqwest::Client,
    raw_dir: PathBuf,
    cdx_interval: Duration,
    fetch_interval: Duration,
    last_cdx: Option<Instant>,
    last_fetch: Option<Instant>,
}

impl Wayback {
    pub fn new(
        raw_dir: impl Into<PathBuf>,
        cdx_interval: Duration,
        fetch_interval: Duration,
        timeout: Duration,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            // `-L` 相当。Wayback の通常 URL は 302 を返すことがある。
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .context("build wayback http client")?;
        Ok(Self {
            client,
            raw_dir: raw_dir.into(),
            cdx_interval,
            fetch_interval,
            last_cdx: None,
            last_fetch: None,
        })
    }

    /// CDX で `q/ae?s=<ticker>` の 200 スナップショットを引く。
    ///
    /// `from` / `to` は `2003` / `2016` のような年、または `YYYYMMDD`。
    pub async fn query_cdx(&mut self, ticker: &str, from: &str, to: &str) -> Result<Vec<CdxEntry>> {
        let ticker = ticker.trim().to_ascii_lowercase();
        let url = format!(
            "http://web.archive.org/cdx/search/cdx?url=finance.yahoo.com%2Fq%2Fae%3Fs%3D{ticker}\
             &from={from}&to={to}&output=json&fl=timestamp,original,digest,statuscode\
             &collapse=digest&filter=statuscode:200"
        );

        let mut backoff = 0;
        loop {
            self.throttle_cdx().await;
            match self.client.get(&url).send().await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if status == 200 {
                        let body = response.text().await.context("read cdx body")?;
                        return parse_cdx(&body);
                    }
                    if matches!(status, 429 | 503) && backoff < CDX_BACKOFF_SECS.len() {
                        let wait = CDX_BACKOFF_SECS[backoff];
                        backoff += 1;
                        eprintln!("cdx {ticker}: HTTP {status}、{wait} 秒待って再試行");
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        continue;
                    }
                    anyhow::bail!("cdx {ticker}: HTTP {status}");
                }
                Err(error) => {
                    // HTTP 000（接続失敗・タイムアウト）はここに来る。
                    if backoff < CDX_BACKOFF_SECS.len() {
                        let wait = CDX_BACKOFF_SECS[backoff];
                        backoff += 1;
                        eprintln!("cdx {ticker}: {error}、{wait} 秒待って再試行");
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        continue;
                    }
                    return Err(error).with_context(|| format!("cdx {ticker} の取得に失敗"));
                }
            }
        }
    }

    /// スナップショット本体を取る。L0 キャッシュがあればそれを使う。
    pub async fn fetch_snapshot(
        &mut self,
        entry: &CdxEntry,
        ticker: &str,
        refresh: bool,
    ) -> Result<FetchedSnapshot> {
        let ticker = ticker.trim().to_ascii_lowercase();
        let path = self
            .raw_dir
            .join("wayback")
            .join(&ticker)
            .join(format!("{}.html", entry.timestamp));

        if !refresh && let Ok(body) = fs::read_to_string(&path) {
            return Ok(FetchedSnapshot {
                body,
                path,
                http_status: 200,
                from_cache: true,
            });
        }

        self.throttle_fetch().await;
        let url = format!(
            "http://web.archive.org/web/{}id_/http://finance.yahoo.com/q/ae?s={ticker}",
            entry.timestamp
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("fetch {url}"))?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            anyhow::bail!("snapshot {ticker} {}: HTTP {status}", entry.timestamp);
        }
        let body = response
            .text()
            .await
            .with_context(|| format!("read {url}"))?;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        fs::write(&path, &body).with_context(|| format!("write {}", path.display()))?;

        Ok(FetchedSnapshot {
            body,
            path,
            http_status: status,
            from_cache: false,
        })
    }

    async fn throttle_cdx(&mut self) {
        throttle(&mut self.last_cdx, self.cdx_interval).await;
    }

    async fn throttle_fetch(&mut self) {
        throttle(&mut self.last_fetch, self.fetch_interval).await;
    }
}

async fn throttle(last: &mut Option<Instant>, interval: Duration) {
    if let Some(previous) = *last {
        let elapsed = previous.elapsed();
        if elapsed < interval {
            tokio::time::sleep(interval - elapsed).await;
        }
    }
    *last = Some(Instant::now());
}

/// CDX の JSON（1 行目はヘッダ）を読む。
fn parse_cdx(body: &str) -> Result<Vec<CdxEntry>> {
    let rows: Vec<Vec<String>> = serde_json::from_str(body).context("parse cdx json")?;
    let mut entries = Vec::new();
    for row in rows.iter().skip(1) {
        if row.len() < 4 {
            continue;
        }
        let statuscode = row[3].parse::<u16>().unwrap_or(0);
        if statuscode != 200 {
            continue;
        }
        entries.push(CdxEntry {
            timestamp: row[0].clone(),
            original: row[1].clone(),
            digest: row[2].clone(),
            statuscode,
        });
    }
    Ok(entries)
}

/// `backfill_state.json` のルート。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillState {
    pub tickers: BTreeMap<String, TickerProgress>,
}

/// ティッカー 1 銘柄ぶんの進捗。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickerProgress {
    pub done: bool,
    pub last_ts: Option<String>,
    pub pages: usize,
}

impl BackfillState {
    pub fn progress_mut(&mut self, ticker: &str) -> &mut TickerProgress {
        self.tickers.entry(ticker.to_owned()).or_default()
    }
}

/// `raw_dir/../../backfill_state.json`。`data/expectations/raw` なら `data/` 直下。
pub fn state_path(raw_dir: &str) -> PathBuf {
    Path::new(raw_dir)
        .join("..")
        .join("..")
        .join("backfill_state.json")
}

pub fn load_state(path: &Path) -> Result<BackfillState> {
    if !path.exists() {
        return Ok(BackfillState::default());
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

/// 一時ファイルに書いてから rename する（途中で落ちても壊れない）。
pub fn save_state(path: &Path, state: &BackfillState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let temp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(state).context("serialize backfill state")?;
    fs::write(&temp, text).with_context(|| format!("write {}", temp.display()))?;
    fs::rename(&temp, path)
        .with_context(|| format!("rename {} -> {}", temp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cdx_rows_and_skips_header_and_non_200() -> Result<()> {
        let body = r#"[
            ["timestamp","original","digest","statuscode"],
            ["20070103000000","http://finance.yahoo.com/q/ae?s=aapl","ABC","200"],
            ["20070104000000","http://finance.yahoo.com/q/ae?s=aapl","DEF","404"]
        ]"#;
        let entries = parse_cdx(body)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].timestamp, "20070103000000");
        assert_eq!(entries[0].digest, "ABC");
        Ok(())
    }

    #[test]
    fn state_roundtrips_and_is_atomic() -> Result<()> {
        let dir = std::env::temp_dir().join("article-collector-tests/state");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("backfill_state.json");

        let mut state = BackfillState::default();
        {
            let progress = state.progress_mut("aapl");
            progress.pages = 97;
            progress.last_ts = Some("20160611105338".to_owned());
            progress.done = true;
        }
        save_state(&path, &state)?;
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(load_state(&path)?, state);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn missing_state_is_empty() -> Result<()> {
        let path = std::env::temp_dir().join("article-collector-tests/nope/backfill_state.json");
        assert_eq!(load_state(&path)?, BackfillState::default());
        Ok(())
    }

    /// 実パスは `data/expectations/raw/../../backfill_state.json`。
    #[test]
    fn state_path_is_two_levels_up() {
        assert_eq!(
            state_path("data/expectations/raw"),
            PathBuf::from("data/expectations/raw/../../backfill_state.json")
        );
    }
}
