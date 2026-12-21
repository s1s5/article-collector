//! 日次スナップショットの取得（L0 キャッシュ）。
//!
//! 米国は 4 ソースを 1 銘柄ずつ順に叩く。**間隔はソースをまたいで空ける**
//! （`live_interval_min_ms..live_interval_max_ms` の一様乱数。固定間隔は使わない）。
//! Zacks は 403 を返すことがあるため、`zacks_retry` 回までリトライする
//! （reqwest 経路・ブラウザ経路のどちらも同じ）。それでも駄目なら同じ銘柄の
//! `nasdaq_ef` が代替になる（4 ソースは独立に取得するので、
//! 1 ソースの失敗で他が止まることはない）。
//!
//! 日本（東証）は stockanalysis の `quote/tyo/{code}` だけを使う。
//! **`source` 名は米国と同じ `stockanalysis`** で、区別はティッカー（`7203`）と
//! 通貨（`JPY`）で付ける（プラン §6-1）。
//!
//! パースは [`super::parse_live`] の責務。ここは body と HTTP 状態を返すだけ。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::write::GzEncoder;
use regex::Regex;

use crate::expectations::browser::BrowserSession;

/// ブラウザに近い UA。Zacks は既定 UA だと 403 になりやすい（実測）。
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

/// 日次レーンで**触ってはいけない**ホスト（プラン D7）。
///
/// ライブの Yahoo Finance は別ホストの担当。Wayback の `finance.yahoo.com` は
/// `backfill` 専用で、ここの `Fetcher` からは到達できないようにする。
pub const FORBIDDEN_HOSTS: [&str; 3] = [
    "finance.yahoo.com",
    "query1.finance.yahoo.com",
    "query2.finance.yahoo.com",
];

/// 日次で取得するソース。`as_str` が `raw_snapshot.source` の値になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Zacks,
    NasdaqEarningsForecast,
    NasdaqEstimateMomentum,
    StockAnalysis,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zacks => "zacks",
            Self::NasdaqEarningsForecast => "nasdaq_ef",
            Self::NasdaqEstimateMomentum => "nasdaq_em",
            Self::StockAnalysis => "stockanalysis",
        }
    }

    /// L0 キャッシュの拡張子。
    fn extension(self) -> &'static str {
        match self {
            Self::NasdaqEarningsForecast | Self::NasdaqEstimateMomentum => "json",
            Self::Zacks | Self::StockAnalysis => "html",
        }
    }

    fn wants_json(self) -> bool {
        matches!(
            self,
            Self::NasdaqEarningsForecast | Self::NasdaqEstimateMomentum
        )
    }

    /// 東証の銘柄を取得できるソースか。現状は stockanalysis だけ。
    ///
    /// 東証のページは無料で見えるのが当年 1 期ぶんだけという制約はあるが、
    /// Zacks / Nasdaq は日本株を同じ形では返さないため、代替が無い。
    pub fn supports_tyo(self) -> bool {
        matches!(self, Self::StockAnalysis)
    }

    /// 東証（`quote/tyo/{code}`）の URL。未対応ソースは `None`。
    pub fn url_tyo(self, code: &str) -> Option<String> {
        if !self.supports_tyo() {
            return None;
        }
        Some(format!(
            "https://stockanalysis.com/quote/tyo/{}/forecast/",
            code.trim().to_ascii_lowercase()
        ))
    }

    fn url(self, ticker: &str) -> String {
        match self {
            Self::Zacks => format!(
                "https://www.zacks.com/stock/quote/{}/detailed-earning-estimates",
                ticker.to_ascii_uppercase()
            ),
            Self::NasdaqEarningsForecast => format!(
                "https://api.nasdaq.com/api/analyst/{}/earnings-forecast",
                ticker.to_ascii_uppercase()
            ),
            Self::NasdaqEstimateMomentum => format!(
                "https://api.nasdaq.com/api/analyst/{}/estimate-momentum",
                ticker.to_ascii_uppercase()
            ),
            Self::StockAnalysis => format!(
                "https://stockanalysis.com/stocks/{}/forecast/",
                ticker.to_ascii_lowercase()
            ),
        }
    }
}

