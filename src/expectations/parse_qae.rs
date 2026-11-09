//! Yahoo! Finance `q/ae`（Analyst Estimates）の HTML パーサ。
//!
//! Wayback から取得した 2003〜2016 のページを 1 本のパーサで読む。
//! **クラス名には依存せず、行ラベルの文字列で行を探す。** 表の特定だけは
//! 見出し（`Earnings Est` / `Revenue Est` / `EPS Trends` / `EPS Revisions`）で行う。
//!
//! 実測した HTML の要点:
//! - 表は 4 列（`Current Qtr` / `Next Qtr` / `Current Year` / `Next Year`）。
//! - 2007 年以降は列見出しに期末月が `Dec-06` / `Sep 12` の形で入る。
//! - **2003-2004 のページには期末月が無い。** その場合は `as_of` から推測せず、
//!   呼び出し側が渡す「ティッカーの年度末月」で期末日を組み立てる
//!   （[`parse_qae_with_fiscal_year_end`]）。推定した行は
//!   `fiscal_period_estimated = true` になる。
//! - `EPS Revisions` は `Up Last 7 Days` / `Up Last 30 Days` / `Down Last 30 Days` /
//!   `Down Last 90 Days` の 4 行しか無い。無い窓は行を作らない。
//! - `N/A` と空セルは `None`。0 に潰さない。

use std::collections::BTreeMap;
use std::sync::LazyLock;

use anyhow::Result;
use chrono::{Datelike, NaiveDate};
use regex::Regex;
use scraper::{ElementRef, Html, Selector};

use crate::expectations::model::{EstimatePoint, Metric, RevisionCount};

/// パーサの版。`raw_snapshot.parser_version` に書く。
pub const PARSER_VERSION: &str = "qae-2";

/// `raw_snapshot.source` / `estimate_point.source` の値。
pub const SOURCE: &str = "wayback_qae";

/// 1 ページ分の抽出結果。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedQae {
    pub estimate_points: Vec<EstimatePoint>,
    pub revision_counts: Vec<RevisionCount>,
}

/// 列見出しに期末月が無いページを、ティッカーの年度末月で補完してパースする。
///
/// `as_of` は Wayback のタイムスタンプ（`YYYYMMDDhhmmss`）か `YYYY-MM-DD`。
/// `fiscal_year_end_month` は 1〜12。`None` なら**推測せず**、月の無い列は落とす。
/// 補完した列の行は `fiscal_period_estimated = true`。
pub fn parse_qae_with_fiscal_year_end(
    html: &str,
    ticker: &str,
    as_of: &str,
    fiscal_year_end_month: Option<u32>,
) -> Result<ParsedQae> {
    let as_of = as_of_date(as_of)?;
    let as_of_date = NaiveDate::parse_from_str(&as_of, "%Y-%m-%d")
        .map_err(|error| anyhow::anyhow!("as_of を日付にできない {as_of}: {error}"))?;
    let document = Html::parse_document(html);

    let mut tables: Vec<RawTable> = document
        .select(&TABLE_SELECTOR)
        .filter_map(parse_table)
        .collect();

    if tables.is_empty() {
        anyhow::bail!("q/ae の表が見つからない");
    }

    assign_fiscal_periods(&mut tables, as_of_date, fiscal_year_end_month);

    Ok(convert(tables, ticker, &as_of))
}

static TABLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("table").expect("静的なセレクタ"));

static ROW_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("tr").expect("静的なセレクタ"));

/// 見出しの月表記（`Dec-06` / `Sep 12`）を拾う。
static MONTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?[\s-]+(\d{2,4})\b")
        .expect("静的な正規表現")
});

/// パース対象の 4 表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableTitle {
    Earnings,
    Revenue,
    Trends,
    Revisions,
}

