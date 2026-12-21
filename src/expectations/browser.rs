//! headed ブラウザ（Xvfb + Chromium）で日次ソースを取得する。
//!
//! 2026-12-06 以降 Zacks は Incapsula の JS チャレンジ（HTTP 200・約 212B）/
//! HTTP 403、Nasdaq API は本文が返らない状態になった。**headless でも
//! curl / reqwest でも失敗し、headed Chromium（Xvfb）だけが通る**（duet3 実測）。
//!
//! 設計（`thoughts/2026-12-21-headed-browser-fetch/04-plan.md` の決裁事項）:
//! - D1: duet3 の headed Chromium を子プロセス起動し、CDP（WebSocket）で操作する。
//!   Playwright は入れない（duet3 に無い）。
//! - D3: セッションは tick ごとに 1 個を遅延起動し、tick 終了時に必ず停止する。
//! - D4: 画像・動画・フォント・既知の広告ドメインを `Network.setBlockedURLs` で遮断。
//! - D8: コンテンツ条件が揃うまでポーリング（最大 `nav_timeout`）→ さらに
//!   `settle_min..max` の一様乱数待機 → 抽出。
//!
//! 抽出は Zacks = `document.documentElement.outerHTML`、Nasdaq =
//! `document.body.innerText`。返す body は既存の `process_fetched` にそのまま流す
//! （D7。パーサ変更ゼロ）。
//!
//! レビュー指摘への対応（2026-12-21）:
//! - **タイムアウト**: `fetch` 全体を [`fetch_timeout`]（`nav_timeout` + settle 上限 +
//!   余裕）で包み、`call` の送信〜応答待ちも残り時間で打ち切る。開いた
//!   `Page.javascriptDialogOpening` は `Page.handleJavaScriptDialog` で閉じる。
//!   ハングは `Err` になり、当該ユニットは failed になる。
//! - **新文書の紐付け**: `Page.navigate` の `frameId` / `loaderId` を使い、
//!   `Network.responseReceived` はメインフレームかつ期待 `loaderId` のものだけ採用。
//!   ready 評価は `Page.frameNavigated` と `location.href` の一致で新文書の
//!   コミットを確かめてから行う。同一 source を 2 回連続取得するテストで、
//!   前銘柄の body を使わないことを確認する。
//! - **プロセス漏れ**: 子プロセスは `kill_on_drop(true)`、失敗経路では `start_kill`。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::expectations::live::{BrowserConfig, Source};

/// CDP の WebSocket。`Page.enable` 等を送る対象。
type CdpStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 画像・メディア・フォント・計測系・既知の広告ドメインを遮断する（D4）。
///
/// `Network.setBlockedURLs` のパターンは部分一致（`*` ワイルドカード）。
/// 広告 iframe が主なメモリ要因（実測ピーク +約 400MB）なので、そこを削る。
/// ブロックでページが壊れたら（コンテンツ条件が揃わない）パターンを減らす。
const BLOCKED_URL_PATTERNS: &[&str] = &[
    // メディア・フォント（本文抽出に不要）
    "*.png",
    "*.jpg",
    "*.jpeg",
    "*.gif",
    "*.webp",
    "*.svg",
    "*.ico",
    "*.mp4",
    "*.webm",
    "*.woff",
    "*.woff2",
    "*.ttf",
    "*.otf",
    "*.eot",
    // 計測・広告
    "*doubleclick.net*",
    "*googlesyndication.com*",
    "*googletagservices.com*",
    "*google-analytics.com*",
    "*googletagmanager.com*",
    "*adservice.google.com*",
    "*amazon-adsystem.com*",
    "*adsrvr.org*",
    "*criteo.com*",
    "*taboola.com*",
    "*outbrain.com*",
    "*pubmatic.com*",
    "*rubiconproject.com*",
    "*casalemedia.com*",
    "*serving-sys.com*",
    "*demdex.net*",
    "*scorecardresearch.com*",
    "*quantserve.com*",
    "*omtrdc.net*",
    "*2o7.net*",
    "*facebook.net*",
    "*hotjar.com*",
];

/// `fetch` 全体の上限。`nav_timeout` + settle の上限 + 余裕（5 秒）。
///
/// ページ条件待ちらは `nav_timeout`、settle は `settle_max_ms`、抽出は数秒なので、
/// その合計に余裕を足した時間で必ず終わる。
pub fn fetch_timeout(cfg: &BrowserConfig) -> Duration {
    cfg.nav_timeout + Duration::from_millis(cfg.settle_max_ms) + Duration::from_secs(5)
}

/// ページ条件が揃ったかを判定する JS。`true` を返すまでポーリングする。
///
/// **新しい文書の DOM に対して評価すること**（`navigate` が新文書のコミットと
/// `location.href` 一致を確かめてから呼ぶ）。古いページの表を見て誤判定しない。
fn ready_expression(source: Source) -> &'static str {
    match source {
        Source::Zacks => "document.querySelectorAll('table').length > 0",
        Source::NasdaqEarningsForecast | Source::NasdaqEstimateMomentum => {
            "(document.body ? document.body.innerText : '').trimStart().startsWith('{')"
        }
        // ブラウザ経路は Zacks / Nasdaq 専用。stockanalysis が来たら表が揃うまで待つ。
        Source::StockAnalysis => "document.querySelectorAll('table').length > 0",
    }
}

/// 抽出式。D7: Zacks は outerHTML、Nasdaq は innerText。
fn extract_expression(source: Source) -> &'static str {
    match source {
        Source::Zacks | Source::StockAnalysis => "document.documentElement.outerHTML",
        Source::NasdaqEarningsForecast | Source::NasdaqEstimateMomentum => {
            "document.body.innerText"
        }
    }
}