/// 取得順。Zacks を先に試し、失敗しても後続の Nasdaq が埋める。
pub const ALL_SOURCES: [Source; 4] = [
    Source::Zacks,
    Source::NasdaqEarningsForecast,
    Source::NasdaqEstimateMomentum,
    Source::StockAnalysis,
];

/// 東証の取得順。stockanalysis の 1 ソースしか無い。
pub const TYO_SOURCES: [Source; 1] = [Source::StockAnalysis];

/// 取得した 1 ページ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub source: Source,
    pub url: String,
    pub body: String,
    pub http_status: u16,
}

/// 4 ソースへの HTTP クライアント。間隔と Zacks のリトライを持つ。
pub struct Fetcher {
    client: reqwest::Client,
    /// 保存は呼び出し側（`snapshot_one`）が行う。ここでは使わない。
    _raw_dir: PathBuf,
    /// live 取得の待機（一様乱数 `[min, max]`）。`throttle` が使う。
    interval_min: Duration,
    interval_max: Duration,
    zacks_retry: u32,
    last_fetch: Option<Instant>,
    /// このリクエストをブラウザ経路で取るか（`browser_sources`）。
    browser: BrowserConfig,
    /// ブラウザセッションは最初に必要になった時だけ起動する（D3）。
    browser_session: Option<BrowserSession>,
}

/// ブラウザ経路の設定と、`Source -> 使うか` の判定を持つ。
///
/// `live.rs` は `config.rs` の型を直接知らない（循環を避けるため）。
#[derive(Debug, Clone)]
pub struct BrowserConfig {
    pub sources: std::collections::BTreeSet<Source>,
    pub display: String,
    pub chromium: String,
    pub nav_timeout: Duration,
    pub settle_min_ms: u64,
    pub settle_max_ms: u64,
    pub raw_dir: PathBuf,
}

impl BrowserConfig {
    pub fn is_browser_source(&self, source: Source) -> bool {
        self.sources.contains(&source)
    }

    /// `config.toml` の `[expectations]` から作る。未知の名前は読み込み時に
    /// `config::validate` が弾いているので、ここでは無視する。
    pub fn from_cfg(cfg: &crate::config::ExpectationsCfg) -> Self {
        let sources = cfg
            .browser_sources
            .iter()
            .filter_map(|name| {
                ALL_SOURCES
                    .iter()
                    .copied()
                    .find(|source| source.as_str() == name.trim())
            })
            .collect();
        Self {
            sources,
            display: cfg.browser_display.clone(),
            chromium: cfg.browser_chromium.clone(),
            nav_timeout: Duration::from_secs(cfg.browser_nav_timeout_sec),
            settle_min_ms: cfg.browser_settle_ms_min,
            settle_max_ms: cfg.browser_settle_ms_max,
            raw_dir: PathBuf::from(&cfg.raw_dir),
        }
    }
}

impl Fetcher {
    pub fn new(
        raw_dir: impl Into<PathBuf>,
        interval_min: Duration,
        interval_max: Duration,
        timeout: Duration,
        zacks_retry: u32,
        browser: BrowserConfig,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .context("build live http client")?;
        Ok(Self {
            client,
            _raw_dir: raw_dir.into(),
            interval_min,
            interval_max,
            zacks_retry,
            last_fetch: None,
            browser,
            browser_session: None,
        })
    }

    /// `source` が browser 対象なら `true`。tick はこれで振り分ける。
    pub fn is_browser_source(&self, source: Source) -> bool {
        self.browser.is_browser_source(source)
    }

    /// ブラウザセッションがあれば閉じる（tick 終了時に 1 回呼ぶ。D3）。
    pub async fn shutdown(&mut self) {
        if let Some(mut session) = self.browser_session.take() {
            session.close().await;
        }
    }

    /// 1 ソースを取得する（米国）。
    ///
    /// - 2xx 以外でも body を保存して返す（呼び出し側が `parse_status='failed'`
    ///   として記録する）。
    /// - Zacks だけ `zacks_retry` 回まで再試行する（ブラウザ経路も同じ）。
    /// - ブラウザ経路は 1 回の取得が `browser::fetch_timeout` で打ち切られるので、
    ///   1 ユニットの最悪時間は `(zacks_retry + 1) * fetch_timeout + throttle`。
    ///   tick の `TimeoutStartSec=1800` を超えないよう `browser_batch_units` は
    ///   `zacks_retry` と合わせて決める。
    pub async fn fetch(&mut self, source: Source, ticker: &str) -> Result<Fetched> {
        let url = source.url(ticker);
        if is_forbidden_url(&url) {
            anyhow::bail!("日次レーンでは取得禁止のホスト: {url}");
        }
        if self.is_browser_source(source) {
            return self.fetch_with_retry(source, ticker, &url, true).await;
        }
        self.fetch_with_retry(source, ticker, &url, false).await
    }

