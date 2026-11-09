//! 日次ソース（Zacks / Nasdaq / stockanalysis）のパーサ。
//!
//! 4 ソースとも **`as_of` は「今日」**。ページ内に「いつ時点の予想か」が
//! 無いため、取得日を観測日として記録する。`fiscal_period` は期末日
//! （`YYYY-MM-DD`）に変換する。`N/A` と `--` は `None` のまま残し、0 に潰さない。
//!
//! 語彙は `model::Metric` の 11 個だけ。ソースごとの差は `source` 列で持つ。

use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde::Deserialize;

use crate::expectations::live::Source;
use crate::expectations::model::{EstimatePoint, Metric, RevisionCount};

/// Nasdaq の改定件数は「直近 4 週」。Zacks の 30 日と同じ窓に混ぜないため
/// **28 日**として記録する（`revision_count.window_days` は 7/30/60/90 の
/// 語彙だが、28 は「4 週」を表す別の値として許容する。設計書 §2.1(b)）。
pub const NASDAQ_REVISION_WINDOW_DAYS: i64 = 28;

/// 1 ページ分の抽出結果。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedLive {
    pub estimate_points: Vec<EstimatePoint>,
    pub revision_counts: Vec<RevisionCount>,
}

pub fn parser_version(source: Source) -> &'static str {
    match source {
        Source::Zacks => "zacks-1",
        Source::NasdaqEarningsForecast => "nasdaq-ef-1",
        Source::NasdaqEstimateMomentum => "nasdaq-em-1",
        Source::StockAnalysis => "stockanalysis-1",
    }
}

/// 東証（`quote/tyo/{code}`）のパーサ版。通貨の解釈が変わるので別の版にする。
///
/// 東証は stockanalysis しか使わない（`live::TYO_SOURCES`）。他が来たら
/// パース自体が失敗するので、米国版を返しておく。
pub fn parser_version_tyo(source: Source) -> &'static str {
    match source {
        Source::StockAnalysis => "stockanalysis-jp-1",
        other => parser_version(other),
    }
}

/// `content_hash` 用の意味的指紋。
///
/// Zacks の HTML には広告・CSRF・Incapsula の nonce など取得ごとに変わる
/// 部分がある。**パース結果だけ**を比べれば「予想値が同じか」を正しく判定できる。
/// 行順に依存しないようソートしてから連結する。取得日（`as_of`）は
/// 呼び出し側で前置する（同じ内容でも日が変われば別の観測として残す）。
pub fn fingerprint(parsed: &ParsedLive) -> String {
    let mut lines = Vec::with_capacity(parsed.estimate_points.len() + parsed.revision_counts.len());
    for point in &parsed.estimate_points {
        lines.push(format!(
            "P|{}|{}|{}|{}|{}|{}|{}|{}",
            point.fiscal_period,
            point.period_type,
            point.metric.as_str(),
            point.lag_days,
            option_number(point.value),
            point.unit,
            point.currency.as_deref().unwrap_or(""),
            point
                .num_estimates
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_owned()),
        ));
    }
    for revision in &parsed.revision_counts {
        lines.push(format!(
            "R|{}|{}|{}|{}|{}",
            revision.fiscal_period,
            revision.period_type,
            revision.window_days,
            option_i64(revision.up_count),
            option_i64(revision.down_count),
        ));
    }
    lines.sort();
    lines.join("\n")
}

fn option_number(value: Option<f64>) -> String {
    value
        .map(|number| format!("{:016x}", number.to_bits()))
        .unwrap_or_else(|| "-".to_owned())
}

fn option_i64(value: Option<i64>) -> String {
    value
        .map(|number| number.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

/// ソースを選んでパースする（米国）。未知の source は無い（enum なので網羅）。
pub fn parse(source: Source, body: &str, ticker: &str, as_of: &str) -> Result<ParsedLive> {
    let ticker = ticker.trim().to_ascii_lowercase();
    match source {
        Source::Zacks => parse_zacks(body, &ticker, as_of),
        Source::NasdaqEarningsForecast => parse_nasdaq_earnings_forecast(body, &ticker, as_of),
        Source::NasdaqEstimateMomentum => parse_nasdaq_estimate_momentum(body, &ticker, as_of),
        Source::StockAnalysis => parse_stockanalysis(body, &ticker, as_of, USD),
    }
}

/// 東証（`quote/tyo/{code}`）のパース。
///
/// **米国版と同じパーサを使う**（`parse_stockanalysis`）。理由は、
/// `estimatesCharts` の構造が両市場で同一（`eps` / `revenue` の各期末日が
/// `{no, avg, low, high}` を持つか、文字列 `"[PRO]"`）だったため。
/// 違うのは通貨だけで、それは引数で渡す。ソースごとに分けると
/// 同じ正規表現が 2 か所に増え、stockanalysis 側の変更に両方追従することになる。
pub fn parse_tyo(source: Source, body: &str, code: &str, as_of: &str) -> Result<ParsedLive> {
    let code = code.trim().to_ascii_lowercase();
    match source {
        Source::StockAnalysis => parse_stockanalysis(body, &code, as_of, JPY),
        other => anyhow::bail!("{} は東証に未対応", other.as_str()),
    }
}

// ---------------------------------------------------------------------------
// Zacks: HTML。行ラベルで行を探す（クラス名には依存しない）。
// ---------------------------------------------------------------------------

static SECTION_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("section").expect("静的なセレクタ"));
static H1_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("h1").expect("静的なセレクタ"));
static TABLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("table").expect("静的なセレクタ"));
static TR_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("tr").expect("静的なセレクタ"));
static CELL_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("th, td").expect("静的なセレクタ"));