/// 1 ページ分の取得結果。`live::Fetched` に詰め替えて返す。
pub struct Page {
    pub http_status: u16,
    pub body: String,
}

/// `Page.navigate` の戻りから取る、新文書の識別子。
///
/// `Network.responseReceived` の `loaderId` と `Page.frameNavigated` の
/// `frame.id` / `loaderId` を照合するのに使う。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ExpectedDocument {
    frame_id: Option<String>,
    loader_id: Option<String>,
}

impl ExpectedDocument {
    fn from_navigate(nav: &Value) -> Self {
        Self {
            frame_id: nav
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            loader_id: nav
                .get("loaderId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    /// `loaderId` が一致するか。期待側に無ければ（古い CDP）照合しない。
    fn loader_matches(&self, loader_id: Option<&str>) -> bool {
        match self.loader_id.as_deref() {
            Some(expected) => loader_id == Some(expected),
            None => true,
        }
    }

    /// `frameId` が一致するか。期待側に無ければ照合しない。
    fn frame_matches(&self, frame_id: Option<&str>) -> bool {
        match self.frame_id.as_deref() {
            Some(expected) => frame_id == Some(expected),
            None => true,
        }
    }
}

/// 1 イベントから「新文書の status」「新文書のコミット」を拾った結果。
#[derive(Debug, Default, PartialEq, Eq)]
struct EventSeen {
    status: Option<u16>,
    committed: bool,
}

/// イベント 1 個を見る。新文書に紐づくものだけを拾う。
fn observe_event(event: &Value, target: &ExpectedDocument) -> EventSeen {
    EventSeen {
        status: document_status_of(event, target),
        committed: is_main_frame_commit(event, target),
    }
}

/// イベント列から最後の status とコミット有無を取り出す（取り出したら全部捨てる）。
fn drain_events(events: &mut Vec<Value>, target: &ExpectedDocument) -> EventSeen {
    let mut seen = EventSeen::default();
    for event in events.iter() {
        let found = observe_event(event, target);
        if found.status.is_some() {
            seen.status = found.status;
        }
        if found.committed {
            seen.committed = true;
        }
    }
    events.clear();
    seen
}

/// `Network.responseReceived` が **メインフレームかつ期待 loaderId** の
/// Document 応答なら HTTP status を返す。
///
/// サブフレーム（広告 iframe 等）や、前の文書・リダイレクト途中の loaderId の
/// 応答は採用しない。
fn document_status_of(event: &Value, target: &ExpectedDocument) -> Option<u16> {
    if event.get("method").and_then(Value::as_str) != Some("Network.responseReceived") {
        return None;
    }
    if event.pointer("/params/type").and_then(Value::as_str) != Some("Document") {
        return None;
    }
    // メインフレームの Document だけ（サブフレームの responseReceived は type=Document
    // でも frameId が違う）。
    let frame_id = event.pointer("/params/frameId").and_then(Value::as_str);
    if !target.frame_matches(frame_id) {
        return None;
    }
    let loader_id = event.pointer("/params/loaderId").and_then(Value::as_str);
    if !target.loader_matches(loader_id) {
        return None;
    }
    event
        .pointer("/params/response/status")
        .and_then(Value::as_u64)
        .map(|code| code as u16)
}

/// `Page.frameNavigated` が期待するメインフレームの新文書コミットなら `true`。
fn is_main_frame_commit(event: &Value, target: &ExpectedDocument) -> bool {
    if event.get("method").and_then(Value::as_str) != Some("Page.frameNavigated") {
        return false;
    }
    // frameNavigated の `frame.parentId` が無いものがメインフレーム。
    let frame = match event.pointer("/params/frame") {
        Some(frame) => frame,
        None => return false,
    };
    if frame.get("parentId").is_some() {
        return false;
    }
    let frame_id = frame.get("id").and_then(Value::as_str);
    if !target.frame_matches(frame_id) {
        return false;
    }
    let loader_id = frame.get("loaderId").and_then(Value::as_str);
    target.loader_matches(loader_id)
}

/// `Page.javascriptDialogOpening` なら `true`（`call` が `Page.handleJavaScriptDialog`
/// で閉じる）。Incapsula のチャレンジが `alert()` 相当を出す環境で待ちを詰まらせない。
fn handle_dialog(event: &Value) -> bool {
    event.get("method").and_then(Value::as_str) == Some("Page.javascriptDialogOpening")
}

/// heading ブラウザの 1 セッション（Xvfb + Chromium + CDP WebSocket）。
///
/// `.start()` で起動し、`Drop` で必ず後片付けする（D3）。
pub struct BrowserSession {
    /// 自分が起動した Xvfb（他者が起動済みなら `None`）。
    xvfb: Option<Child>,
    chromium: Option<Child>,
    cdp: Option<CdpStream>,
    /// 一時プロフィールのディレクトリ（`data/expectations/.browser/<pid>`）。
    profile_dir: Option<PathBuf>,
    next_id: u64,
    /// `call` の待ちの間に届いたイベント（`navigate` が `responseReceived` を拾う）。
    /// 応答を待つループでイベントを捨てないためのバッファ。
    pending_events: Vec<Value>,
    /// `fetch` 全体（navigate + ready 待ち + settle + extract）の上限。
    fetch_timeout: Duration,
    /// ページ条件が揃うまでの最大待ち。
    nav_timeout: Duration,
    settle_min_ms: u64,
    settle_max_ms: u64,
    /// 1 回の `fetch` の計測（`eprintln!` 用に返す）。
    last_elapsed: Option<Duration>,
}

impl BrowserSession {
    /// Xvfb（必要なら）と Chromium を起動し、CDP に接続してドメインを有効化する。
    pub async fn start(cfg: &BrowserConfig) -> Result<Self> {
        let display_number = parse_display_number(&cfg.display)
            .with_context(|| format!("browser_display が不正: {}", cfg.display))?;
        let x11_socket = PathBuf::from(format!("/tmp/.X11-unix/X{display_number}"));
        // ソケットファイルは残骸のこともある（Xvfb が落ちると残る）。
        // `connect` できて初めて「誰かが起動済み」とみなす。
        let xvfb = if x11_socket.exists() && unix_socket_alive(&x11_socket) {
            None
        } else {
            Some(spawn_xvfb(&cfg.display).await?)
        };

        let data_dir = Path::new(&cfg.raw_dir)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let profile_dir = data_dir
            .join(".browser")
            .join(format!("profile-{}", std::process::id()));
        if profile_dir.exists() {
            std::fs::remove_dir_all(&profile_dir)
                .with_context(|| format!("clean {}", profile_dir.display()))?;
        }
        std::fs::create_dir_all(&profile_dir)
            .with_context(|| format!("create {}", profile_dir.display()))?;

        let mut session = Self {
            xvfb,
            chromium: None,
            cdp: None,
            profile_dir: Some(profile_dir.clone()),
            next_id: 0,
            pending_events: Vec::new(),
            fetch_timeout: fetch_timeout(cfg),
            nav_timeout: cfg.nav_timeout,
            settle_min_ms: cfg.settle_min_ms,
            settle_max_ms: cfg.settle_max_ms,
            last_elapsed: None,
        };

        let (port, chromium) = match spawn_chromium(&cfg.chromium, &cfg.display, &profile_dir).await
        {
            Ok(spawned) => spawned,
            Err(error) => {
                // 失敗経路でも、ここまでで起動した Xvfb を残さない。
                session.kill_processes();
                return Err(error);
            }
        };
        session.chromium = Some(chromium);
        let ws_url = match page_target_ws(port).await {
            Ok(ws_url) => ws_url,
            Err(error) => {
                session.kill_processes();
                return Err(error);
            }
        };
        match connect_cdp(&ws_url).await {
            Ok(cdp) => session.cdp = Some(cdp),
            Err(error) => {
                session.kill_processes();
                return Err(error);
            }
        }
        // Page / Network / Runtime を有効化してから遮断リストを設定する。
        // 起動時にも `call` を使うので、初期化は 15 秒で打ち切る。
        let setup_timeout = Duration::from_secs(15);
        let setup = tokio::time::timeout(setup_timeout, async {
            let deadline = Instant::now() + setup_timeout;
            session
                .call("Page.enable", json!({}), deadline)
                .await
                .context("Page.enable")?;
            session
                .call("Network.enable", json!({}), deadline)
                .await
                .context("Network.enable")?;
            session
                .call("Runtime.enable", json!({}), deadline)
                .await
                .context("Runtime.enable")?;
            session
                .call(
                    "Network.setBlockedURLs",
                    json!({ "urls": BLOCKED_URL_PATTERNS }),
                    deadline,
                )
                .await
                .context("Network.setBlockedURLs")?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .map_err(|_| anyhow::anyhow!("CDP の初期化が {setup_timeout:?} 以内に終わらない"));
        match setup {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                session.kill_processes();
                return Err(error);
            }
            Err(error) => {
                session.kill_processes();
                return Err(error);
            }
        }
        Ok(session)
    }

    /// 1 ページ取得する。`http_status` は新文書（メインフレーム・期待 loaderId）の
    /// `Network.responseReceived` のもの。
    ///
    /// **全体を `fetch_timeout`（nav_timeout + settle 上限 + 余裕）で打ち切る。**
    /// ハングしたら `Err` を返す（tick 側は当該ユニットを failed にする）。
    pub async fn fetch(&mut self, source: Source, url: &str) -> Result<Page> {
        let started = Instant::now();
        let deadline = started + self.fetch_timeout;
        let page = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.fetch_inner(source, url, deadline),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "browser fetch が {:?} 以内に終わらない: {url}",
                self.fetch_timeout
            )
        })??;
        self.last_elapsed = Some(started.elapsed());
        Ok(page)
    }

    /// `fetch` の中身。`deadline` を `call` へ渡して、各 CDP 呼び出しを残り時間で切る。
    async fn fetch_inner(&mut self, source: Source, url: &str, deadline: Instant) -> Result<Page> {
        let status = self
            .navigate(source, url, deadline)
            .await
            .with_context(|| format!("browser fetch {url}"))?;
        let body = self.extract(source, deadline).await?;
        Ok(Page {
            http_status: status,
            body,
        })
    }

    /// `navigate` して DOM の条件が揃うまで待つ。`http_status` を返す。
    ///
    /// 読み込み条件・status は **新しいメインフレーム文書に紐づける**:
    /// - `Page.navigate` の戻りから `frameId` / `loaderId` を取得し、
    ///   `Network.responseReceived` はメインフレームかつ期待 `loaderId` のものだけ採用する。
    /// - `ready` の評価は、その新文書がコミットされて DOM が差し替わったことを
    ///   `Page.frameNavigated`（期待 frameId + loaderId、親なし）と `location.href` の
    ///   一致で確かめてから行う。前銘柄の表が残っていても誤って成立しない。
    async fn navigate(&mut self, source: Source, url: &str, deadline: Instant) -> Result<u16> {
        // 前のページのイベントを捨ててから navigate する（古い Document の status を
        // 拾わないため）。
        self.pending_events.clear();
        let nav = self
            .call("Page.navigate", json!({ "url": url }), deadline)
            .await
            .context("Page.navigate")?;
        if let Some(error) = nav.get("errorText").and_then(Value::as_str)
            && !error.is_empty()
        {
            anyhow::bail!("Page.navigate error: {error}");
        }
        if let Some(error) = nav.get("error") {
            anyhow::bail!("Page.navigate がエラーを返した: {error}");
        }
        let target = ExpectedDocument::from_navigate(&nav);
        if target.frame_id.is_none() && target.loader_id.is_none() {
            anyhow::bail!("Page.navigate の戻りに frameId / loaderId が無い: {nav}");
        }
        let mut status: Option<u16> = None;
        let mut committed = false;
        // 最初に溜まっているイベント（Page.navigate の待ち中に届いた分）は下のループで拾う。
        let nav_deadline = Instant::now() + self.nav_timeout;
        let ready = ready_expression(source);

        loop {
            // `pending_events` と新着イベントから、新文書の status とコミットを拾う。
            let drained = drain_events(&mut self.pending_events, &target);
            if let Some(code) = drained.status {
                status = Some(code);
            }
            if drained.committed {
                committed = true;
            }
            while let Some(event) = self.poll_event(Duration::from_millis(0), deadline).await? {
                let seen = observe_event(&event, &target);
                if let Some(code) = seen.status {
                    status = Some(code);
                }
                if seen.committed {
                    committed = true;
                }
            }
            if status.is_some() && committed {
                // 新文書がコミット済みで、Document の status も来た。
                // `ready` は新文書の DOM に対して評価する（古い DOM の表を見ない）。
                let href = self
                    .evaluate("location.href", deadline)
                    .await
                    .context("evaluate location.href")?;
                if href.as_str() != Some(url) {
                    // まだ前のページを見ている（新文書のコミットが反映される前）。
                    if Instant::now() >= nav_deadline {
                        anyhow::bail!("新文書の URL が一致しない: {href:?}（期待 {url}）");
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let value = self
                    .evaluate(ready, deadline)
                    .await
                    .context("evaluate ready condition")?;
                if value.as_bool() == Some(true) {
                    break;
                }
            }
            if Instant::now() >= nav_deadline {
                anyhow::bail!(
                    "条件が {:?} 秒以内に揃わない（http_status={status:?} / committed={committed}）",
                    self.nav_timeout.as_secs(),
                );
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }

        // D8: 条件成立後、さらに一様乱数で待つ。
        let settle = crate::expectations::live::draw_interval_ms(
            self.settle_min_ms,
            self.settle_max_ms,
            &mut rand::rng(),
        );
        self.settle(settle, deadline).await;
        // 条件成立〜settle の間に別ページへ移動していないことを確かめてから抽出する。
        let current = self
            .evaluate("location.href", deadline)
            .await
            .context("evaluate location.href")?;
        if current.as_str() != Some(url) {
            anyhow::bail!("抽出前に別のページへ移動した: {current:?}（期待 {url}）");
        }
        Ok(status.unwrap_or(0))
    }

    /// settle の乱数待ち。`deadline` を超えそうなら残り時間だけ待つ（上限超過は
    /// `fetch` 側の `timeout_at` が打ち切る）。
    async fn settle(&mut self, settle_ms: u64, deadline: Instant) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let wait = Duration::from_millis(settle_ms).min(deadline - now);
        tokio::time::sleep(wait).await;
    }

    async fn extract(&mut self, source: Source, deadline: Instant) -> Result<String> {
        let value = self
            .evaluate(extract_expression(source), deadline)
            .await
            .context("extract body")?;
        match value {
            Value::String(text) => Ok(text),
            other => anyhow::bail!("extract の戻り値が文字列でない: {other}"),
        }
    }

    /// `Runtime.evaluate` して `result.value` を返す。
    async fn evaluate(&mut self, expression: &str, deadline: Instant) -> Result<Value> {
        let response = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
                deadline,
            )
            .await?;
        if let Some(exception) = response.get("exceptionDetails") {
            anyhow::bail!("evaluate 例外: {exception}");
        }
        Ok(response
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// CDP メソッドを 1 つ呼ぶ。応答の `result` を返す。
    ///
    /// イベントは飛ばし、`id` が一致する応答だけを待つ。イベントは
    /// `poll_event` が拾う（`navigate` は `responseReceived` を観測する）。
    ///
    /// **送信〜応答待ちを `deadline` の残り時間で打ち切る。** 送信中も待ち受け中も
    /// 同じ `deadline` を使うので、応答が来ないまま無限に待つことはない。
    /// `Page.javascriptDialogOpening` が来たら `Page.handleJavaScriptDialog` で閉じる。
    async fn call(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        let id = self.next_id + 1;
        self.next_id = id;
        let request = json!({ "id": id, "method": method, "params": params });
        {
            let cdp = self.cdp.as_mut().context("CDP が未接続")?;
            let remaining = remaining(deadline);
            tokio::time::timeout(
                remaining,
                cdp.send(Message::Text(request.to_string().into())),
            )
            .await
            .map_err(|_| anyhow::anyhow!("send {method} がタイムアウト"))?
            .with_context(|| format!("send {method}"))?;
        }
        loop {
            let message = {
                let cdp = self.cdp.as_mut().context("CDP が未接続")?;
                tokio::time::timeout(remaining_time(deadline), cdp.next())
                    .await
                    .map_err(|_| anyhow::anyhow!("CDP {method} の応答がタイムアウト"))?
                    .context("CDP WebSocket が閉じた")?
                    .context("CDP WebSocket 読み取り")?
            };
            let text = match message {
                Message::Text(text) => text.to_string(),
                Message::Close(frame) => anyhow::bail!("CDP が閉じた: {frame:?}"),
                Message::Ping(payload) => {
                    if let Some(cdp) = self.cdp.as_mut() {
                        let _ = tokio::time::timeout(
                            remaining_time(deadline),
                            cdp.send(Message::Pong(payload)),
                        )
                        .await;
                    }
                    continue;
                }
                _ => continue,
            };
            let value: Value = serde_json::from_str(&text).context("CDP JSON")?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    anyhow::bail!("CDP {method} error: {error}");
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            if handle_dialog(&value) {
                // ダイアログを閉じる。応答は次のループで `id` 不一致として読み飛ばす。
                let dialog_id = self.next_id + 1;
                self.next_id = dialog_id;
                let frame = value.pointer("/params/frameId").and_then(Value::as_str);
                let dialog_params = match frame {
                    Some(frame) => json!({ "accept": true, "frameId": frame }),
                    None => json!({ "accept": true }),
                };
                let payload = json!({
                    "id": dialog_id,
                    "method": "Page.handleJavaScriptDialog",
                    "params": dialog_params,
                });
                if let Some(cdp) = self.cdp.as_mut() {
                    let _ = tokio::time::timeout(
                        remaining_time(deadline),
                        cdp.send(Message::Text(payload.to_string().into())),
                    )
                    .await;
                }
                continue;
            }
            // id の無いイベントは後で `navigate` が拾えるよう溜めておく。
            // 溜めすぎないよう上限を設ける（古いものから捨てる）。
            if value.get("id").is_none() {
                self.pending_events.push(value);
                if self.pending_events.len() > 512 {
                    self.pending_events.remove(0);
                }
            }
        }
    }

    /// イベントが届いていれば 1 つ返す。無ければ `wait` だけ待って `None`。
    /// `deadline` も過ぎたら `None`（`call` が残り時間で打ち切る）。
    async fn poll_event(&mut self, wait: Duration, deadline: Instant) -> Result<Option<Value>> {
        let Some(cdp) = self.cdp.as_mut() else {
            return Ok(None);
        };
        let wait = wait.min(remaining_time(deadline));
        let timeout = tokio::time::sleep(wait);
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                _ = &mut timeout => return Ok(None),
                message = cdp.next() => {
                    let Some(message) = message else { return Ok(None) };
                    let message = message.context("CDP WebSocket 読み取り")?;
                    match message {
                        Message::Text(text) => {
                            let value: Value = serde_json::from_str(text.as_ref()).context("CDP JSON")?;
                            if value.get("id").is_none() {
                                return Ok(Some(value));
                            }
                            // id 付きの応答は `call` が待っている。ここでは捨てる。
                        }
                        Message::Close(_) => return Ok(None),
                        _ => {}
                    }
                }
            }
        }
    }

    /// 子プロセスを即座に止める（起動失敗・早期 return の経路用）。
    /// `Drop` と同じだが、失敗経路で明示的に呼ぶためのもの。
    fn kill_processes(&mut self) {
        if let Some(chromium) = self.chromium.as_mut() {
            let _ = chromium.start_kill();
        }
        if let Some(xvfb) = self.xvfb.as_mut() {
            let _ = xvfb.start_kill();
        }
        if let Some(dir) = self.profile_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// CDP で `Browser.close` を送り、Chromium の終了を待つ（非同期）。
    /// 通常は `Fetcher::shutdown` から呼ぶ。
    pub async fn close(&mut self) {
        if let Some(mut cdp) = self.cdp.take() {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                cdp.send(Message::Text(
                    json!({ "id": 0, "method": "Browser.close" })
                        .to_string()
                        .into(),
                )),
            )
            .await;
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(Ok(_)) = cdp.next().await {}
            })
            .await;
        }
        if let Some(chromium) = self.chromium.as_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(3), chromium.wait()).await;
            let _ = chromium.start_kill();
        }
        if let Some(xvfb) = self.xvfb.as_mut() {
            // SIGTERM で止める（Xvfb は受け取るとソケットファイルを掃除する）。
            if let Some(pid) = xvfb.id() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), xvfb.wait()).await;
            let _ = xvfb.start_kill();
        }
        if let Some(dir) = self.profile_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// 直近の `fetch` の所要時間。
    #[cfg(test)]
    pub fn last_elapsed(&self) -> Option<Duration> {
        self.last_elapsed
    }
}