    /// 1 ソースを取得する（東証）。`supports_tyo` が false のソースはエラー。
    pub async fn fetch_tyo(&mut self, source: Source, code: &str) -> Result<Fetched> {
        let url = source
            .url_tyo(code)
            .with_context(|| format!("{} は東証に未対応", source.as_str()))?;
        self.fetch_with_retry(source, code, &url, false).await
    }

    /// `use_browser` ならブラウザ経路、そうでなければ reqwest 経路で取得する。
    /// どちらも Zacks だけ `zacks_retry` 回まで再試行する（Err / status != 200）。
    async fn fetch_with_retry(
        &mut self,
        source: Source,
        ticker: &str,
        url: &str,
        use_browser: bool,
    ) -> Result<Fetched> {
        let retries = if source == Source::Zacks {
            self.zacks_retry
        } else {
            0
        };
        let attempts = retries + 1;

        for attempt in 1..=attempts {
            self.throttle().await;
            let result = if use_browser {
                self.fetch_browser_once(source, url).await
            } else {
                self.request(source, url).await
            };
            match result {
                Ok(fetched) if fetched.http_status == 200 => return Ok(fetched),
                Ok(fetched) => {
                    if attempt == attempts {
                        return Ok(fetched);
                    }
                    eprintln!(
                        "{ticker} {}: HTTP {}、リトライ {}/{}",
                        source.as_str(),
                        fetched.http_status,
                        attempt,
                        retries
                    );
                }
                Err(error) => {
                    if attempt == attempts {
                        return Err(error);
                    }
                    eprintln!(
                        "{ticker} {}: {error:#}、リトライ {}/{}",
                        source.as_str(),
                        attempt,
                        retries
                    );
                }
            }
        }
        // `attempts >= 1` なので到達しない。到達したら設定の誤り。
        anyhow::bail!("{ticker} {}: リトライ回数が不正", source.as_str())
    }

    async fn request(&self, source: Source, url: &str) -> Result<Fetched> {
        if is_forbidden_url(url) {
            anyhow::bail!("日次レーンでは取得禁止のホスト: {url}");
        }
        let mut request = self.client.get(url);
        if source.wants_json() {
            request = request.header(reqwest::header::ACCEPT, "application/json");
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("fetch {url}"))?;
        let http_status = response.status().as_u16();
        let body = response
            .text()
            .await
            .with_context(|| format!("read {url}"))?;
        Ok(Fetched {
            source,
            url: url.to_owned(),
            body,
            http_status,
        })
    }

    /// ブラウザ経路の 1 回分（throttle とリトライは呼び出し側の `fetch_with_retry`）。
    async fn fetch_browser_once(&mut self, source: Source, url: &str) -> Result<Fetched> {
        let started = Instant::now();
        if self.browser_session.is_none() {
            // 起動失敗は `BrowserSession::start` 内で子プロセスを落としている。
            let session = BrowserSession::start(&self.browser).await?;
            self.browser_session = Some(session);
            eprintln!("browser: 起動 {:.1} s", started.elapsed().as_secs_f64());
        }
        let result = {
            let Some(session) = self.browser_session.as_mut() else {
                anyhow::bail!("browser session が無い");
            };
            session.fetch(source, url).await
        };
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                // セッションが壊れた（CDP がタイムアウトで途中の応答待ちのまま等）なら
                // 次の試行・次のユニットのために閉じて捨てる。次回は作り直す。
                if let Some(mut broken) = self.browser_session.take() {
                    broken.close().await;
                }
                return Err(error);
            }
        };
        Ok(Fetched {
            source,
            url: url.to_owned(),
            body: page.body,
            http_status: page.http_status,
        })
    }

    async fn throttle(&mut self) {
        if let Some(previous) = self.last_fetch {
            let wait = draw_interval_ms(
                self.interval_min.as_millis() as u64,
                self.interval_max.as_millis() as u64,
                &mut rand::rng(),
            );
            let elapsed = previous.elapsed();
            let interval = Duration::from_millis(wait);
            if elapsed < interval {
                tokio::time::sleep(interval - elapsed).await;
            }
        }
        self.last_fetch = Some(Instant::now());
    }
}