/// `(12/2026)` の形の列見出し。
static SLASH_MONTH_YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\((\d{1,2})/(\d{4})\)").expect("静的な正規表現"));

/// `Dec 2026` / `Dec-06` / `Fiscal Year End Sep 2027` の月年。
static MONTH_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?[\s-]+(\d{2,4})\b")
        .expect("静的な正規表現")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZacksKind {
    Sales,
    Earnings,
    Revisions,
    Magnitude,
}

impl ZacksKind {
    fn from_heading(heading: &str) -> Option<Self> {
        let lower = heading.trim().to_ascii_lowercase();
        if lower.starts_with("sales estimates") {
            Some(Self::Sales)
        } else if lower.starts_with("earnings estimates") {
            Some(Self::Earnings)
        } else if lower.starts_with("agreement") {
            Some(Self::Revisions)
        } else if lower.starts_with("magnitude") {
            Some(Self::Magnitude)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct Column {
    fiscal_period: String,
    period_type: &'static str,
}

#[derive(Debug, Clone)]
struct ZacksTable {
    kind: ZacksKind,
    columns: Vec<Column>,
    rows: Vec<(String, Vec<String>)>,
}

pub fn parse_zacks(html: &str, ticker: &str, as_of: &str) -> Result<ParsedLive> {
    let document = Html::parse_document(html);
    let mut tables = Vec::new();
    for section in document.select(&SECTION_SELECTOR) {
        let Some(heading) = section.select(&H1_SELECTOR).next() else {
            continue;
        };
        let Some(kind) = ZacksKind::from_heading(&element_text(&heading)) else {
            continue;
        };
        let Some(table) = section.select(&TABLE_SELECTOR).next() else {
            continue;
        };
        if let Some(parsed) = read_zacks_table(kind, table) {
            tables.push(parsed);
        }
    }
    if tables.is_empty() {
        anyhow::bail!("Zacks の売上/利益/改定/推移の表が見つからない");
    }

    let mut out = ParsedLive {
        estimate_points: Vec::new(),
        revision_counts: Vec::new(),
    };
    for table in &tables {
        match table.kind {
            ZacksKind::Sales => collect_zacks_estimates(table, ticker, as_of, false, &mut out),
            ZacksKind::Earnings => collect_zacks_estimates(table, ticker, as_of, true, &mut out),
            ZacksKind::Revisions => collect_zacks_revisions(table, ticker, as_of, &mut out),
            ZacksKind::Magnitude => collect_zacks_magnitude(table, ticker, as_of, &mut out),
        }
    }
    Ok(out)
}

fn read_zacks_table(kind: ZacksKind, table: ElementRef<'_>) -> Option<ZacksTable> {
    let mut rows = table.select(&TR_SELECTOR);
    let header = rows.next()?;
    let header_cells: Vec<String> = header
        .select(&CELL_SELECTOR)
        .map(|cell| normalize_ws(&element_text(&cell)))
        .collect();
    if header_cells.len() < 2 {
        return None;
    }

    // 先頭セルは空（行ラベル列）。残りが期間列。
    let mut columns = Vec::new();
    for label in header_cells.iter().skip(1) {
        let period_type = if label.to_ascii_lowercase().contains("qtr") {
            "Q"
        } else {
            "FY"
        };
        let fiscal_period = SLASH_MONTH_YEAR.captures(label).and_then(|caps| {
            let month = caps[1].parse::<u32>().ok()?;
            let year = caps[2].parse::<i32>().ok()?;
            month_end(year, month)
        })?;
        columns.push(Column {
            fiscal_period,
            period_type,
        });
    }
    if columns.is_empty() {
        return None;
    }

    let rows = rows
        .filter_map(|row| {
            let cells: Vec<String> = row
                .select(&CELL_SELECTOR)
                .map(|cell| normalize_ws(&element_text(&cell)))
                .collect();
            let (label, values) = cells.split_first()?;
            if label.is_empty() {
                return None;
            }
            Some((normalize_label(label), values.to_vec()))
        })
        .collect();

    Some(ZacksTable {
        kind,
        columns,
        rows,
    })
}

fn collect_zacks_estimates(
    table: &ZacksTable,
    ticker: &str,
    as_of: &str,
    earnings: bool,
    out: &mut ParsedLive,
) {
    let counts: Vec<Option<i64>> = (0..table.columns.len())
        .map(|index| {
            table
                .rows
                .iter()
                .find(|(label, _)| label.starts_with("# of estimates"))
                .and_then(|(_, cells)| cells.get(index))
                .and_then(|text| parse_count(text))
        })
        .collect();

    for (index, column) in table.columns.iter().enumerate() {
        let count = counts[index];
        for (label, cells) in &table.rows {
            let Some(metric) = estimate_metric(label, earnings) else {
                continue;
            };
            let is_count = matches!(metric, Metric::EpsN | Metric::RevN);
            let value = cells.get(index).and_then(|text| parse_number(text));
            let value = if is_count {
                value.map(|number| number.round())
            } else {
                value
            };
            let (unit, currency) = metric_unit(metric);
            out.estimate_points.push(EstimatePoint {
                id: None,
                raw_id: 0,
                source: Source::Zacks.as_str().to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: column.fiscal_period.clone(),
                period_type: column.period_type.to_owned(),
                fiscal_period_estimated: false,
                metric,
                lag_days: 0,
                value,
                unit: unit.to_owned(),
                currency: currency.map(str::to_owned),
                num_estimates: if is_count { None } else { count },
            });
        }
    }
}

fn estimate_metric(label: &str, earnings: bool) -> Option<Metric> {
    if label.starts_with("zacks consensus estimate") {
        return Some(if earnings {
            Metric::EpsMean
        } else {
            Metric::RevMean
        });
    }
    if label.starts_with("# of estimates") {
        return Some(if earnings { Metric::EpsN } else { Metric::RevN });
    }
    if earnings && label.starts_with("most recent consensus") {
        return Some(Metric::EpsMostRecent);
    }
    if label.starts_with("high estimate") {
        return Some(if earnings {
            Metric::EpsHigh
        } else {
            Metric::RevHigh
        });
    }
    if label.starts_with("low estimate") {
        return Some(if earnings {
            Metric::EpsLow
        } else {
            Metric::RevLow
        });
    }
    None
}

fn collect_zacks_revisions(table: &ZacksTable, ticker: &str, as_of: &str, out: &mut ParsedLive) {
    for (index, column) in table.columns.iter().enumerate() {
        for (days, up_label, down_label) in [
            (7_i64, "up last 7 days", "down last 7 days"),
            (30, "up last 30 days", "down last 30 days"),
            (60, "up last 60 days", "down last 60 days"),
        ] {
            let up = row_count(table, up_label, index);
            let down = row_count(table, down_label, index);
            if up.is_none() && down.is_none() {
                continue;
            }
            out.revision_counts.push(RevisionCount {
                id: None,
                raw_id: 0,
                source: Source::Zacks.as_str().to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: column.fiscal_period.clone(),
                period_type: column.period_type.to_owned(),
                fiscal_period_estimated: false,
                window_days: days,
                up_count: up.flatten(),
                down_count: down.flatten(),
            });
        }
    }
}

fn collect_zacks_magnitude(table: &ZacksTable, ticker: &str, as_of: &str, out: &mut ParsedLive) {
    for (index, column) in table.columns.iter().enumerate() {
        for (label, lag_days) in [
            ("7 days ago", 7_i64),
            ("30 days ago", 30),
            ("60 days ago", 60),
            ("90 days ago", 90),
        ] {
            let Some((_, cells)) = table
                .rows
                .iter()
                .find(|(row_label, _)| row_label.starts_with(label))
            else {
                continue;
            };
            let value = cells.get(index).and_then(|text| parse_number(text));
            out.estimate_points.push(EstimatePoint {
                id: None,
                raw_id: 0,
                source: Source::Zacks.as_str().to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: column.fiscal_period.clone(),
                period_type: column.period_type.to_owned(),
                fiscal_period_estimated: false,
                metric: Metric::EpsMean,
                lag_days,
                value,
                unit: "per_share".to_owned(),
                currency: Some("USD".to_owned()),
                num_estimates: None,
            });
        }
    }
}

/// 行が存在する場合だけ `Some` を返す（存在しない行と `N/A` を区別する）。
fn row_count(table: &ZacksTable, label: &str, index: usize) -> Option<Option<i64>> {
    table
        .rows
        .iter()
        .find(|(row_label, _)| row_label.starts_with(label))
        .map(|(_, cells)| cells.get(index).and_then(|text| parse_count(text)))
}

// ---------------------------------------------------------------------------
// Nasdaq: JSON（構造が安定している）
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct NasdaqForecastResponse {
    data: Option<NasdaqForecastData>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NasdaqForecastData {
    quarterly_forecast: Option<NasdaqForecastBlock>,
    yearly_forecast: Option<NasdaqForecastBlock>,
}

#[derive(Debug, Deserialize)]
struct NasdaqForecastBlock {
    rows: Option<Vec<NasdaqForecastRow>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NasdaqForecastRow {
    fiscal_end: String,
    // JSON のキーは `consensusEPSForecast`（EPS が大文字）。camelCase 変換では
    // `consensusEpsForecast` になるため、明示的に合わせる。
    #[serde(rename = "consensusEPSForecast")]
    consensus_eps_forecast: Option<f64>,
    #[serde(rename = "highEPSForecast")]
    high_eps_forecast: Option<f64>,
    #[serde(rename = "lowEPSForecast")]
    low_eps_forecast: Option<f64>,
    no_of_estimates: Option<f64>,
    up: Option<f64>,
    down: Option<f64>,
}

pub fn parse_nasdaq_earnings_forecast(body: &str, ticker: &str, as_of: &str) -> Result<ParsedLive> {
    let response: NasdaqForecastResponse =
        serde_json::from_str(body).context("parse nasdaq earnings-forecast json")?;
    let data = response
        .data
        .context("nasdaq earnings-forecast: data が無い")?;

    let mut out = ParsedLive {
        estimate_points: Vec::new(),
        revision_counts: Vec::new(),
    };
    let blocks = [(data.quarterly_forecast, "Q"), (data.yearly_forecast, "FY")];
    let mut found = false;
    for (block, period_type) in blocks {
        let Some(block) = block else {
            continue;
        };
        for row in block.rows.unwrap_or_default() {
            let Some(fiscal_period) = period_end_from_label(&row.fiscal_end) else {
                continue;
            };
            found = true;
            let count = row.no_of_estimates.map(|value| value.round() as i64);
            let source = Source::NasdaqEarningsForecast.as_str().to_owned();

            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                &fiscal_period,
                period_type,
                Metric::EpsMean,
                0,
                row.consensus_eps_forecast,
                "per_share",
                Some("USD"),
                count,
            );
            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                &fiscal_period,
                period_type,
                Metric::EpsHigh,
                0,
                row.high_eps_forecast,
                "per_share",
                Some("USD"),
                count,
            );
            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                &fiscal_period,
                period_type,
                Metric::EpsLow,
                0,
                row.low_eps_forecast,
                "per_share",
                Some("USD"),
                count,
            );
            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                &fiscal_period,
                period_type,
                Metric::EpsN,
                0,
                count.map(|value| value as f64),
                "count",
                None,
                None,
            );

            let up = row.up.map(|value| value.round() as i64);
            let down = row.down.map(|value| value.round() as i64);
            if up.is_some() || down.is_some() {
                out.revision_counts.push(RevisionCount {
                    id: None,
                    raw_id: 0,
                    source: source.clone(),
                    ticker: ticker.to_owned(),
                    as_of: as_of.to_owned(),
                    fiscal_period,
                    period_type: period_type.to_owned(),
                    fiscal_period_estimated: false,
                    window_days: NASDAQ_REVISION_WINDOW_DAYS,
                    up_count: up,
                    down_count: down,
                });
            }
        }
    }
    if !found {
        anyhow::bail!("nasdaq earnings-forecast: 期間行が無い");
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct NasdaqMomentumResponse {
    data: Option<NasdaqMomentumData>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NasdaqMomentumData {
    change_in_consensus: Option<ChangeInConsensus>,
    estimates_changed: Option<EstimatesChanged>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeInConsensus {
    current_data: Option<MomentumPoint>,
    week_data: Option<MomentumPoint>,
    month_data: Option<MomentumPoint>,
    fiscal_year_end_text: Option<String>,
    fiscal_qtr_end_text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MomentumPoint {
    qtr_mean: Option<f64>,
    yr_mean: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EstimatesChanged {
    quarter_data_up: Option<CountValue>,
    quarter_data_down: Option<CountValue>,
    year_data_up: Option<CountValue>,
    year_data_down: Option<CountValue>,
}

/// 実 API は `{"changeValue": 4, "changeType": "Up"}` の入れ子。
/// 一部の資料にあるフラットな数値も受ける。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CountValue {
    Number(f64),
    Object {
        #[serde(rename = "changeValue")]
        change_value: Option<f64>,
    },
}

impl CountValue {
    fn count(&self) -> Option<i64> {
        match self {
            Self::Number(value) => Some(value.round() as i64),
            Self::Object { change_value } => change_value.map(|value| value.round() as i64),
        }
    }
}

pub fn parse_nasdaq_estimate_momentum(body: &str, ticker: &str, as_of: &str) -> Result<ParsedLive> {
    let response: NasdaqMomentumResponse =
        serde_json::from_str(body).context("parse nasdaq estimate-momentum json")?;
    let data = response
        .data
        .context("nasdaq estimate-momentum: data が無い")?;
    let change = data
        .change_in_consensus
        .context("nasdaq estimate-momentum: changeInConsensus が無い")?;

    let qtr_period = change
        .fiscal_qtr_end_text
        .as_deref()
        .and_then(period_end_from_label);
    let year_period = change
        .fiscal_year_end_text
        .as_deref()
        .and_then(period_end_from_label);
    if qtr_period.is_none() && year_period.is_none() {
        anyhow::bail!("nasdaq estimate-momentum: 期末日が読めない");
    }

    let source = Source::NasdaqEstimateMomentum.as_str().to_owned();
    let mut out = ParsedLive {
        estimate_points: Vec::new(),
        revision_counts: Vec::new(),
    };

    let points = [
        (change.current_data.as_ref(), 0_i64),
        (change.week_data.as_ref(), 7),
        (change.month_data.as_ref(), 30),
    ];
    for (point, lag_days) in points {
        let Some(point) = point else {
            continue;
        };
        if let Some(fiscal_period) = &qtr_period {
            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                fiscal_period,
                "Q",
                Metric::EpsMean,
                lag_days,
                point.qtr_mean,
                "per_share",
                Some("USD"),
                None,
            );
        }
        if let Some(fiscal_period) = &year_period {
            push_point(
                &mut out,
                &source,
                ticker,
                as_of,
                fiscal_period,
                "FY",
                Metric::EpsMean,
                lag_days,
                point.yr_mean,
                "per_share",
                Some("USD"),
                None,
            );
        }
    }

    if let Some(changed) = data.estimates_changed {
        for (up, down, period_type, fiscal_period) in [
            (
                &changed.quarter_data_up,
                &changed.quarter_data_down,
                "Q",
                &qtr_period,
            ),
            (
                &changed.year_data_up,
                &changed.year_data_down,
                "FY",
                &year_period,
            ),
        ] {
            let Some(fiscal_period) = fiscal_period else {
                continue;
            };
            let up = up.as_ref().and_then(CountValue::count);
            let down = down.as_ref().and_then(CountValue::count);
            if up.is_none() && down.is_none() {
                continue;
            }
            out.revision_counts.push(RevisionCount {
                id: None,
                raw_id: 0,
                source: source.clone(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: fiscal_period.clone(),
                period_type: period_type.to_owned(),
                fiscal_period_estimated: false,
                window_days: NASDAQ_REVISION_WINDOW_DAYS,
                up_count: up,
                down_count: down,
            });
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// stockanalysis: HTML に埋め込まれた構造化データ（無料で見えるのは当年のみ）
//
// 米国（`stocks/{ticker}`）と東証（`quote/tyo/{code}`）は同じ `estimatesCharts`
// を埋め込むので、パーサは 1 つ。通貨だけ引数で変える（USD / JPY）。
// ---------------------------------------------------------------------------

/// 米国株の通貨。
pub const USD: &str = "USD";
/// 日本株の通貨。東証の株価・売上は円建て。
pub const JPY: &str = "JPY";

static SA_EPS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"eps:\{"(\d{4}-\d{2}-\d{2})":\{no:([^,}]+),avg:([^,}]+),low:([^,}]+),high:([^}]+)\}"#,
    )
    .expect("静的な正規表現")
});

static SA_REVENUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"revenue:\{"(\d{4}-\d{2}-\d{2})":\{no:([^,}]+),avg:([^,}]+),low:([^,}]+),high:([^}]+)\}"#,
    )
    .expect("静的な正規表現")
});

/// stockanalysis の `estimatesCharts` を読む。
///
/// 無料で見えるのは当年 1 期ぶんだけで、翌年度以降は文字列 `"[PRO]"` になる。
/// **`"[PRO]"` の期間は行を作らない**（データが無いことを 0 と誤認させないため。
/// 正規表現が `{no:...}` を要求するので、そもそも一致しない）。
/// `currency` は米国なら `USD`、東証なら `JPY`。
pub fn parse_stockanalysis(
    body: &str,
    ticker: &str,
    as_of: &str,
    currency: &str,
) -> Result<ParsedLive> {
    let start = body
        .find("estimatesCharts:{")
        .context("stockanalysis: estimatesCharts が無い")?;
    let tail = &body[start..];
    let end = tail
        .find("estimatesSource:")
        .unwrap_or_else(|| tail.len().min(20_000));
    let region = &tail[..end];

    let source = Source::StockAnalysis.as_str().to_owned();
    let mut out = ParsedLive {
        estimate_points: Vec::new(),
        revision_counts: Vec::new(),
    };

    for caps in SA_EPS.captures_iter(region) {
        let fiscal_period = caps[1].to_owned();
        let count = parse_number(&caps[2]);
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::EpsMean,
            0,
            parse_number(&caps[3]),
            "per_share",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::EpsHigh,
            0,
            parse_number(&caps[5]),
            "per_share",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::EpsLow,
            0,
            parse_number(&caps[4]),
            "per_share",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::EpsN,
            0,
            count,
            "count",
            None,
            None,
        );
    }

    for caps in SA_REVENUE.captures_iter(region) {
        let fiscal_period = caps[1].to_owned();
        let count = parse_number(&caps[2]);
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::RevMean,
            0,
            parse_number(&caps[3]),
            "currency",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::RevHigh,
            0,
            parse_number(&caps[5]),
            "currency",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::RevLow,
            0,
            parse_number(&caps[4]),
            "currency",
            Some(currency),
            count.map(|value| value.round() as i64),
        );
        push_point(
            &mut out,
            &source,
            ticker,
            as_of,
            &fiscal_period,
            "FY",
            Metric::RevN,
            0,
            count,
            "count",
            None,
            None,
        );
    }

    if out.estimate_points.is_empty() {
        anyhow::bail!("stockanalysis: EPS/売上の予想が無い");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 共通ヘルパー
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn push_point(
    out: &mut ParsedLive,
    source: &str,
    ticker: &str,
    as_of: &str,
    fiscal_period: &str,
    period_type: &str,
    metric: Metric,
    lag_days: i64,
    value: Option<f64>,
    unit: &str,
    currency: Option<&str>,
    num_estimates: Option<i64>,
) {
    out.estimate_points.push(EstimatePoint {
        id: None,
        raw_id: 0,
        source: source.to_owned(),
        ticker: ticker.to_owned(),
        as_of: as_of.to_owned(),
        fiscal_period: fiscal_period.to_owned(),
        period_type: period_type.to_owned(),
        fiscal_period_estimated: false,
        metric,
        lag_days,
        value,
        unit: unit.to_owned(),
        currency: currency.map(str::to_owned),
        num_estimates,
    });
}

fn metric_unit(metric: Metric) -> (&'static str, Option<&'static str>) {
    match metric {
        Metric::EpsMean
        | Metric::EpsHigh
        | Metric::EpsLow
        | Metric::EpsMedian
        | Metric::EpsMostRecent => ("per_share", Some("USD")),
        Metric::RevMean | Metric::RevHigh | Metric::RevLow | Metric::TargetPriceMean => {
            ("currency", Some("USD"))
        }
        Metric::EpsN | Metric::RevN => ("count", None),
    }
}

fn element_text(element: &ElementRef<'_>) -> String {
    element.text().collect::<Vec<_>>().join(" ")
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_label(text: &str) -> String {
    normalize_ws(text)
        .trim_end_matches(':')
        .trim()
        .to_ascii_lowercase()
}

/// `Dec 2026` / `Dec-06` / `Fiscal Year End Sep 2027` を月末日へ変換する。
fn period_end_from_label(label: &str) -> Option<String> {
    let caps = MONTH_YEAR.captures(label)?;
    let month = month_number(&caps[1])?;
    let raw_year: i32 = caps[2].parse().ok()?;
    let year = match caps[2].len() {
        2 => 2000 + raw_year,
        4 => raw_year,
        _ => return None,
    };
    if !(1990..=2100).contains(&year) {
        return None;
    }
    month_end(year, month)
}

fn month_end(year: i32, month: u32) -> Option<String> {
    if !(1..=12).contains(&month) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{:02}", last_day(year, month)))
}

fn month_number(name: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase();
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    months
        .iter()
        .position(|month| name.starts_with(month))
        .map(|index| index as u32 + 1)
}

fn last_day(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 30,
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// `156.34B` / `1.2M` / `34.5K` / `2.96` / `-0.15` / `N/A` / `--` を解釈する。
///
/// `N/A`・`--`・空は `None`。**0 にしない。**
fn parse_number(text: &str) -> Option<f64> {
    let text = normalize_ws(text).replace(',', "");
    let text = text.trim();
    if text.is_empty() || text == "--" || text == "-" {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    if upper == "N/A" || upper == "NA" || upper == "[PRO]" {
        return None;
    }

    let text = text.strip_prefix('$').unwrap_or(text);
    let upper = text.to_ascii_uppercase();
    let (body, multiplier) = match upper.chars().last()? {
        'B' => (&text[..text.len() - 1], 1_000_000_000.0),
        'M' => (&text[..text.len() - 1], 1_000_000.0),
        'K' => (&text[..text.len() - 1], 1_000.0),
        'T' => (&text[..text.len() - 1], 1_000_000_000_000.0),
        _ => (text, 1.0),
    };
    let body = body.trim_end_matches('%').trim();
    let negative = body.starts_with('(') && body.ends_with(')');
    let body = if negative {
        &body[1..body.len() - 1]
    } else {
        body
    };
    body.parse::<f64>()
        .ok()
        .map(|value| value * multiplier * if negative { -1.0 } else { 1.0 })
}

fn parse_count(text: &str) -> Option<i64> {
    parse_number(text).map(|value| value.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZACKS_AAPL: &str = include_str!("fixtures/live_zacks_aapl.html");
    const NASDAQ_EF_AAPL: &str = include_str!("fixtures/live_nasdaq_ef_aapl.json");
    const NASDAQ_EM_AAPL: &str = include_str!("fixtures/live_nasdaq_em_aapl.json");
    const STOCKANALYSIS_AAPL: &str = include_str!("fixtures/live_stockanalysis_aapl.html");
    const STOCKANALYSIS_JP_7203: &str = include_str!("fixtures/live_stockanalysis_jp_7203.html");

    fn point<'a>(
        parsed: &'a ParsedLive,
        period: &str,
        period_type: &str,
        metric: Metric,
        lag: i64,
    ) -> &'a EstimatePoint {
        parsed
            .estimate_points
            .iter()
            .find(|point| {
                point.fiscal_period == period
                    && point.period_type == period_type
                    && point.metric == metric
                    && point.lag_days == lag
            })
            .unwrap_or_else(|| {
                panic!("point not found: {period} {period_type} {metric:?} lag={lag}")
            })
    }

    fn revision<'a>(
        parsed: &'a ParsedLive,
        period: &str,
        period_type: &str,
        window: i64,
    ) -> &'a RevisionCount {
        parsed
            .revision_counts
            .iter()
            .find(|revision| {
                revision.fiscal_period == period
                    && revision.period_type == period_type
                    && revision.window_days == window
            })
            .unwrap_or_else(|| panic!("revision not found: {period} {period_type} w={window}"))
    }

    #[test]
    fn parse_zacks_estimates_and_revisions() -> Result<()> {
        let parsed = parse_zacks(ZACKS_AAPL, "aapl", "2026-11-09")?;

        let sales = point(&parsed, "2026-12-31", "Q", Metric::RevMean, 0);
        assert_eq!(sales.value, Some(156_340_000_000.0));
        assert_eq!(sales.unit, "currency");
        assert_eq!(sales.currency.as_deref(), Some("USD"));
        assert_eq!(sales.num_estimates, Some(6));

        let eps_year = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 0);
        assert_eq!(eps_year.value, Some(9.63));
        assert_eq!(eps_year.num_estimates, Some(13));
        assert_eq!(eps_year.unit, "per_share");

        let high = point(&parsed, "2027-09-30", "FY", Metric::EpsHigh, 0);
        assert_eq!(high.value, Some(11.04));
        let low = point(&parsed, "2027-09-30", "FY", Metric::EpsLow, 0);
        assert_eq!(low.value, Some(8.89));
        let recent = point(&parsed, "2027-09-30", "FY", Metric::EpsMostRecent, 0);
        assert_eq!(recent.value, Some(9.58));

        // 改定は 7/30/60 の両方向。Nasdaq の 28 日と混ぜない。
        let up7 = revision(&parsed, "2026-12-31", "Q", 7);
        assert_eq!((up7.up_count, up7.down_count), (Some(5), Some(1)));
        let up30 = revision(&parsed, "2026-12-31", "Q", 30);
        assert_eq!((up30.up_count, up30.down_count), (Some(5), Some(1)));
        let up60 = revision(&parsed, "2027-09-30", "FY", 60);
        assert_eq!((up60.up_count, up60.down_count), (Some(4), Some(6)));

        // Magnitude の 5 時点。Current は Consensus と重複するので lag 0 は 1 行だけ。
        let lag30 = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 30);
        assert_eq!(lag30.value, Some(9.52));
        let lag90 = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 90);
        assert_eq!(lag90.value, Some(9.52));
        let zero = parsed
            .estimate_points
            .iter()
            .filter(|point| {
                point.metric == Metric::EpsMean
                    && point.fiscal_period == "2027-09-30"
                    && point.lag_days == 0
            })
            .count();
        assert_eq!(zero, 1);
        Ok(())
    }