impl Drop for BrowserSession {
    /// 同期の `Drop`。`close()` を呼ばずに落ちた経路（起動失敗・早期 return）の保険として
    /// プロセスを kill し、プロフィールを消す。通常は `close().await` が先に走る。
    fn drop(&mut self) {
        self.kill_processes();
    }
}

/// `deadline` までの残り時間。0 なら `Duration::ZERO`（timeout は即時）。
fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// `remaining` の別名（呼び出し箇所の読みやすさ用）。
fn remaining_time(deadline: Instant) -> Duration {
    remaining(deadline)
}

/// `:98` → `98`。`98` だけでも許す。
fn parse_display_number(display: &str) -> Result<u32> {
    let trimmed = display.trim().trim_start_matches(':');
    trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .parse::<u32>()
        .with_context(|| format!("display number: {display}"))
}

/// unix ソケットに接続できるか（残骸のソケットファイルと生きている Xvfb を区別する）。
fn unix_socket_alive(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

async fn spawn_xvfb(display: &str) -> Result<Child> {
    // 残骸のソケットがあれば消してから起動する（Xvfb は既存ファイルがあると失敗する）。
    if let Ok(number) = parse_display_number(display) {
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        if socket.exists() && !unix_socket_alive(&socket) {
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_file(format!("/tmp/.X{number}-lock"));
        }
    }
    let mut child = Command::new("Xvfb")
        .arg(display)
        .args(["-screen", "0", "1280x720x24", "-nolisten", "tcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawn Xvfb")?;
    // X ソケットが出来るまで少し待つ。
    let socket = format!(
        "/tmp/.X11-unix/X{}",
        parse_display_number(display).unwrap_or(98)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if Path::new(&socket).exists() && unix_socket_alive(Path::new(&socket)) {
            return Ok(child);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // 起動したのにソケットが来ない: 子プロセスを残さずに Err。
    let _ = child.start_kill();
    anyhow::bail!("Xvfb が起動しない（{socket} が無い）");
}

async fn spawn_chromium(chromium: &str, display: &str, profile_dir: &Path) -> Result<(u16, Child)> {
    let mut child = Command::new(chromium)
        .env("DISPLAY", display)
        .args([
            "--no-sandbox",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-search-engine-choice-screen",
            "--disable-dev-shm-usage",
            // プラン指定のフラグ（D4/D1 のネットワーク・拡張機能の抑制）。
            "--disable-background-networking",
            "--disable-sync",
            "--disable-extensions",
            // Chrome 153（dev）では未指定だと `navigator.webdriver` を見て
            // Incapsula がブロックページを返した。自動操作の痕跡を消す。
            "--disable-blink-features=AutomationControlled",
            "--window-size=1280,720",
            "--remote-debugging-port=0",
        ])
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawn {chromium}"))?;

    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            let _ = child.start_kill();
            anyhow::bail!("chromium stderr が取れない");
        }
    };
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    let port = loop {
        if Instant::now() >= deadline {
            let _ = child.start_kill();
            anyhow::bail!("Chromium の DevTools 行が 15 秒以内に来ない");
        }
        line.clear();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let read = tokio::time::timeout(remaining, reader.read_line(&mut line)).await;
        let read = match read {
            Ok(read) => read.context("chromium stderr read"),
            Err(_) => {
                let _ = child.start_kill();
                anyhow::bail!("Chromium の DevTools 行が 15 秒以内に来ない");
            }
        };
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                let _ = child.start_kill();
                return Err(error);
            }
        };
        if read == 0 {
            let _ = child.start_kill();
            anyhow::bail!("Chromium が DevTools 行を出さずに終了した");
        }
        if let Some(port) = parse_devtools_port(&line) {
            break port;
        }
    };
    // 残りの stderr は読み捨てる（パイプ詰まりを防ぐ）。
    tokio::spawn(async move {
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink).await;
    });
    Ok((port, child))
}