/// `min..=max` の一様乱数を ms で返す。純関数なのでテストしやすい。
/// `min > max` のときは `min` を返す（`config.rs` が読み込み時に弾くが、防御する）。
pub fn draw_interval_ms(min: u64, max: u64, rng: &mut impl rand::Rng) -> u64 {
    if min >= max {
        return min;
    }
    rng.random_range(min..=max)
}

/// `url` のホストが [`FORBIDDEN_HOSTS`] なら `true`。
pub fn is_forbidden_url(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| FORBIDDEN_HOSTS.contains(&host.as_str()))
}

/// 生 body を gzip で保存する。**同じ `content_hash` のファイルがあれば書かない。**
///
/// パスは `{raw_dir}/{source}/{YYYY}/{MM}/{ticker}_{as_of}_{hash}.{html|json}.gz`。
/// ファイル名に指紋を含めるので、同じ日の同じ内容は 1 ファイルに固定される。
pub fn save_body_gz(
    raw_dir: &Path,
    source: Source,
    ticker: &str,
    as_of: &str,
    content_hash: &str,
    body: &str,
) -> Result<PathBuf> {
    let (year, month) = as_of
        .split_once('-')
        .and_then(|(year, rest)| rest.split_once('-').map(|(month, _)| (year, month)))
        .filter(|(year, month)| year.len() == 4 && month.len() == 2)
        .map(|(year, month)| (year.to_owned(), month.to_owned()))
        .unwrap_or_else(|| {
            let now = chrono::Local::now();
            (now.format("%Y").to_string(), now.format("%m").to_string())
        });
    let ticker = ticker.trim().to_ascii_lowercase();
    let dir = raw_dir.join(source.as_str()).join(year).join(month);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!(
        "{ticker}_{as_of}_{content_hash}.{}.gz",
        source.extension(),
    ));
    if path.exists() {
        return Ok(path);
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(body.as_bytes())
        .with_context(|| format!("gzip {}", path.display()))?;
    let compressed = encoder
        .finish()
        .with_context(|| format!("finish gzip {}", path.display()))?;
    let temp = dir.join(format!(
        ".{ticker}_{as_of}_{content_hash}.{}.{}.tmp",
        source.extension(),
        std::process::id(),
    ));
    fs::write(&temp, compressed).with_context(|| format!("write {}", temp.display()))?;
    fs::rename(&temp, &path).with_context(|| format!("rename {}", path.display()))?;
    Ok(path)
}

/// `now` から `retention_days` 日より前を削除対象にする。
pub fn retention_cutoff(now: SystemTime, retention_days: u32) -> SystemTime {
    now.checked_sub(Duration::from_secs(
        u64::from(retention_days).saturating_mul(86_400),
    ))
    .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// ライブ raw の古いファイルを削除する。**`wayback/` は対象外。**
///
/// 戻り値は削除したファイル数。空になったディレクトリも片付ける。
pub fn cleanup_live_raw(raw_dir: &Path, now: SystemTime, retention_days: u32) -> Result<usize> {
    let cutoff = retention_cutoff(now, retention_days);
    if !raw_dir.exists() {
        return Ok(0);
    }
    let mut removed = 0_usize;
    for entry in fs::read_dir(raw_dir).with_context(|| format!("read {}", raw_dir.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", raw_dir.display()))?;
        if entry.file_name() == "wayback" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            remove_old_files(&path, cutoff, &mut removed)?;
        }
    }
    Ok(removed)
}

fn remove_old_files(dir: &Path, cutoff: SystemTime, removed: &mut usize) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_dir() {
            remove_old_files(&path, cutoff, removed)?;
            if fs::read_dir(&path)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
            {
                let _ = fs::remove_dir(&path);
            }
        } else if file_type.is_file() {
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .with_context(|| format!("mtime {}", path.display()))?;
            if modified < cutoff {
                fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
                *removed += 1;
            }
        }
    }
    Ok(())
}