    #[test]
    fn parse_nasdaq_earnings_forecast_uses_reported_values() -> Result<()> {
        let parsed = parse_nasdaq_earnings_forecast(NASDAQ_EF_AAPL, "aapl", "2026-11-09")?;

        let mean = point(&parsed, "2026-12-31", "Q", Metric::EpsMean, 0);
        assert_eq!(mean.value, Some(2.94));
        assert_eq!(mean.num_estimates, Some(9));

        let high = point(&parsed, "2026-12-31", "Q", Metric::EpsHigh, 0);
        assert_eq!(high.value, Some(3.18));
        let low = point(&parsed, "2026-12-31", "Q", Metric::EpsLow, 0);
        assert_eq!(low.value, Some(2.86));
        let n = point(&parsed, "2026-12-31", "Q", Metric::EpsN, 0);
        assert_eq!(n.value, Some(9.0));
        assert_eq!(n.unit, "count");

        let year = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 0);
        assert_eq!(year.value, Some(9.7));
        assert_eq!(year.num_estimates, Some(12));

        // `up`/`down` は「直近4週」なので 28 日。
        let q_revision = revision(&parsed, "2026-12-31", "Q", NASDAQ_REVISION_WINDOW_DAYS);
        assert_eq!(
            (q_revision.up_count, q_revision.down_count),
            (Some(4), Some(1))
        );
        let y_revision = revision(&parsed, "2027-09-30", "FY", NASDAQ_REVISION_WINDOW_DAYS);
        assert_eq!(
            (y_revision.up_count, y_revision.down_count),
            (Some(4), Some(5))
        );
        Ok(())
    }

    #[test]
    fn parse_nasdaq_estimate_momentum_maps_three_points() -> Result<()> {
        let parsed = parse_nasdaq_estimate_momentum(NASDAQ_EM_AAPL, "aapl", "2026-11-09")?;

        let current = point(&parsed, "2026-12-31", "Q", Metric::EpsMean, 0);
        assert_eq!(current.value, Some(2.94));
        let week = point(&parsed, "2026-12-31", "Q", Metric::EpsMean, 7);
        assert_eq!(week.value, Some(2.88));
        let month = point(&parsed, "2026-12-31", "Q", Metric::EpsMean, 30);
        assert_eq!(month.value, Some(2.9));

        let year = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 0);
        assert_eq!(year.value, Some(9.7));
        let year_month = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 30);
        assert_eq!(year_month.value, Some(9.59));

        let q_revision = revision(&parsed, "2026-12-31", "Q", 28);
        assert_eq!(
            (q_revision.up_count, q_revision.down_count),
            (Some(4), Some(1))
        );
        let y_revision = revision(&parsed, "2027-09-30", "FY", 28);
        assert_eq!(
            (y_revision.up_count, y_revision.down_count),
            (Some(4), Some(5))
        );
        Ok(())
    }

    #[test]
    fn parse_stockanalysis_reads_free_year_only() -> Result<()> {
        let parsed = parse_stockanalysis(STOCKANALYSIS_AAPL, "aapl", "2026-11-09", USD)?;

        let rev = point(&parsed, "2027-09-30", "FY", Metric::RevMean, 0);
        assert_eq!(rev.value, Some(527_365_338_540.0));
        assert_eq!(rev.currency.as_deref(), Some("USD"));
        assert_eq!(rev.num_estimates, Some(29));

        let rev_high = point(&parsed, "2027-09-30", "FY", Metric::RevHigh, 0);
        assert_eq!(rev_high.value, Some(557_876_000_000.0));
        let rev_low = point(&parsed, "2027-09-30", "FY", Metric::RevLow, 0);
        assert_eq!(rev_low.value, Some(479_836_800_000.0));

        let eps = point(&parsed, "2027-09-30", "FY", Metric::EpsMean, 0);
        assert_eq!(eps.value, Some(9.40577));
        assert_eq!(eps.num_estimates, Some(36));
        let eps_high = point(&parsed, "2027-09-30", "FY", Metric::EpsHigh, 0);
        assert_eq!(eps_high.value, Some(10.05989));
        let eps_low = point(&parsed, "2027-09-30", "FY", Metric::EpsLow, 0);
        assert_eq!(eps_low.value, Some(8.34));

        // 2028 以降は Pro マスク（文字列）なので行を作らない。
        assert!(
            parsed
                .estimate_points
                .iter()
                .all(|point| point.fiscal_period == "2027-09-30")
        );
        Ok(())
    }

    /// 東証の実ページ（トヨタ 7203）。当年 1 期分だけが数値で、翌年度は `"[PRO]"`。
    #[test]
    fn parse_stockanalysis_tyo_reads_jpy_and_skips_pro() -> Result<()> {
        let parsed = parse_tyo(
            Source::StockAnalysis,
            STOCKANALYSIS_JP_7203,
            "7203",
            "2026-11-09",
        )?;

        let eps = point(&parsed, "2027-03-31", "FY", Metric::EpsMean, 0);
        assert_eq!(eps.value, Some(312.73836));
        assert_eq!(eps.unit, "per_share");
        assert_eq!(eps.currency.as_deref(), Some("JPY"));
        assert_eq!(eps.num_estimates, Some(16));
        assert_eq!(eps.ticker, "7203");

        let eps_low = point(&parsed, "2027-03-31", "FY", Metric::EpsLow, 0);
        assert_eq!(eps_low.value, Some(290.1));
        let eps_high = point(&parsed, "2027-03-31", "FY", Metric::EpsHigh, 0);
        assert_eq!(eps_high.value, Some(344.48));

        // 人数は `count` で、通貨を持たない。
        let eps_n = point(&parsed, "2027-03-31", "FY", Metric::EpsN, 0);
        assert_eq!(eps_n.value, Some(16.0));
        assert_eq!(eps_n.unit, "count");
        assert_eq!(eps_n.currency, None);

        // 売上は円建ての実額（54.2 兆円）。
        let rev = point(&parsed, "2027-03-31", "FY", Metric::RevMean, 0);
        assert_eq!(rev.value, Some(54_217_260_733_730.0));
        assert_eq!(rev.unit, "currency");
        assert_eq!(rev.currency.as_deref(), Some("JPY"));
        assert_eq!(rev.num_estimates, Some(16));
        let rev_low = point(&parsed, "2027-03-31", "FY", Metric::RevLow, 0);
        assert_eq!(rev_low.value, Some(53_190_000_000_000.0));
        let rev_n = point(&parsed, "2027-03-31", "FY", Metric::RevN, 0);
        assert_eq!(rev_n.value, Some(16.0));

        // `[PRO]` の 2028 / 2029 年度は行を作らない。
        assert!(
            parsed
                .estimate_points
                .iter()
                .all(|point| point.fiscal_period == "2027-03-31"
                    && point.period_type == "FY"
                    && !point.fiscal_period_estimated
                    && point.as_of == "2026-11-09")
        );
        assert_eq!(parsed.estimate_points.len(), 8);
        // 改定件数はこのページには埋め込まれていない。
        assert!(parsed.revision_counts.is_empty());
        Ok(())
    }

    /// 東証は stockanalysis だけ。他ソースはパースせずにエラー。
    #[test]
    fn parse_tyo_rejects_other_sources() {
        let error = parse_tyo(Source::Zacks, STOCKANALYSIS_JP_7203, "7203", "2026-11-09")
            .expect_err("zacks は東証に未対応");
        assert!(error.to_string().contains("未対応"));
        assert_eq!(
            parser_version_tyo(Source::StockAnalysis),
            "stockanalysis-jp-1"
        );
        assert_eq!(parser_version_tyo(Source::Zacks), "zacks-1");
    }

    #[test]
    fn parses_units_and_missing_values() {
        assert_eq!(parse_number("156.34B"), Some(156_340_000_000.0));
        assert_eq!(parse_number("1.2M"), Some(1_200_000.0));
        assert_eq!(parse_number("34.5K"), Some(34_500.0));
        assert_eq!(parse_number("2.96"), Some(2.96));
        assert_eq!(parse_number("-0.15"), Some(-0.15));
        assert_eq!(parse_number("$339.04"), Some(339.04));
        assert_eq!(parse_number("8.76%"), Some(8.76));
        assert_eq!(parse_number("1,234"), Some(1234.0));
        assert_eq!(parse_number("N/A"), None);
        assert_eq!(parse_number("NA"), None);
        assert_eq!(parse_number("--"), None);
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn fiscal_period_converts_to_month_end() {
        assert_eq!(
            period_end_from_label("Dec 2026").as_deref(),
            Some("2026-12-31")
        );
        assert_eq!(
            period_end_from_label("Sep 2027").as_deref(),
            Some("2027-09-30")
        );
        assert_eq!(
            period_end_from_label("Dec-06").as_deref(),
            Some("2006-12-31")
        );
        assert_eq!(
            period_end_from_label("Fiscal Year End Sep 2027").as_deref(),
            Some("2027-09-30")
        );
        assert_eq!(
            period_end_from_label("Fiscal Quarter End Dec 2026").as_deref(),
            Some("2026-12-31")
        );
        assert_eq!(period_end_from_label("2027"), None);
    }

    /// 同じ本文を 2 回パースしても行数は変わらない（純関数）。
    #[test]
    fn parsing_is_deterministic() -> Result<()> {
        let first = parse_zacks(ZACKS_AAPL, "aapl", "2026-11-09")?;
        let second = parse_zacks(ZACKS_AAPL, "aapl", "2026-11-09")?;
        assert_eq!(first, second);
        Ok(())
    }

    /// `content_hash` の元になる指紋は行順に依存せず、値が変われば変わる。
    #[test]
    fn fingerprint_is_order_independent_and_value_sensitive() -> Result<()> {
        let parsed = parse_nasdaq_earnings_forecast(NASDAQ_EF_AAPL, "aapl", "2026-11-09")?;
        let mut shuffled = parsed.clone();
        shuffled.estimate_points.reverse();
        shuffled.revision_counts.reverse();
        assert_eq!(fingerprint(&parsed), fingerprint(&shuffled));

        let mut changed = parsed.clone();
        changed.estimate_points[0].value = Some(99.0);
        assert_ne!(fingerprint(&parsed), fingerprint(&changed));
        Ok(())
    }
}