/// `DevTools listening on ws://127.0.0.1:<port>/devtools/browser/<id>` から port を取る。
pub fn parse_devtools_port(line: &str) -> Option<u16> {
    let marker = "DevTools listening on ws://";
    let start = line.find(marker)? + marker.len();
    let rest = &line[start..];
    let host_port = rest.split('/').next()?;
    let (_, port) = host_port.rsplit_once(':')?;
    port.trim().parse::<u16>().ok()
}

/// `GET http://127.0.0.1:<port>/json/list` から page target の WebSocket URL を取る。
async fn page_target_ws(port: u16) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}/json/list");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let attempt: Result<String> = async {
            let response = tokio::time::timeout(Duration::from_secs(5), reqwest::get(&url))
                .await
                .map_err(|_| anyhow::anyhow!("/json/list がタイムアウト"))??;
            let value: Value = response.json().await?;
            pick_page_ws(&value).ok_or_else(|| anyhow::anyhow!("page target が無い: {value}"))
        }
        .await;
        match attempt {
            Ok(ws) => return Ok(ws),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(150)).await,
        }
    }
}

/// `/json/list` の JSON から `type == "page"` の `webSocketDebuggerUrl` を選ぶ。
pub fn pick_page_ws(value: &Value) -> Option<String> {
    let list = value.as_array()?;
    list.iter()
        .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .filter_map(|target| target.get("webSocketDebuggerUrl").and_then(Value::as_str))
        .map(str::to_owned)
        .next()
}