impl TableTitle {
    fn from_label(label: &str) -> Option<Self> {
        let label = label.trim().to_ascii_lowercase();
        if label.starts_with("earnings est") {
            Some(Self::Earnings)
        } else if label.starts_with("revenue est") {
            Some(Self::Revenue)
        } else if label.starts_with("eps trends") {
            Some(Self::Trends)
        } else if label.starts_with("eps revisions") {
            Some(Self::Revisions)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct Column {
    label: String,
    period_type: String,
    /// `YYYY-MM-DD`。月表記が無く、衝突回避で落とした列は `None`。
    fiscal_period: Option<String>,
    /// 年度末月から組み立てたか（月表記が無い列だけ true）。
    estimated: bool,
}

#[derive(Debug, Clone)]
struct RawTable {
    title: TableTitle,
    columns: Vec<Column>,
    /// (正規化した行ラベル, 列ごとの生テキスト)
    rows: Vec<(String, Vec<String>)>,
}

/// 1 つの `<table>` を読む。見出し行が無い表・対象外の表は `None`。
fn parse_table(table: ElementRef<'_>) -> Option<RawTable> {
    let rows = direct_rows(table);
    if rows.len() < 2 {
        return None;
    }

    let header_cells = direct_cells(rows[0]);
    if header_cells.len() < 2 {
        return None;
    }
    let title = TableTitle::from_label(&cell_text(header_cells[0]))?;

    let columns: Vec<Column> = header_cells
        .iter()
        .skip(1)
        .map(|cell| cell_text(*cell))
        .filter(|text| !text.is_empty())
        .map(|text| {
            let lower = text.to_ascii_lowercase();
            let period_type = if lower.contains("qtr") || lower.contains("quarter") {
                "Q"
            } else {
                "FY"
            };
            Column {
                fiscal_period: period_end_from_label(&text),
                label: text,
                period_type: period_type.to_owned(),
                estimated: false,
            }
        })
        .collect();
    if columns.is_empty() {
        return None;
    }

    let mut data = Vec::new();
    for row in rows.iter().skip(1) {
        let cells = direct_cells(*row);
        if cells.len() < 2 {
            continue;
        }
        let label = normalize_label(&cell_text(cells[0]));
        if label.is_empty() {
            continue;
        }
        let values = cells.iter().skip(1).map(|cell| cell_text(*cell)).collect();
        data.push((label, values));
    }
    if data.is_empty() {
        return None;
    }

    Some(RawTable {
        title,
        columns,
        rows: data,
    })
}

/// その表に属する `<tr>` だけを返す（入れ子の表を混ぜない）。
///
/// html5ever は `<tbody>` を補うので「直下」では取れない。いちばん近い
/// 祖先の `<table>` が自分自身である行だけを採用する。
fn direct_rows(table: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    table
        .select(&ROW_SELECTOR)
        .filter(|row| nearest_table(*row).is_some_and(|ancestor| ancestor.id() == table.id()))
        .collect()
}

fn nearest_table(row: ElementRef<'_>) -> Option<ElementRef<'_>> {
    row.ancestors()
        .filter_map(ElementRef::wrap)
        .find(|node| node.value().name() == "table")
}

/// 行の直下の `<td>` / `<th>` だけを返す。
fn direct_cells(row: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    row.children()
        .filter_map(ElementRef::wrap)
        .filter(|node| matches!(node.value().name(), "td" | "th"))
        .collect()
}

/// 要素内のテキストを 1 本の空白区切りに正規化する。
fn cell_text(element: ElementRef<'_>) -> String {
    normalize_ws(&element.text().collect::<Vec<_>>().join(" "))
}

fn normalize_ws(text: &str) -> String {
    text.replace('\u{a0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_label(text: &str) -> String {
    normalize_ws(text)
        .trim_end_matches('.')
        .trim()
        .to_ascii_lowercase()
}

/// `Dec-06` / `Sep 12` / `Sep 2008` を月末日へ変換する。
///
/// ここだけは列見出しの文字列に依存する。取れない年（2003 年など）は `None`。
fn period_end_from_label(label: &str) -> Option<String> {
    let caps = MONTH_HEADER.captures(label)?;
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
    Some(format!("{year:04}-{month:02}-{:02}", last_day(year, month)))
}

/// 見出しの月表記（`Dec-06` / `Sep 12`）から月だけを読む。無ければ `None`。
fn month_from_label(label: &str) -> Option<u32> {
    let caps = MONTH_HEADER.captures(label)?;
    month_number(&caps[1])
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

/// `YYYYMMDDhhmmss` / `YYYY-MM-DD` を `YYYY-MM-DD` にする。
fn as_of_date(as_of: &str) -> Result<String> {
    let trimmed = as_of.trim();
    if trimmed.is_ascii()
        && trimmed.len() >= 8
        && trimmed.as_bytes()[..8].iter().all(u8::is_ascii_digit)
    {
        return Ok(format!(
            "{}-{}-{}",
            &trimmed[0..4],
            &trimmed[4..6],
            &trimmed[6..8]
        ));
    }
    if trimmed.is_ascii()
        && trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed
            .bytes()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return Ok(trimmed.to_owned());
    }
    anyhow::bail!("as_of の形式が不明: {as_of}");
}

/// 列見出しの役割。月表記が無いときの期末日の組み立てに使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnRole {
    CurrentQuarter,
    NextQuarter,
    CurrentYear,
    NextYear,
}

fn column_role(label: &str) -> Option<ColumnRole> {
    let lower = label.to_ascii_lowercase();
    let quarter = lower.contains("qtr") || lower.contains("quarter");
    let current = lower.contains("current");
    let next = lower.contains("next");
    match (quarter, current, next) {
        (true, true, _) => Some(ColumnRole::CurrentQuarter),
        (true, false, true) => Some(ColumnRole::NextQuarter),
        (false, true, _) => Some(ColumnRole::CurrentYear),
        (false, false, true) => Some(ColumnRole::NextYear),
        _ => None,
    }
}

/// 期末日が変わったとみなすまでの猶予（日）。
///
/// 期末日から 25 日以内なら「まだ前期のまま」とみなす。月表記のある実ページ
/// 1108 枚で当てはめると、四半期 91%、年度 97% で一致した。
const ROLLOVER_GRACE_DAYS: i64 = 25;

/// 列の期末日を埋める。
///
/// 見出しに月がある列はそのまま使う。無い列は、呼び出し側が渡した
/// 年度末月から組み立てる（`fiscal_year_end_month = None` なら**推測しない**）。
fn assign_fiscal_periods(
    tables: &mut [RawTable],
    as_of: NaiveDate,
    fiscal_year_end_month: Option<u32>,
) {
    let Some(fiscal_year_end_month) = fiscal_year_end_month else {
        return;
    };
    if !(1..=12).contains(&fiscal_year_end_month) {
        return;
    }
    for table in tables.iter_mut() {
        for column in table
            .columns
            .iter_mut()
            .filter(|column| column.fiscal_period.is_none())
        {
            let Some(role) = column_role(&column.label) else {
                continue;
            };
            let Some(period) = estimated_period(as_of, fiscal_year_end_month, role) else {
                continue;
            };
            column.fiscal_period = Some(period);
            column.estimated = true;
        }
    }
}

/// 月表記の無い列の期末日を、年度末月から組み立てる。
///
/// 四半期は年度末月と同じ「3 ヶ月グリッド」上の直近（または直後）の月末。
/// 期末日から [`ROLLOVER_GRACE_DAYS`] 以内なら前期のままとする。
fn estimated_period(
    as_of: NaiveDate,
    fiscal_year_end_month: u32,
    role: ColumnRole,
) -> Option<String> {
    let step = match role {
        ColumnRole::CurrentQuarter | ColumnRole::NextQuarter => 3,
        ColumnRole::CurrentYear | ColumnRole::NextYear => 12,
    };
    let (previous, next) = grid_ends(as_of, fiscal_year_end_month, step);
    let current = match previous {
        Some(previous) if (as_of - previous).num_days() <= ROLLOVER_GRACE_DAYS => previous,
        _ => next?,
    };
    let end = match role {
        ColumnRole::CurrentQuarter | ColumnRole::CurrentYear => current,
        ColumnRole::NextQuarter => add_months(current, 3)?,
        ColumnRole::NextYear => add_months(current, 12)?,
    };
    Some(end.format("%Y-%m-%d").to_string())
}

/// 年度末月から作る期末日のグリッドで、`as_of` 以前の直近と以後の直近を返す。
///
/// `step = 3` なら四半期、`step = 12` なら年度。
fn grid_ends(
    as_of: NaiveDate,
    fiscal_year_end_month: u32,
    step: i32,
) -> (Option<NaiveDate>, Option<NaiveDate>) {
    let mut previous: Option<NaiveDate> = None;
    let mut next: Option<NaiveDate> = None;
    for offset in -8..=8 {
        let (year, month) = shift_month(as_of.year(), fiscal_year_end_month, -step * offset);
        let Some(end) = month_end(year, month) else {
            continue;
        };
        if end <= as_of {
            if previous.is_none_or(|value| end > value) {
                previous = Some(end);
            }
        } else if next.is_none_or(|value| end < value) {
            next = Some(end);
        }
    }
    (previous, next)
}

fn month_end(year: i32, month: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, last_day(year, month))
}

fn add_months(date: NaiveDate, delta: i32) -> Option<NaiveDate> {
    let (year, month) = shift_month(date.year(), date.month(), delta);
    month_end(year, month)
}

/// 年月を `delta` ヶ月ずらす。月は 1〜12。
fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let zero_based = year * 12 + month as i32 - 1 + delta;
    (
        zero_based.div_euclid(12),
        (zero_based.rem_euclid(12) + 1) as u32,
    )
}

/// 月表記のある `Current Year` 見出しから年度末月を読む（集計用）。
///
/// `Earnings Est` 表の見出しだけを見る。月表記が無ければ `None`。
pub fn current_year_month(html: &str) -> Option<u32> {
    let document = Html::parse_document(html);
    let mut fallback = None;
    for table in document.select(&TABLE_SELECTOR).filter_map(parse_table) {
        for column in &table.columns {
            if column_role(&column.label) != Some(ColumnRole::CurrentYear) {
                continue;
            }
            let Some(month) = month_from_label(&column.label) else {
                continue;
            };
            if table.title == TableTitle::Earnings {
                return Some(month);
            }
            fallback.get_or_insert(month);
        }
    }
    fallback
}

/// 月の並びから年度末月を決める。最頻月。同数なら小さい月（決定的にする）。
pub fn fiscal_year_end_month(months: impl IntoIterator<Item = u32>) -> Option<u32> {
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for month in months {
        if (1..=12).contains(&month) {
            *counts.entry(month).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(month, count)| (*count, std::cmp::Reverse(*month)))
        .map(|(month, _)| month)
}

fn convert(tables: Vec<RawTable>, ticker: &str, as_of: &str) -> ParsedQae {
    let ticker = ticker.trim().to_ascii_lowercase();
    let mut estimate_points = Vec::new();
    let mut revision_counts = Vec::new();

    for table in tables {
        match table.title {
            TableTitle::Earnings => {
                collect_estimates(
                    &table,
                    &ticker,
                    as_of,
                    TableKind::Earnings,
                    &mut estimate_points,
                );
            }
            TableTitle::Revenue => {
                collect_estimates(
                    &table,
                    &ticker,
                    as_of,
                    TableKind::Revenue,
                    &mut estimate_points,
                );
            }
            TableTitle::Trends => collect_trends(&table, &ticker, as_of, &mut estimate_points),
            TableTitle::Revisions => {
                collect_revisions(&table, &ticker, as_of, &mut revision_counts)
            }
        }
    }

    ParsedQae {
        estimate_points,
        revision_counts,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableKind {
    Earnings,
    Revenue,
}

fn collect_estimates(
    table: &RawTable,
    ticker: &str,
    as_of: &str,
    kind: TableKind,
    out: &mut Vec<EstimatePoint>,
) {
    for (index, column) in table.columns.iter().enumerate() {
        let Some(fiscal_period) = &column.fiscal_period else {
            continue;
        };
        let count = table
            .rows
            .iter()
            .find(|(label, _)| label.starts_with("no. of analysts"))
            .and_then(|(_, cells)| cells.get(index))
            .and_then(|text| parse_count(text));

        for (label, cells) in &table.rows {
            let metric = match kind {
                TableKind::Earnings => earnings_metric(label),
                TableKind::Revenue => revenue_metric(label),
            };
            let Some(metric) = metric else {
                continue;
            };
            let value = cells.get(index).and_then(|text| parse_number(text));
            let (unit, currency) = match metric {
                Metric::EpsMean | Metric::EpsHigh | Metric::EpsLow | Metric::EpsMedian => {
                    ("per_share", Some("USD".to_owned()))
                }
                Metric::RevMean | Metric::RevHigh | Metric::RevLow => {
                    ("currency", Some("USD".to_owned()))
                }
                Metric::EpsN | Metric::RevN => ("count", None),
                _ => ("count", None),
            };
            out.push(EstimatePoint {
                id: None,
                raw_id: 0,
                source: SOURCE.to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: fiscal_period.clone(),
                period_type: column.period_type.clone(),
                fiscal_period_estimated: column.estimated,
                metric,
                lag_days: 0,
                value,
                unit: unit.to_owned(),
                currency,
                num_estimates: if matches!(metric, Metric::EpsN | Metric::RevN) {
                    None
                } else {
                    count
                },
            });
        }
    }
}

fn earnings_metric(label: &str) -> Option<Metric> {
    if label.starts_with("avg") {
        Some(Metric::EpsMean)
    } else if label.starts_with("no. of analysts") {
        Some(Metric::EpsN)
    } else if label.starts_with("low estimate") {
        Some(Metric::EpsLow)
    } else if label.starts_with("high estimate") {
        Some(Metric::EpsHigh)
    } else {
        None
    }
}

fn revenue_metric(label: &str) -> Option<Metric> {
    if label.starts_with("avg") {
        Some(Metric::RevMean)
    } else if label.starts_with("no. of analysts") {
        Some(Metric::RevN)
    } else if label.starts_with("low estimate") {
        Some(Metric::RevLow)
    } else if label.starts_with("high estimate") {
        Some(Metric::RevHigh)
    } else {
        None
    }
}

fn collect_trends(table: &RawTable, ticker: &str, as_of: &str, out: &mut Vec<EstimatePoint>) {
    for (index, column) in table.columns.iter().enumerate() {
        let Some(fiscal_period) = &column.fiscal_period else {
            continue;
        };
        let count = table
            .rows
            .iter()
            .find(|(label, _)| label.starts_with("no. of analysts"))
            .and_then(|(_, cells)| cells.get(index))
            .and_then(|text| parse_count(text));

        for (label, cells) in &table.rows {
            let Some(lag_days) = trend_lag(label) else {
                continue;
            };
            let value = cells.get(index).and_then(|text| parse_number(text));
            out.push(EstimatePoint {
                id: None,
                raw_id: 0,
                source: SOURCE.to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: fiscal_period.clone(),
                period_type: column.period_type.clone(),
                fiscal_period_estimated: column.estimated,
                metric: Metric::EpsMean,
                lag_days,
                value,
                unit: "per_share".to_owned(),
                currency: Some("USD".to_owned()),
                num_estimates: count,
            });
        }
    }
}

fn trend_lag(label: &str) -> Option<i64> {
    // `Current Estimate` は `Earnings Est` の `Avg. Estimate` と同じ値・同じ
    // `lag_days=0` になる。**重複して書かない**（N を持つ Earnings 側を残す）。
    if label.starts_with("7 days ago") {
        Some(7)
    } else if label.starts_with("30 days ago") {
        Some(30)
    } else if label.starts_with("60 days ago") {
        Some(60)
    } else if label.starts_with("90 days ago") {
        Some(90)
    } else {
        None
    }
}

fn collect_revisions(table: &RawTable, ticker: &str, as_of: &str, out: &mut Vec<RevisionCount>) {
    for (index, column) in table.columns.iter().enumerate() {
        let Some(fiscal_period) = &column.fiscal_period else {
            continue;
        };

        // 行が存在しない窓は作らない。行があって値が `N/A` なら `None` を残す。
        struct WindowRows {
            days: i64,
            up: Option<Option<i64>>,
            down: Option<Option<i64>>,
        }
        let windows = [
            WindowRows {
                days: 7,
                up: row_value(table, "up last 7 days", index),
                down: None,
            },
            WindowRows {
                days: 30,
                up: row_value(table, "up last 30 days", index),
                down: row_value(table, "down last 30 days", index),
            },
            WindowRows {
                days: 90,
                up: None,
                down: row_value(table, "down last 90 days", index),
            },
        ];
        for window in windows {
            if window.up.is_none() && window.down.is_none() {
                continue;
            }
            out.push(RevisionCount {
                id: None,
                raw_id: 0,
                source: SOURCE.to_owned(),
                ticker: ticker.to_owned(),
                as_of: as_of.to_owned(),
                fiscal_period: fiscal_period.clone(),
                period_type: column.period_type.clone(),
                fiscal_period_estimated: column.estimated,
                window_days: window.days,
                up_count: window.up.flatten(),
                down_count: window.down.flatten(),
            });
        }
    }
}

/// 行が存在する場合だけ `Some` を返す（存在しない行と `N/A` を区別する）。
fn row_value(table: &RawTable, label: &str, index: usize) -> Option<Option<i64>> {
    table
        .rows
        .iter()
        .find(|(row_label, _)| row_label.starts_with(label))
        .map(|(_, cells)| cells.get(index).and_then(|text| parse_count(text)))
}

/// `0.78` / `6.38B` / `1,234` / `N/A` / 空セルを解釈する。
///
/// `N/A`・空・`--` は `None`。**0 にしない。**
fn parse_number(text: &str) -> Option<f64> {
    let text = normalize_ws(text).replace(',', "");
    if text.is_empty() || text == "--" || text == "-" {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    if upper == "N/A" || upper == "NA" {
        return None;
    }

    let (body, multiplier) = match upper.chars().last()? {
        'B' => (&text[..text.len() - 1], 1_000_000_000.0),
        'M' => (&text[..text.len() - 1], 1_000_000.0),
        'K' => (&text[..text.len() - 1], 1_000.0),
        'T' => (&text[..text.len() - 1], 1_000_000_000_000.0),
        _ => (text.as_str(), 1.0),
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

    const HTML_2003: &str = include_str!("fixtures/qae_2003_10_08.html");
    const HTML_2007: &str = include_str!("fixtures/qae_2007_01_03.html");
    const HTML_2012: &str = include_str!("fixtures/qae_2012_10_25.html");

    /// 年度末月を渡さない版（月表記の無い列は落ちる）。
    fn parse_qae(html: &str, ticker: &str, as_of: &str) -> Result<ParsedQae> {
        parse_qae_with_fiscal_year_end(html, ticker, as_of, None)
    }

    fn point<'a>(
        parsed: &'a ParsedQae,
        fiscal_period: &str,
        metric: Metric,
        lag_days: i64,
    ) -> &'a EstimatePoint {
        parsed
            .estimate_points
            .iter()
            .find(|point| {
                point.fiscal_period == fiscal_period
                    && point.metric == metric
                    && point.lag_days == lag_days
            })
            .unwrap_or_else(|| panic!("point not found: {fiscal_period} {metric:?} lag={lag_days}"))
    }

    fn typed_point<'a>(
        parsed: &'a ParsedQae,
        fiscal_period: &str,
        period_type: &str,
        metric: Metric,
        lag_days: i64,
    ) -> &'a EstimatePoint {
        parsed
            .estimate_points
            .iter()
            .find(|point| {
                point.fiscal_period == fiscal_period
                    && point.period_type == period_type
                    && point.metric == metric
                    && point.lag_days == lag_days
            })
            .unwrap_or_else(|| {
                panic!("point not found: {fiscal_period} {period_type} {metric:?} lag={lag_days}")
            })
    }

    fn revision<'a>(
        parsed: &'a ParsedQae,
        fiscal_period: &str,
        window_days: i64,
    ) -> &'a RevisionCount {
        parsed
            .revision_counts
            .iter()
            .find(|row| {
                row.fiscal_period == fiscal_period
                    && row.window_days == window_days
                    && row.period_type == "Q"
            })
            .unwrap_or_else(|| panic!("revision not found: {fiscal_period} {window_days}"))
    }

    /// 2007-01-03 の実ページ。Current Qtr = Dec-06。
    #[test]
    fn parse_qae_2007() -> Result<()> {
        let parsed = parse_qae(HTML_2007, "aapl", "20070103000000")?;
        assert_eq!(parsed.estimate_points[0].as_of, "2007-01-03");

        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsMean, 0).value,
            Some(0.78)
        );
        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsMean, 0).num_estimates,
            Some(24)
        );
        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsN, 0).value,
            Some(24.0)
        );
        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsLow, 0).value,
            Some(0.70)
        );
        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsHigh, 0).value,
            Some(0.83)
        );
        assert_eq!(
            point(&parsed, "2006-12-31", Metric::EpsMean, 90).value,
            Some(0.77)
        );

        let up_7 = revision(&parsed, "2006-12-31", 7);
        assert_eq!(up_7.up_count, Some(1));
        assert_eq!(up_7.down_count, None);
        let thirty = revision(&parsed, "2006-12-31", 30);
        assert_eq!(thirty.up_count, Some(4));
        assert_eq!(thirty.down_count, Some(0));
        let ninety = revision(&parsed, "2006-12-31", 90);
        assert_eq!(ninety.up_count, None);
        assert_eq!(ninety.down_count, Some(0));
        Ok(())
    }

    /// 2003-10-08 の実ページ。列見出しに期末月が無いので、年度末月（9）で組み立てる。
    ///
    /// AAPL の 2003 年度は 9 月終わり。Current Qtr は決算発表前の Q4（= 年度末）で、
    /// Current Year も同じ 2003-09-30、Next Year が 2004-09-30 になる。
    #[test]
    fn parse_qae_2003_uses_fiscal_year_end_month() -> Result<()> {
        let parsed = parse_qae_with_fiscal_year_end(HTML_2003, "aapl", "20031008222533", Some(9))?;
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "Q", Metric::EpsMean, 0).value,
            Some(0.07)
        );
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "Q", Metric::EpsN, 0).value,
            Some(12.0)
        );
        assert_eq!(
            typed_point(&parsed, "2003-12-31", "Q", Metric::EpsMean, 0).value,
            Some(0.13)
        );
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "FY", Metric::EpsMean, 0).value,
            Some(0.19)
        );
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "FY", Metric::EpsN, 0).value,
            Some(13.0)
        );
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "FY", Metric::EpsLow, 0).value,
            Some(0.17)
        );
        assert_eq!(
            typed_point(&parsed, "2003-09-30", "FY", Metric::EpsHigh, 0).value,
            Some(0.20)
        );
        assert_eq!(
            typed_point(&parsed, "2004-09-30", "FY", Metric::EpsMean, 0).value,
            Some(0.35)
        );
        // 推定した列の行だけフラグが立つ。
        assert!(
            parsed
                .estimate_points
                .iter()
                .all(|point| point.fiscal_period_estimated)
        );
        assert!(
            parsed
                .revision_counts
                .iter()
                .all(|revision| revision.fiscal_period_estimated)
        );
        Ok(())
    }

    /// 年度末月が無ければ**推測しない**（列ごと落とす）。
    #[test]
    fn parse_qae_2003_without_fiscal_year_end_does_not_guess() -> Result<()> {
        let parsed = parse_qae(HTML_2003, "aapl", "20031008222533")?;
        assert!(parsed.estimate_points.is_empty());
        assert!(parsed.revision_counts.is_empty());
        Ok(())
    }

    /// 2012-10-25 の実ページ。`Sep 12` 形式の見出しを読む。
    #[test]
    fn parse_qae_2012() -> Result<()> {
        let parsed = parse_qae(HTML_2012, "aapl", "20121025150903")?;
        assert_eq!(
            point(&parsed, "2012-09-30", Metric::EpsMean, 0).value,
            Some(8.75)
        );
        assert_eq!(
            point(&parsed, "2012-09-30", Metric::EpsN, 0).value,
            Some(47.0)
        );
        assert_eq!(
            point(&parsed, "2012-09-30", Metric::EpsLow, 0).value,
            Some(8.00)
        );
        assert_eq!(
            point(&parsed, "2012-09-30", Metric::EpsHigh, 0).value,
            Some(9.68)
        );
        // 2012-09-30 は Q と FY が同じ期末日。パーサは両方を返し、DB の一意制約も
        // v2 からは `period_type` を含むので両方が残る。
        let fy = parsed
            .estimate_points
            .iter()
            .find(|point| {
                point.fiscal_period == "2012-09-30"
                    && point.period_type == "FY"
                    && point.metric == Metric::EpsMean
                    && point.lag_days == 0
            })
            .expect("FY point");
        assert_eq!(fy.value, Some(44.29));
        Ok(())
    }

    /// 同じ期末日でも revision_count は period_type で区別される。
    #[test]
    fn revisions_keep_period_type() -> Result<()> {
        let parsed = parse_qae(HTML_2012, "aapl", "20121025150903")?;
        let types: Vec<&str> = parsed
            .revision_counts
            .iter()
            .filter(|row| row.fiscal_period == "2012-09-30")
            .map(|row| row.period_type.as_str())
            .collect();
        assert!(types.contains(&"Q"));
        assert!(types.contains(&"FY"));
        Ok(())
    }

    /// 見出しに月があるページは推定しない（フラグは立たない）。
    #[test]
    fn explicit_month_pages_are_not_estimated() -> Result<()> {
        for html in [HTML_2007, HTML_2012] {
            let parsed = parse_qae(html, "aapl", "20070103000000")?;
            assert!(
                parsed
                    .estimate_points
                    .iter()
                    .all(|point| !point.fiscal_period_estimated)
            );
            assert!(
                parsed
                    .revision_counts
                    .iter()
                    .all(|revision| !revision.fiscal_period_estimated)
            );
        }
        Ok(())
    }

    #[test]
    fn na_becomes_none() -> Result<()> {
        let parsed = parse_qae(HTML_2012, "aapl", "20121025150903")?;
        let ninetieth = revision(&parsed, "2012-09-30", 90);
        assert_eq!(ninetieth.down_count, None);
        assert_eq!(ninetieth.up_count, None);
        assert_eq!(parse_number("N/A"), None);
        assert_eq!(parse_number(""), None);
        assert_eq!(parse_number("   "), None);
        Ok(())
    }

    #[test]
    fn fiscal_period_month_end() {
        assert_eq!(
            period_end_from_label("Current Qtr Dec-06").as_deref(),
            Some("2006-12-31")
        );
        assert_eq!(
            period_end_from_label("Next Year Sep-08").as_deref(),
            Some("2008-09-30")
        );
        assert_eq!(
            period_end_from_label("Current Qtr. Sep 12").as_deref(),
            Some("2012-09-30")
        );
        assert_eq!(
            period_end_from_label("Current Year Sep 2013").as_deref(),
            Some("2013-09-30")
        );
        assert_eq!(period_end_from_label("Current Qtr"), None);
    }

    /// 月表記の無い列の組み立て。決算発表前の猶予（25 日）で前期に残る。
    #[test]
    fn estimates_periods_from_fiscal_year_end() -> Result<()> {
        let date =
            |text: &str| NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|e| e.to_string());
        let period = |text: &str, role: ColumnRole| {
            estimated_period(date(text).expect("date"), 9, role).expect("period")
        };

        // 2003-10-08 は 9 月末から 8 日。前期のまま。
        assert_eq!(
            period("2003-10-08", ColumnRole::CurrentQuarter),
            "2003-09-30"
        );
        assert_eq!(period("2003-10-08", ColumnRole::CurrentYear), "2003-09-30");
        assert_eq!(period("2003-10-08", ColumnRole::NextQuarter), "2003-12-31");
        assert_eq!(period("2003-10-08", ColumnRole::NextYear), "2004-09-30");

        // 四半期の途中（2004-02-15）は次の四半期末とその年度末。
        assert_eq!(
            period("2004-02-15", ColumnRole::CurrentQuarter),
            "2004-03-31"
        );
        assert_eq!(period("2004-02-15", ColumnRole::CurrentYear), "2004-09-30");
        assert_eq!(period("2004-02-15", ColumnRole::NextYear), "2005-09-30");

        // 26 日を超えたら次の期へ送る。
        assert_eq!(
            period("2003-10-26", ColumnRole::CurrentQuarter),
            "2003-12-31"
        );
        assert_eq!(period("2003-10-26", ColumnRole::CurrentYear), "2004-09-30");
        Ok(())
    }

    /// Next Qtr が Current Year と同じ期末日になるのは正しい（Q4 = 年度末）。
    #[test]
    fn next_quarter_can_equal_fiscal_year_end() {
        let as_of = NaiveDate::from_ymd_opt(2003, 7, 5).expect("date");
        assert_eq!(
            estimated_period(as_of, 9, ColumnRole::CurrentQuarter).as_deref(),
            Some("2003-06-30")
        );
        assert_eq!(
            estimated_period(as_of, 9, ColumnRole::NextQuarter).as_deref(),
            Some("2003-09-30")
        );
        assert_eq!(
            estimated_period(as_of, 9, ColumnRole::CurrentYear).as_deref(),
            Some("2003-09-30")
        );
    }

    /// 年度末月は最頻値。同数なら小さい月（決定的にする）。
    #[test]
    fn fiscal_year_end_month_is_mode() {
        assert_eq!(fiscal_year_end_month([9, 9, 12].into_iter()), Some(9));
        assert_eq!(fiscal_year_end_month([12, 9].into_iter()), Some(9));
        assert_eq!(fiscal_year_end_month(std::iter::empty()), None);
        assert_eq!(fiscal_year_end_month([0, 13].into_iter()), None);
    }

    #[test]
    fn reads_current_year_month_from_header() {
        assert_eq!(current_year_month(HTML_2007), Some(9));
        assert_eq!(current_year_month(HTML_2012), Some(9));
        assert_eq!(current_year_month(HTML_2003), None);
    }

    #[test]
    fn parses_units_and_commas() {
        assert_eq!(parse_number("6.38B"), Some(6_380_000_000.0));
        assert_eq!(parse_number("1.2M"), Some(1_200_000.0));
        assert_eq!(parse_number("1,234"), Some(1234.0));
        assert_eq!(parse_number("-0.15"), Some(-0.15));
        assert_eq!(parse_number("(0.15)"), Some(-0.15));
        assert_eq!(parse_count("47.00"), Some(47));
    }
}