/// `content_hash` 用の指紋。**生 body の sha256 ではない。**
///
/// Zacks は `<meta name="date">` / `last-modified` と Incapsula の nonce が
/// 毎回変わる。stockanalysis は埋め込み JSON の `lastUpdated` が変わる。
/// そのままハッシュすると「同じ内容」を再取得のたびに別スナップショットとして
/// 数えてしまうため、既知の揮発部分だけ落としてから sha256 を取る。
/// 数値や表が変わればハッシュも変わる（＝新しい観測として残る）。
pub fn content_fingerprint(source: Source, body: &str) -> String {
    let normalized = match source {
        Source::Zacks => normalize_zacks(body),
        Source::StockAnalysis => {
            // `lastChecked` は数値のことも文字列（`"1794184284824"`）のこともある。
            // 東証のページは文字列で返すため、引用符ごと落とす（米国の本文には
            // 引用符が無いので、この正規表現を広げても米国の指紋は変わらない）。
            static VOLATILE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
                Regex::new(r#"(lastUpdated|lastChecked):"?\d+"?"#).expect("静的な正規表現")
            });
            VOLATILE.replace_all(body, "$1:0").into_owned()
        }
        Source::NasdaqEarningsForecast | Source::NasdaqEstimateMomentum => body.to_owned(),
    };
    sha256_hex(normalized.as_bytes())
}