async fn connect_cdp(ws_url: &str) -> Result<CdpStream> {
    let (stream, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .map_err(|_| anyhow::anyhow!("CDP 接続がタイムアウト: {ws_url}"))?
    .with_context(|| format!("connect CDP {ws_url}"))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devtools_port_from_log_line() {
        let line = "[123:456:0101/000000.000000:ERROR] DevTools listening on ws://127.0.0.1:43210/devtools/browser/abc-def\n";
        assert_eq!(parse_devtools_port(line), Some(43210));
        let other = "ERROR:something else";
        assert_eq!(parse_devtools_port(other), None);
    }

    #[test]
    fn picks_page_target_ws() {
        let value = json!([
            {"type": "background_page", "webSocketDebuggerUrl": "ws://bg"},
            {"type": "page", "webSocketDebuggerUrl": "ws://page"},
        ]);
        assert_eq!(pick_page_ws(&value).as_deref(), Some("ws://page"));
        let empty = json!([]);
        assert_eq!(pick_page_ws(&empty), None);
    }

    #[test]
    fn display_number_accepts_colon_prefix() {
        assert_eq!(parse_display_number(":98").unwrap(), 98);
        assert_eq!(parse_display_number("98").unwrap(), 98);
        assert!(parse_display_number("abc").is_err());
    }

    fn target(loader_id: &str, frame_id: &str) -> ExpectedDocument {
        ExpectedDocument {
            frame_id: Some(frame_id.to_owned()),
            loader_id: Some(loader_id.to_owned()),
        }
    }

    /// メインフレームかつ期待 loaderId の responseReceived だけを status として採用する。
    #[test]
    fn document_status_requires_main_frame_and_expected_loader() {
        let t = target("L2", "F1");
        let ok = json!({
            "method": "Network.responseReceived",
            "params": {
                "type": "Document",
                "frameId": "F1",
                "loaderId": "L2",
                "response": { "status": 200 },
            }
        });
        assert_eq!(document_status_of(&ok, &t), Some(200));

        // 前の文書の loaderId（別の文書の応答）
        let stale = json!({
            "method": "Network.responseReceived",
            "params": {
                "type": "Document",
                "frameId": "F1",
                "loaderId": "L1",
                "response": { "status": 403 },
            }
        });
        assert_eq!(
            document_status_of(&stale, &t),
            None,
            "古い loaderId を採用してはいけない"
        );

        // サブフレームの Document
        let subframe = json!({
            "method": "Network.responseReceived",
            "params": {
                "type": "Document",
                "frameId": "F9",
                "loaderId": "L2",
                "response": { "status": 500 },
            }
        });
        assert_eq!(
            document_status_of(&subframe, &t),
            None,
            "サブフレームを採用してはいけない"
        );

        // type が Document でない（XHR 等）
        let script = json!({
            "method": "Network.responseReceived",
            "params": {
                "type": "Script",
                "frameId": "F1",
                "loaderId": "L2",
                "response": { "status": 200 },
            }
        });
        assert_eq!(document_status_of(&script, &t), None);
    }

    /// Page.frameNavigated はメインフレーム + 期待 frameId + 期待 loaderId のときだけコミット。
    #[test]
    fn frame_commit_requires_main_frame_and_expected_ids() {
        let t = target("L2", "F1");
        let main = json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "loaderId": "L2" } }
        });
        assert!(is_main_frame_commit(&main, &t));

        let sub = json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "loaderId": "L2", "parentId": "F0" } }
        });
        assert!(
            !is_main_frame_commit(&sub, &t),
            "サブフレームはコミットとみなさない"
        );

        let old = json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "loaderId": "L1" } }
        });
        assert!(
            !is_main_frame_commit(&old, &t),
            "古い loaderId はコミットとみなさない"
        );

        let other = json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F7", "loaderId": "L2" } }
        });
        assert!(!is_main_frame_commit(&other, &t));
    }

    /// ダイアログイベントを検出する。
    #[test]
    fn dialog_opening_event_is_detected() {
        let dialog = json!({
            "method": "Page.javascriptDialogOpening",
            "params": { "message": "hi", "type": "alert" }
        });
        assert!(handle_dialog(&dialog));
        let other = json!({ "method": "Page.frameNavigated", "params": {} });
        assert!(!handle_dialog(&other));
    }

    /// 溜めたイベントから新文書のものだけを拾う。
    #[test]
    fn drain_events_picks_only_new_document_events() {
        let t = target("L2", "F1");
        let mut events = vec![
            json!({
                "method": "Network.responseReceived",
                "params": { "type": "Document", "frameId": "F1", "loaderId": "L1", "response": { "status": 403 } }
            }),
            json!({
                "method": "Page.frameNavigated",
                "params": { "frame": { "id": "F1", "loaderId": "L2" } }
            }),
            json!({
                "method": "Network.responseReceived",
                "params": { "type": "Document", "frameId": "F1", "loaderId": "L2", "response": { "status": 200 } }
            }),
        ];
        let seen = drain_events(&mut events, &t);
        assert_eq!(seen.status, Some(200));
        assert!(seen.committed);
        assert!(events.is_empty());

        // 期待 loaderId に一致しないイベントだけなら None。
        let mut only_stale = vec![json!({
            "method": "Network.responseReceived",
            "params": { "type": "Document", "frameId": "F1", "loaderId": "L1", "response": { "status": 403 } }
        })];
        let seen = drain_events(&mut only_stale, &t);
        assert_eq!(seen.status, None);
        assert!(!seen.committed);
    }

    /// fetch 全体の上限は nav_timeout + settle 上限 + 余裕。
    #[test]
    fn fetch_timeout_covers_nav_and_settle() {
        let cfg = BrowserConfig {
            sources: Default::default(),
            display: ":98".to_owned(),
            chromium: "/usr/bin/true".to_owned(),
            nav_timeout: Duration::from_secs(45),
            settle_min_ms: 300,
            settle_max_ms: 2500,
            raw_dir: PathBuf::from("/tmp"),
        };
        let timeout = fetch_timeout(&cfg);
        assert!(timeout >= Duration::from_secs(45) + Duration::from_millis(2500));
        assert!(
            timeout
                <= Duration::from_secs(45) + Duration::from_millis(2500) + Duration::from_secs(5)
        );
    }

    /// 実機テスト（dev、Xvfb + google-chrome）。`--ignored --nocapture` で実行する。
    ///
    /// `browser_chromium` は duet3 の既定 `/usr/bin/chromium`。dev は
    /// `/usr/bin/google-chrome` なので環境変数で上書きする（テスト内で既定を変えない）。
    #[ignore]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetches_zacks_and_nasdaq_with_headed_browser() -> Result<()> {
        use crate::expectations::parse_live;

        let _guard = lock_browser_test().await;
        let cfg = browser_test_cfg();

        let mut session = BrowserSession::start(&cfg).await?;

        // Zacks AAPL: parse_zacks が estimate_points を 1 件以上返す。
        let zacks = session
            .fetch(
                Source::Zacks,
                "https://www.zacks.com/stock/quote/AAPL/detailed-earning-estimates",
            )
            .await?;
        eprintln!(
            "zacks: status={} body_len={} elapsed={:?}",
            zacks.http_status,
            zacks.body.len(),
            session.last_elapsed()
        );
        let parsed = parse_live::parse_zacks(&zacks.body, "aapl", "2026-12-21")
            .context("parse_zacks on browser body")?;
        assert!(
            !parsed.estimate_points.is_empty(),
            "Zacks の estimate_points が 0 件"
        );

        // Nasdaq earnings-forecast: parse_nasdaq_earnings_forecast が通る。
        let nasdaq = session
            .fetch(
                Source::NasdaqEarningsForecast,
                "https://api.nasdaq.com/api/analyst/AAPL/earnings-forecast",
            )
            .await?;
        eprintln!(
            "nasdaq: status={} body_len={} elapsed={:?}",
            nasdaq.http_status,
            nasdaq.body.len(),
            session.last_elapsed()
        );
        parse_live::parse_nasdaq_earnings_forecast(&nasdaq.body, "aapl", "2026-12-21")
            .context("parse_nasdaq_earnings_forecast on browser body")?;

        // close 後に Chromium / Xvfb / 一時プロフィールが残らない。
        assert_cleanup(&mut session).await;
        Ok(())
    }

    /// 同一 source（Zacks）を 2 回連続で取得し、2 回目が前銘柄の body を使わずに
    /// 新しい銘柄の body を返すことを確かめる（レビュー指摘 2 の再発防止）。
    ///
    /// 1 回目の AAPL の表が DOM に残ったまま 2 回目の MSFT の `ready` が成立すると、
    /// MSFT のつもりで AAPL の body を読んでしまう。新文書のコミット + location.href
    /// 一致を確認してから評価することで防ぐ。
    #[ignore]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consecutive_fetches_of_same_source_use_new_document() -> Result<()> {
        let _guard = lock_browser_test().await;
        let cfg = browser_test_cfg();
        let mut session = BrowserSession::start(&cfg).await?;

        let aapl_url = "https://www.zacks.com/stock/quote/AAPL/detailed-earning-estimates";
        let msft_url = "https://www.zacks.com/stock/quote/MSFT/detailed-earning-estimates";
        let first = session.fetch(Source::Zacks, aapl_url).await?;
        eprintln!(
            "consecutive 1: status={} body_len={} elapsed={:?}",
            first.http_status,
            first.body.len(),
            session.last_elapsed()
        );
        let second = session.fetch(Source::Zacks, msft_url).await?;
        eprintln!(
            "consecutive 2: status={} body_len={} elapsed={:?}",
            second.http_status,
            second.body.len(),
            session.last_elapsed()
        );
        assert_ne!(
            first.body, second.body,
            "2 回目が 1 回目（AAPL）の body を使い回している"
        );
        // 2 回目は MSFT の文書を読んでいる。
        assert!(
            second.body.contains("MSFT"),
            "2 回目の body に MSFT が無い（前の文書を読んだ可能性）"
        );
        assert!(
            second.body.contains("Microsoft") || second.body.contains("MSFT: Microsoft"),
            "2 回目の body が MSFT のページに見えない"
        );
        let parsed =
            crate::expectations::parse_live::parse_zacks(&second.body, "msft", "2026-12-21")
                .context("parse_zacks on second body")?;
        assert!(
            !parsed.estimate_points.is_empty(),
            "2 回目（MSFT）の estimate_points が 0 件"
        );

        assert_cleanup(&mut session).await;
        Ok(())
    }

    fn browser_test_cfg() -> BrowserConfig {
        BrowserConfig {
            sources: crate::expectations::live::ALL_SOURCES.into_iter().collect(),
            display: std::env::var("ARTICLE_COLLECTOR_BROWSER_DISPLAY")
                .unwrap_or_else(|_| ":98".to_owned()),
            chromium: std::env::var("ARTICLE_COLLECTOR_BROWSER_CHROMIUM")
                .unwrap_or_else(|_| "/usr/bin/chromium".to_owned()),
            nav_timeout: Duration::from_secs(45),
            settle_min_ms: 300,
            settle_max_ms: 2500,
            raw_dir: std::env::temp_dir()
                .join("article-collector-tests/browser-raw")
                .to_string_lossy()
                .into_owned()
                .into(),
        }
    }

    /// close 後に Chromium / Xvfb / 一時プロフィールが残らないことを確認する。
    async fn assert_cleanup(session: &mut BrowserSession) {
        let chromium_pid = session.chromium.as_ref().and_then(|child| child.id());
        let xvfb_pid = session.xvfb.as_ref().and_then(|child| child.id());
        let profile = session.profile_dir.clone();
        session.close().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        if let Some(pid) = chromium_pid {
            assert!(
                !process_exists(pid),
                "close 後に Chromium (pid {pid}) が残っている"
            );
        }
        if let Some(pid) = xvfb_pid {
            assert!(
                !process_exists(pid),
                "close 後に Xvfb (pid {pid}) が残っている"
            );
        }
        if let Some(profile) = profile {
            assert!(
                !profile.exists(),
                "close 後に一時プロフィールが残っている: {}",
                profile.display()
            );
        }
    }

    fn process_exists(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// 実機テストは同じディスプレイ（:98）を共有する。並列実行すると片方の
    /// `close()` がもう片方の Xvfb を止めてしまうので、テスト内で直列化する。
    static BROWSER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// テストの `#[ignore]` 実行を直列化するロックを取る。
    async fn lock_browser_test() -> tokio::sync::MutexGuard<'static, ()> {
        BROWSER_TEST_LOCK.lock().await
    }
}