fn normalize_zacks(body: &str) -> String {
    static FORGOT_LINK: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#"forgot\.php\?continue_to=[^"]*"#).expect("静的な正規表現")
    });
    let mut out = String::with_capacity(body.len());
    for line in body.lines() {
        let volatile = line.contains("name=\"date\"")
            || line.contains("name=\"last-modified\"")
            || line.contains("http-equiv=\"last-modified\"")
            // Incapsula の beacon はリクエストごとに有無と nonce が変わる。
            || line.contains("_Incapsula_Resource");
        if volatile {
            continue;
        }
        out.push_str(&FORGOT_LINK.replace_all(line, "forgot.php"));
        out.push('\n');
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_names_match_schema_vocabulary() {
        let names: Vec<&str> = ALL_SOURCES.iter().map(|source| source.as_str()).collect();
        assert_eq!(names, ["zacks", "nasdaq_ef", "nasdaq_em", "stockanalysis"]);
    }

    #[test]
    fn source_urls_use_expected_markets() {
        assert_eq!(
            Source::Zacks.url("aapl"),
            "https://www.zacks.com/stock/quote/AAPL/detailed-earning-estimates"
        );
        assert_eq!(
            Source::NasdaqEarningsForecast.url("aapl"),
            "https://api.nasdaq.com/api/analyst/AAPL/earnings-forecast"
        );
        assert_eq!(
            Source::NasdaqEstimateMomentum.url("msft"),
            "https://api.nasdaq.com/api/analyst/MSFT/estimate-momentum"
        );
        assert_eq!(
            Source::StockAnalysis.url("AAPL"),
            "https://stockanalysis.com/stocks/aapl/forecast/"
        );
    }

    /// 東証の URL は `quote/tyo/{code}`。stockanalysis だけが対応する。
    #[test]
    fn tyo_url_is_quote_tyo_and_only_stockanalysis() {
        assert_eq!(
            Source::StockAnalysis.url_tyo("7203").as_deref(),
            Some("https://stockanalysis.com/quote/tyo/7203/forecast/")
        );
        assert_eq!(
            Source::StockAnalysis.url_tyo(" 6758 ").as_deref(),
            Some("https://stockanalysis.com/quote/tyo/6758/forecast/")
        );
        for source in [
            Source::Zacks,
            Source::NasdaqEarningsForecast,
            Source::NasdaqEstimateMomentum,
        ] {
            assert!(!source.supports_tyo(), "{} は東証に未対応", source.as_str());
            assert_eq!(source.url_tyo("7203"), None);
        }
        assert_eq!(TYO_SOURCES, [Source::StockAnalysis]);
    }

    /// Zacks の揮発部分（取得時刻・nonce）だけを落とし、表の値は残す。
    #[test]
    fn zacks_fingerprint_ignores_volatile_metadata() {
        let first = r#"<html>
<meta name="date" content="Mon, 09 Nov 2026 01:58:55" />
<meta name="last-modified" content="Mon, 09 Nov 2026 01:58:55;" />
<script src="/_Incapsula_Resource?SWJIYLWA=abc&ns=1&cb=205758669" async></script>
<td>2.96</td>
</html>"#;
        let second = r#"<html>
<meta name="date" content="Mon, 09 Nov 2026 02:00:31" />
<meta name="last-modified" content="Mon, 09 Nov 2026 02:00:31;" />
<script src="/_Incapsula_Resource?SWJIYLWA=abc&ns=2&cb=642516405" async></script>
<td>2.96</td>
</html>"#;
        assert_eq!(
            content_fingerprint(Source::Zacks, first),
            content_fingerprint(Source::Zacks, second)
        );

        let changed = second.replace("<td>2.96</td>", "<td>2.97</td>");
        assert_ne!(
            content_fingerprint(Source::Zacks, first),
            content_fingerprint(Source::Zacks, &changed)
        );
    }

    /// stockanalysis の `lastUpdated` は取得のたびに動く。値を変えれば別物。
    #[test]
    fn stockanalysis_fingerprint_ignores_update_timestamps() {
        let first =
            r#"priceTargets:{avg:339.04},lastUpdated:1793969466940,lastChecked:1793971801934"#;
        let second =
            r#"priceTargets:{avg:339.04},lastUpdated:1793999999999,lastChecked:1793999999999"#;
        assert_eq!(
            content_fingerprint(Source::StockAnalysis, first),
            content_fingerprint(Source::StockAnalysis, second)
        );
        let changed = second.replace("339.04", "340.00");
        assert_ne!(
            content_fingerprint(Source::StockAnalysis, first),
            content_fingerprint(Source::StockAnalysis, &changed)
        );
    }

    /// 東証のページは `lastChecked` を文字列で返す。引用符付きでも落とす。
    #[test]
    fn stockanalysis_fingerprint_ignores_quoted_timestamps() {
        let first = r#"estimatesCharts:{eps:{"2027-03-31":{no:16,avg:312.73836,low:290.1,high:344.48}}},lastUpdated:1793958368923,lastChecked:"1794184284824""#;
        let second = r#"estimatesCharts:{eps:{"2027-03-31":{no:16,avg:312.73836,low:290.1,high:344.48}}},lastUpdated:1794958368923,lastChecked:"1794184999999""#;
        assert_eq!(
            content_fingerprint(Source::StockAnalysis, first),
            content_fingerprint(Source::StockAnalysis, second)
        );

        // 予想値が変われば別の観測。
        let changed = first.replace("312.73836", "313.0");
        assert_ne!(
            content_fingerprint(Source::StockAnalysis, first),
            content_fingerprint(Source::StockAnalysis, &changed)
        );
    }

    /// 同じ body を 2 回保存してもファイルは 1 個。gzip は読み戻せる。
    #[test]
    fn save_body_gz_is_content_addressed_and_readable() -> Result<()> {
        use flate2::read::GzDecoder;
        use std::io::Read as _;

        let dir = std::env::temp_dir().join("article-collector-tests/live-gz");
        let _ = fs::remove_dir_all(&dir);
        let body = r#"{"data":{"yearlyForecast":{"rows":[{"fiscalEnd":"Dec 2026"}]}}}"#;
        let first = save_body_gz(
            &dir,
            Source::NasdaqEarningsForecast,
            "AAPL",
            "2026-11-09",
            "abcdef0123456789",
            body,
        )?;
        let second = save_body_gz(
            &dir,
            Source::NasdaqEarningsForecast,
            "AAPL",
            "2026-11-09",
            "abcdef0123456789",
            body,
        )?;
        assert_eq!(first, second, "同じ指紋は同じパス");
        assert!(first.starts_with(dir.join("nasdaq_ef/2026/11")));
        assert_eq!(first.extension().and_then(|ext| ext.to_str()), Some("gz"));
        let files: Vec<_> = fs::read_dir(first.parent().expect("parent"))?.collect();
        assert_eq!(files.len(), 1, "gzip ファイルは 1 個だけ");

        let mut decoded = String::new();
        GzDecoder::new(fs::File::open(&first)?).read_to_string(&mut decoded)?;
        assert_eq!(decoded, body);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    /// 90 日より古いライブ raw だけを消す。wayback は触らない。
    #[test]
    fn cleanup_removes_old_live_files_but_keeps_wayback() -> Result<()> {
        use std::fs::FileTimes;
        use std::time::{Duration, SystemTime};

        let dir = std::env::temp_dir().join("article-collector-tests/live-retention");
        let _ = fs::remove_dir_all(&dir);
        let live = dir.join("zacks/2026/07");
        let wayback = dir.join("wayback/aapl");
        fs::create_dir_all(&live)?;
        fs::create_dir_all(&wayback)?;
        let old_live = live.join("aapl_old.html.gz");
        let old_wayback = wayback.join("20070103000000.html");
        fs::write(&old_live, b"old")?;
        fs::write(&old_wayback, b"old")?;

        let old = SystemTime::now() - Duration::from_secs(91 * 86_400);
        for path in [&old_live, &old_wayback] {
            fs::File::open(path)?.set_times(FileTimes::new().set_modified(old))?;
        }

        let removed = cleanup_live_raw(&dir, SystemTime::now(), 90)?;
        assert_eq!(removed, 1);
        assert!(!old_live.exists());
        assert!(old_wayback.exists(), "wayback は保持対象");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    /// 日次ソースの URL に Yahoo は 1 つも含まれない（プラン受け入れ基準 5）。
    #[test]
    fn daily_source_urls_never_target_yahoo() {
        let tickers = ["aapl", "7203"];
        for source in ALL_SOURCES.iter().chain(TYO_SOURCES.iter()) {
            for ticker in tickers {
                let mut urls = vec![source.url(ticker)];
                if let Some(url) = source.url_tyo(ticker) {
                    urls.push(url);
                }
                for url in urls {
                    assert!(
                        !url.to_ascii_lowercase().contains("yahoo"),
                        "{} の URL に yahoo が混入: {url}",
                        source.as_str()
                    );
                    assert!(!is_forbidden_url(&url), "禁止ホスト: {url}");
                }
            }
        }
    }

    #[test]
    fn forbidden_hosts_are_rejected() {
        assert!(is_forbidden_url(
            "https://query1.finance.yahoo.com/v8/finance/chart/AAPL"
        ));
        assert!(is_forbidden_url(
            "https://finance.yahoo.com/quote/AAPL/analysis"
        ));
        assert!(!is_forbidden_url("https://stockanalysis.com/stocks/aapl/"));
    }

    /// S1: 1000 回サンプルが全件 `[min,max]` 内、かつ全部同じ値ではない。
    #[test]
    fn draw_interval_ms_is_in_range_and_varies() {
        let mut rng = rand::rng();
        let draws: Vec<u64> = (0..1000)
            .map(|_| draw_interval_ms(3000, 15000, &mut rng))
            .collect();
        assert!(draws.iter().all(|&v| (3000..=15000).contains(&v)));
        let first = draws[0];
        assert!(draws.iter().any(|&v| v != first), "全部同じ値になっている");
    }

    #[test]
    fn draw_interval_ms_handles_equal_or_inverted_bounds() {
        let mut rng = rand::rng();
        assert_eq!(draw_interval_ms(500, 500, &mut rng), 500);
        assert_eq!(draw_interval_ms(900, 100, &mut rng), 900);
    }

    /// `browser_sources=[]` なら全部 reqwest 経路（`is_browser_source` が false）。
    #[test]
    fn empty_browser_sources_disables_browser() {
        let cfg = crate::config::ExpectationsCfg {
            browser_sources: Vec::new(),
            ..crate::config::ExpectationsCfg::default()
        };
        let browser = BrowserConfig::from_cfg(&cfg);
        for source in ALL_SOURCES {
            assert!(!browser.is_browser_source(source));
        }
    }

    #[test]
    fn browser_config_maps_default_sources() {
        let browser = BrowserConfig::from_cfg(&crate::config::ExpectationsCfg::default());
        assert!(browser.is_browser_source(Source::Zacks));
        assert!(browser.is_browser_source(Source::NasdaqEarningsForecast));
        assert!(browser.is_browser_source(Source::NasdaqEstimateMomentum));
        assert!(!browser.is_browser_source(Source::StockAnalysis));
    }
}
