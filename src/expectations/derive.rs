//! L1 → L2 の派生系列（2-1〜2-4）。
//!
//! 計算は `&[EstimatePoint]` / `&[RevisionCount]` を受ける純関数に閉じ、
//! ファイル書き出し（[`write_jsonl`]）は別関数に分ける。
//!
//! **分割調整はしない。** `split_factor` が空のため、値はその当時の株価基準の
//! 生値である。分割らしき段差は検出して README に列挙するが、断定はしない。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::expectations::model::{EstimatePoint, Metric, RevisionCount};

/// 水準（2-1）。
pub const INDICATOR_LEVEL: &str = "2-1";
/// 改定の方向・幅（2-2）。
pub const INDICATOR_REVISION: &str = "2-2";
/// 分散近似（2-3）。
pub const INDICATOR_DISPERSION: &str = "2-3";
/// 上方・下方修正比率（2-4）。
pub const INDICATOR_REVISION_RATIO: &str = "2-4";

/// 出力順もこの順に固定する。
pub const ALL_INDICATORS: [&str; 4] = [
    INDICATOR_LEVEL,
    INDICATOR_REVISION,
    INDICATOR_DISPERSION,
    INDICATOR_REVISION_RATIO,
];

/// 2-2 で比較する lag。**存在するものだけ**出す。
const REVISION_LAGS: [i64; 4] = [7, 30, 60, 90];

/// 管理図の平均範囲の定数 `d2(N)`。添字は N-2（N=2..10）。
const D2_TABLE: [f64; 9] = [
    1.128, 1.693, 2.059, 2.326, 2.534, 2.704, 2.847, 2.970, 3.078,
];

/// N>10 で頭打ちにする値。近似の限界は README に書く。
const D2_CAP: f64 = 3.078;

/// 分割らしき段差とみなす相対誤差（±4%）。
const SPLIT_TOLERANCE: f64 = 0.04;

/// 分割比率として認める整数の上限（桁外れの比を拾わない）。
const SPLIT_MAX_FACTOR: f64 = 30.0;

/// 分割判定に使う最小の絶対値。0 近傍の比はノイズになる。
const SPLIT_MIN_ABS: f64 = 0.1;

/// `(ticker, as_of, fiscal_period, period_type, source)`。行の安定ソートに使う。
///
/// ファイルは銘柄ごとに分かれるが、内部の並びは
/// `(as_of, fiscal_period, period_type, source, lag_days)` に従う。
/// 銘柄を先頭に置いても、1 ファイル内では銘柄が一定なので同じ順序になる。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SeriesKey {
    ticker: String,
    as_of: String,
    fiscal_period: String,
    period_type: String,
    source: String,
}

impl SeriesKey {
    fn from_point(point: &EstimatePoint) -> Self {
        Self {
            ticker: point.ticker.clone(),
            as_of: point.as_of.clone(),
            fiscal_period: point.fiscal_period.clone(),
            period_type: point.period_type.clone(),
            source: point.source.clone(),
        }
    }
}

/// 2-1 の 1 行。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LevelRow {
    pub indicator: &'static str,
    pub ticker: String,
    pub as_of: String,
    pub fiscal_period: String,
    pub period_type: String,
    /// 期末日を年度末月から推定したか（2003-2004 のページ）。
    pub fiscal_period_estimated: bool,
    pub source: String,
    pub metric: &'static str,
    pub value: Option<f64>,
    pub num_estimates: Option<i64>,
    pub currency: Option<String>,
}

/// 2-2 の 1 行。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RevisionRow {
    pub indicator: &'static str,
    pub ticker: String,
    pub as_of: String,
    pub fiscal_period: String,
    pub period_type: String,
    /// 期末日を年度末月から推定したか（2003-2004 のページ）。
    pub fiscal_period_estimated: bool,
    pub source: String,
    pub lag_days: i64,
    pub level: Option<f64>,
    pub prev: Option<f64>,
    pub delta: Option<f64>,
    pub pct_change: Option<f64>,
}

/// 2-3 の 1 行。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DispersionRow {
    pub indicator: &'static str,
    pub ticker: String,
    pub as_of: String,
    pub fiscal_period: String,
    pub period_type: String,
    /// 期末日を年度末月から推定したか（2003-2004 のページ）。
    pub fiscal_period_estimated: bool,
    pub source: String,
    pub mean: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub num_estimates: Option<i64>,
    pub range_over_mean: Option<f64>,
    pub sigma_hat_range: Option<f64>,
    pub d2: Option<f64>,
}

/// 2-4 の 1 行。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RevisionRatioRow {
    pub indicator: &'static str,
    pub ticker: String,
    pub as_of: String,
    pub fiscal_period: String,
    pub period_type: String,
    /// 期末日を年度末月から推定したか（2003-2004 のページ）。
    pub fiscal_period_estimated: bool,
    pub source: String,
    pub window_days: i64,
    pub up: Option<i64>,
    pub down: Option<i64>,
    pub total: Option<i64>,
    pub ratio: Option<f64>,
    pub net: Option<i64>,
}

/// 分割らしき段差の 1 グループ（同一銘柄・同一境界日・同一比率）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SplitCandidate {
    pub ticker: String,
    /// 段差の直後の観測日（この as_of を境に飛ぶ）。
    pub as_of: String,
    /// 段差の直前の観測日（複数系列のうち最も古いもの）。
    pub previous_as_of: String,
    /// 見かけの比率。`1/7` または `2` のような整数表現。
    pub ratio: String,
    /// 実測比の中央値（確認用。`ratio` へ丸める前の値）。
    pub observed_ratio: f64,
    /// 同じ段差を示した系列（fiscal_period × period_type × source）の数。
    pub series: usize,
}

/// 指標指定を解釈する。`all` かカンマ区切りの `2-1`〜`2-4`。
///
/// 返す順は [`ALL_INDICATORS`] の順に固定する（入力順に依存しない）。
pub fn parse_indicators(spec: &str) -> Result<Vec<&'static str>> {
    let mut requested: BTreeSet<&'static str> = BTreeSet::new();
    for raw in spec
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        if raw == "all" {
            requested.extend(ALL_INDICATORS);
            continue;
        }
        match ALL_INDICATORS.iter().find(|name| **name == raw) {
            Some(name) => {
                requested.insert(*name);
            }
            None => anyhow::bail!("未知の指標: {raw}（2-1,2-2,2-3,2-4,all）"),
        }
    }
    if requested.is_empty() {
        anyhow::bail!("指標が空（--indicator 2-1,2-2,2-3,2-4 または all）");
    }
    Ok(ALL_INDICATORS
        .into_iter()
        .filter(|name| requested.contains(name))
        .collect())
}

/// 管理図の平均範囲の定数 `d2(N)`。
///
/// N=2..10 は実表、N>10 は 3.078 で頭打ち、N<2 は `None`。
/// この頭打ちは近似であり、N が大きいほど誤差が増える（README に明記）。
pub fn d2_for(n: i64) -> Option<f64> {
    if n < 2 {
        return None;
    }
    if n <= 10 {
        return Some(D2_TABLE[(n - 2) as usize]);
    }
    Some(D2_CAP)
}

/// 2-1 水準。`lag_days = 0` の `eps_mean` のみ。
///
/// `num_estimates` は同じキーの `eps_n` の値から引く（`eps_mean.num_estimates`
/// 列は使わない。設計どおり `eps_n` を正とする）。
pub fn level_rows(points: &[EstimatePoint]) -> Vec<LevelRow> {
    let mut estimates: BTreeMap<SeriesKey, Option<i64>> = BTreeMap::new();
    for point in points {
        if point.metric == Metric::EpsN && point.lag_days == 0 {
            estimates.insert(SeriesKey::from_point(point), count_value(point.value));
        }
    }

    let mut rows = Vec::new();
    for point in points {
        if point.metric != Metric::EpsMean || point.lag_days != 0 {
            continue;
        }
        let key = SeriesKey::from_point(point);
        rows.push(LevelRow {
            indicator: INDICATOR_LEVEL,
            ticker: point.ticker.clone(),
            as_of: point.as_of.clone(),
            fiscal_period: point.fiscal_period.clone(),
            period_type: point.period_type.clone(),
            fiscal_period_estimated: point.fiscal_period_estimated,
            source: point.source.clone(),
            metric: "eps_mean",
            value: point.value,
            num_estimates: estimates.get(&key).copied().flatten(),
            currency: point.currency.clone(),
        });
    }
    rows.sort_by(|a, b| {
        (
            &a.ticker,
            &a.as_of,
            &a.fiscal_period,
            &a.period_type,
            &a.source,
        )
            .cmp(&(
                &b.ticker,
                &b.as_of,
                &b.fiscal_period,
                &b.period_type,
                &b.source,
            ))
    });
    rows
}

/// 2-2 改定の方向・幅。同じキーの `lag_days = N` と `0` の差。
///
/// N は 7/30/60/90 で、**存在するものだけ**出す。`prev` が 0 なら
/// `pct_change` は `null`。欠測は行ごと消さず `null` で残す。
pub fn revision_rows(points: &[EstimatePoint]) -> Vec<RevisionRow> {
    let mut by_key: BTreeMap<SeriesKey, BTreeMap<i64, Option<f64>>> = BTreeMap::new();
    let mut estimated: BTreeMap<SeriesKey, bool> = BTreeMap::new();
    for point in points {
        if point.metric != Metric::EpsMean {
            continue;
        }
        if point.lag_days != 0 && !REVISION_LAGS.contains(&point.lag_days) {
            continue;
        }
        let key = SeriesKey::from_point(point);
        by_key
            .entry(key.clone())
            .or_default()
            .insert(point.lag_days, point.value);
        if point.fiscal_period_estimated {
            estimated.insert(key, true);
        }
    }

    let mut rows = Vec::new();
    for (key, lags) in by_key {
        let Some(prev) = lags.get(&0).copied() else {
            continue;
        };
        for lag in REVISION_LAGS {
            let Some(level) = lags.get(&lag).copied() else {
                continue;
            };
            let delta = match (level, prev) {
                (Some(level), Some(prev)) => Some(level - prev),
                _ => None,
            };
            let pct_change = match (delta, prev) {
                (Some(delta), Some(prev)) if prev != 0.0 => Some(delta / prev.abs()),
                _ => None,
            };
            rows.push(RevisionRow {
                indicator: INDICATOR_REVISION,
                ticker: key.ticker.clone(),
                as_of: key.as_of.clone(),
                fiscal_period: key.fiscal_period.clone(),
                period_type: key.period_type.clone(),
                fiscal_period_estimated: estimated.get(&key).copied().unwrap_or(false),
                source: key.source.clone(),
                lag_days: lag,
                level,
                prev,
                delta,
                pct_change,
            });
        }
    }
    rows.sort_by(|a, b| {
        (
            &a.ticker,
            &a.as_of,
            &a.fiscal_period,
            &a.period_type,
            &a.source,
            a.lag_days,
        )
            .cmp(&(
                &b.ticker,
                &b.as_of,
                &b.fiscal_period,
                &b.period_type,
                &b.source,
                b.lag_days,
            ))
    });
    rows
}

/// 2-3 分散。`lag_days = 0` の mean/high/low/eps_n を同じキーで突き合わせる。
///
/// high/low/mean/eps_n が揃わない行は**スキップせず `null` で出す**。
pub fn dispersion_rows(points: &[EstimatePoint]) -> Vec<DispersionRow> {
    #[derive(Default, Clone, Copy)]
    struct Parts {
        mean: Option<f64>,
        high: Option<f64>,
        low: Option<f64>,
        n: Option<f64>,
        estimated: bool,
    }

    let mut by_key: BTreeMap<SeriesKey, Parts> = BTreeMap::new();
    for point in points {
        if point.lag_days != 0 {
            continue;
        }
        let entry = by_key.entry(SeriesKey::from_point(point)).or_default();
        entry.estimated |= point.fiscal_period_estimated;
        match point.metric {
            Metric::EpsMean => entry.mean = point.value,
            Metric::EpsHigh => entry.high = point.value,
            Metric::EpsLow => entry.low = point.value,
            Metric::EpsN => entry.n = point.value,
            _ => {}
        }
    }

    let mut rows = Vec::new();
    for (key, parts) in by_key {
        let num_estimates = count_value(parts.n);
        let range = match (parts.high, parts.low) {
            (Some(high), Some(low)) => Some(high - low),
            _ => None,
        };
        let range_over_mean = match (range, parts.mean) {
            (Some(range), Some(mean)) if mean != 0.0 => Some(range / mean.abs()),
            _ => None,
        };
        let d2 = num_estimates.and_then(d2_for);
        let sigma_hat_range = match (range, d2) {
            (Some(range), Some(d2)) if d2 != 0.0 => Some(range / d2),
            _ => None,
        };
        rows.push(DispersionRow {
            indicator: INDICATOR_DISPERSION,
            ticker: key.ticker,
            as_of: key.as_of,
            fiscal_period: key.fiscal_period,
            period_type: key.period_type,
            fiscal_period_estimated: parts.estimated,
            source: key.source,
            mean: parts.mean,
            high: parts.high,
            low: parts.low,
            num_estimates,
            range_over_mean,
            sigma_hat_range,
            d2,
        });
    }
    rows.sort_by(|a, b| {
        (
            &a.ticker,
            &a.as_of,
            &a.fiscal_period,
            &a.period_type,
            &a.source,
        )
            .cmp(&(
                &b.ticker,
                &b.as_of,
                &b.fiscal_period,
                &b.period_type,
                &b.source,
            ))
    });
    rows
}

/// 2-4 上方・下方修正比率。`window_days` ごとに独立して出す。
///
/// **異なる窓をまたいで合算しない**（Zacks の 30 と Nasdaq の 28 は別物）。
pub fn revision_ratio_rows(revisions: &[RevisionCount]) -> Vec<RevisionRatioRow> {
    let mut rows: Vec<RevisionRatioRow> = revisions
        .iter()
        .map(|revision| {
            let total = match (revision.up_count, revision.down_count) {
                (Some(up), Some(down)) => Some(up + down),
                _ => None,
            };
            let ratio = match (revision.up_count, total) {
                (Some(up), Some(total)) if total > 0 => Some(up as f64 / total as f64),
                _ => None,
            };
            let net = match (revision.up_count, revision.down_count) {
                (Some(up), Some(down)) => Some(up - down),
                _ => None,
            };
            RevisionRatioRow {
                indicator: INDICATOR_REVISION_RATIO,
                ticker: revision.ticker.clone(),
                as_of: revision.as_of.clone(),
                fiscal_period: revision.fiscal_period.clone(),
                period_type: revision.period_type.clone(),
                fiscal_period_estimated: revision.fiscal_period_estimated,
                source: revision.source.clone(),
                window_days: revision.window_days,
                up: revision.up_count,
                down: revision.down_count,
                total,
                ratio,
                net,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        (
            &a.ticker,
            &a.as_of,
            &a.fiscal_period,
            &a.period_type,
            &a.source,
            a.window_days,
        )
            .cmp(&(
                &b.ticker,
                &b.as_of,
                &b.fiscal_period,
                &b.period_type,
                &b.source,
                b.window_days,
            ))
    });
    rows
}

/// 分割らしき段差を検出する。**断定ではない。**
///
/// 同じ `(ticker, source, fiscal_period, period_type)` の系列を as_of 順に並べ、
/// 隣り合う `eps_mean` の比がほぼ整数倍または整数分の 1（±4%）に飛ぶ箇所を拾う。
/// 同じ `(ticker, as_of, 比率)` は 1 グループにまとめる。
pub fn split_candidates(levels: &[LevelRow]) -> Vec<SplitCandidate> {
    type SeriesId = (String, String, String, String);
    type SeriesValues = Vec<(String, Option<f64>)>;

    /// 生の検出 1 件。
    struct Hit {
        ticker: String,
        previous_as_of: String,
        next_as_of: String,
        ratio: String,
        observed: f64,
    }

    let mut series: BTreeMap<SeriesId, SeriesValues> = BTreeMap::new();
    for row in levels {
        series
            .entry((
                row.ticker.clone(),
                row.source.clone(),
                row.fiscal_period.clone(),
                row.period_type.clone(),
            ))
            .or_default()
            .push((row.as_of.clone(), row.value));
    }

    let mut hits: Vec<Hit> = Vec::new();
    for ((ticker, _source, _fiscal, _period), mut values) in series {
        values.sort_by(|a, b| a.0.cmp(&b.0));
        for pair in values.windows(2) {
            let (previous_as_of, previous) = (&pair[0].0, pair[0].1);
            let (next_as_of, next) = (&pair[1].0, pair[1].1);
            let (Some(previous), Some(next)) = (previous, next) else {
                continue;
            };
            if !previous.is_finite() || !next.is_finite() || previous.abs() < SPLIT_MIN_ABS {
                continue;
            }
            let ratio = next / previous;
            let Some(label) = integer_factor(ratio) else {
                continue;
            };
            hits.push(Hit {
                ticker: ticker.clone(),
                previous_as_of: previous_as_of.clone(),
                next_as_of: next_as_of.clone(),
                ratio: label,
                observed: ratio,
            });
        }
    }

    let mut groups: BTreeMap<(String, String, String), Vec<Hit>> = BTreeMap::new();
    for hit in hits {
        groups
            .entry((
                hit.ticker.clone(),
                hit.next_as_of.clone(),
                hit.ratio.clone(),
            ))
            .or_default()
            .push(hit);
    }

    let mut candidates: Vec<SplitCandidate> = groups
        .into_iter()
        .map(|((ticker, as_of, ratio), hits)| {
            let mut observed: Vec<f64> = hits.iter().map(|hit| hit.observed).collect();
            observed.sort_by(f64::total_cmp);
            let middle = observed.len() / 2;
            let observed_ratio = if observed.len() % 2 == 1 {
                observed[middle]
            } else {
                (observed[middle - 1] + observed[middle]) / 2.0
            };
            let previous_as_of = hits
                .iter()
                .map(|hit| hit.previous_as_of.clone())
                .min()
                .unwrap_or_default();
            SplitCandidate {
                ticker,
                as_of,
                previous_as_of,
                ratio,
                observed_ratio,
                series: hits.len(),
            }
        })
        .collect();
    candidates
        .sort_by(|a, b| (&a.ticker, &a.as_of, &a.ratio).cmp(&(&b.ticker, &b.as_of, &b.ratio)));
    candidates
}

/// 比率が整数倍・整数分の 1 に近ければ、その表示文字列を返す。
fn integer_factor(ratio: f64) -> Option<String> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    if ratio >= 2.0 {
        let factor = ratio.round();
        if (2.0..=SPLIT_MAX_FACTOR).contains(&factor)
            && (ratio / factor - 1.0).abs() <= SPLIT_TOLERANCE
        {
            return Some(format!("{factor:.0}"));
        }
        return None;
    }
    if ratio <= 0.5 {
        let inverse = 1.0 / ratio;
        let factor = inverse.round();
        if (2.0..=SPLIT_MAX_FACTOR).contains(&factor)
            && (inverse / factor - 1.0).abs() <= SPLIT_TOLERANCE
        {
            return Some(format!("1/{factor:.0}"));
        }
    }
    None
}

/// JSONL を書く。**既存ファイルは上書き**（冪等）。書いた行数を返す。
///
/// 1 行 1 JSON、末尾に改行。入力の順序をそのまま使うため、呼び出し側が
/// 安定ソート済みの行を渡せば同じ入力からバイト一致の出力になる。
pub fn write_jsonl<T, I>(path: &Path, rows: I) -> Result<usize>
where
    T: Serialize,
    I: IntoIterator<Item = T>,
{
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    let mut count = 0_usize;
    for row in rows {
        serde_json::to_writer(&mut writer, &row)
            .with_context(|| format!("write {}", path.display()))?;
        writer
            .write_all(b"\n")
            .with_context(|| format!("write newline {}", path.display()))?;
        count += 1;
    }
    writer
        .flush()
        .with_context(|| format!("flush {}", path.display()))?;
    Ok(count)
}

/// `{derived_dir}/README.md` の中身を組み立てる。**純関数。**
///
/// 生成時刻を入れない（冪等性のため）。`indicators` はこの実行で書き出した指標。
pub fn render_readme(
    indicators: &[&'static str],
    tickers: &[String],
    levels: &[LevelRow],
    revisions: &[RevisionRow],
    dispersions: &[DispersionRow],
    revision_ratios: &[RevisionRatioRow],
    splits: &[SplitCandidate],
) -> String {
    let mut out = String::new();

    out.push_str("# 派生系列（2-1〜2-4）\n\n");
    out.push_str(
        "`article-collector expectations derive` が L1（SQLite）から生成する。\n\
         同じ入力なら同じバイト列になる（生成時刻は書かない）。\n\n",
    );

    out.push_str("## 重要: 分割未調整\n\n");
    out.push_str(
        "**このディレクトリの値は分割調整していない。** `split_factor` テーブルが空のため、\n\
         `eps_mean` などは**その当時の株価基準**の生値である。AAPL は 2014 年に 1:7 分割を\n\
         しているので、2003-2013 と 2014 以降の水準をそのまま並べると段差が出る。\n\
         時系列として読むときは、下の「分割らしき段差」を必ず確認すること。\n\n",
    );

    out.push_str("## 重要: 2003-2004 の期末月の推定\n\n");
    out.push_str(
        "**2003-2004 の 140 ページは期末月が表記されていないため、ティッカーの年度末月から\n\
         推定し、フラグを立てている**（`fiscal_period_estimated = true`）。年度末月は、同じ\n\
         銘柄の 2005 年以降のページにある `Current Year` の見出し（`Sep 12` など）の最頻月から\n\
         決めた。2005 年以降の行は `false`。推定した期末日は `as_of` と年度末月から組み立てて\n\
         いるので、実際の決算期と 1 四半期ずれることがある。\n\n",
    );

    out.push_str("## 指標の定義\n\n");
    out.push_str(
        "### 2-1 水準（`level`）\n\n\
         `lag_days = 0` の `eps_mean` をそのまま出す。`num_estimates` は同じ\n\
         `(source, ticker, as_of, fiscal_period, period_type)` の `eps_n` から引く。\n\n\
         ### 2-2 改定の方向・幅（`revision`）\n\n\
         同じキーの中で `lag_days = N` の値と `lag_days = 0` の値の差。\n\
         `delta = level - prev`、`pct_change = delta / |prev|`（`prev = 0` なら `null`）。\n\
         N は 7 / 30 / 60 / 90 で、存在するものだけ出す。\n\n\
         ### 2-3 分散（`dispersion`）\n\n\
         `range_over_mean = (high - low) / |mean|`（主指標。N 非依存）。\n\
         `sigma_hat_range = (high - low) / d2(N)`（副指標）。\n\
         `high` / `low` / `mean` / `eps_n` が揃わない行も**消さずに `null` で出す**。\n\n\
         ### 2-4 上方・下方修正比率（`revision_ratio`）\n\n\
         `total = up + down`、`ratio = up / total`（分母 0 なら `null`）、`net = up - down`。\n\
         **`window_days` は 7 / 28 / 30 / 60 / 90 をそのまま使い、異なる窓をまたいで合算しない。**\n\
         Zacks の 30 日と Nasdaq の 28 日は別の行として残る。\n\n",
    );

    out.push_str("## 分割らしき段差（未確認）\n\n");
    out.push_str(
        "同じ `(ticker, source, fiscal_period, period_type)` の系列で、隣り合う `as_of` の\n\
         `eps_mean` がほぼ整数倍または整数分の 1（±4%）に飛ぶ箇所を拾ったもの。\n\
         **分割の可能性があるというだけで、断定ではない。** 実際の分割か、業績予想の\n\
         大きな改定かをこの表だけでは区別できない。\n\n",
    );
    if splits.is_empty() {
        out.push_str("検出なし。\n\n");
    } else {
        let hit_series: usize = splits.iter().map(|split| split.series).sum();
        let _ = writeln!(
            out,
            "検出 {} グループ（系列の延べ {} 件）。\n",
            splits.len(),
            hit_series
        );
        out.push_str(
            "| ticker | as_of（段差の直後） | 比率 | 実測比（中央値） | 系列数 | 直前 as_of |\n",
        );
        out.push_str("| --- | --- | --- | ---: | ---: | --- |\n");
        for split in splits {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.4} | {} | {} |",
                split.ticker,
                split.as_of,
                split.ratio,
                split.observed_ratio,
                split.series,
                split.previous_as_of
            );
        }
        out.push('\n');
    }

    out.push_str("## 指標別・年別の行数\n\n");
    out.push_str("| 指標 | 年 | 行数 |\n| --- | --- | ---: |\n");
    for indicator in indicators {
        let counts = match *indicator {
            INDICATOR_LEVEL => year_counts(levels.iter().map(|row| row.as_of.as_str())),
            INDICATOR_REVISION => year_counts(revisions.iter().map(|row| row.as_of.as_str())),
            INDICATOR_DISPERSION => year_counts(dispersions.iter().map(|row| row.as_of.as_str())),
            INDICATOR_REVISION_RATIO => {
                year_counts(revision_ratios.iter().map(|row| row.as_of.as_str()))
            }
            _ => BTreeMap::new(),
        };
        if counts.is_empty() {
            let _ = writeln!(out, "| {indicator} | （なし） | 0 |");
            continue;
        }
        for (year, count) in counts {
            let _ = writeln!(out, "| {indicator} | {year} | {count} |");
        }
    }
    out.push('\n');

    out.push_str("## 合計\n\n| 指標 | ファイル数 | 行数 |\n| --- | ---: | ---: |\n");
    for indicator in indicators {
        let rows = match *indicator {
            INDICATOR_LEVEL => levels.len(),
            INDICATOR_REVISION => revisions.len(),
            INDICATOR_DISPERSION => dispersions.len(),
            INDICATOR_REVISION_RATIO => revision_ratios.len(),
            _ => 0,
        };
        let _ = writeln!(out, "| {indicator} | {} | {rows} |", tickers.len());
    }
    out.push('\n');

    out.push_str("## `d2(N)` 近似の限界\n\n");
    out.push_str(
        "`d2` は管理図の平均範囲の定数で、N=2..10 の実表（1.128, 1.693, 2.059, 2.326,\n\
         2.534, 2.704, 2.847, 2.970, 3.078）を使う。**N>10 は 3.078 で頭打ち**にしており、\n\
         N<2 は `null`。N が大きいほど範囲 R は広がるため、`sigma_hat_range` は\n\
         過大または過小になりうる。比較には N 非依存の `range_over_mean` を主指標として使うこと。\n\n",
    );

    out.push_str("## ソースの優先順位\n\n");
    out.push_str(
        "**決めていない。** 同じ `(ticker, as_of, fiscal_period, period_type)` に複数ソース\n\
         （`wayback_qae` / `zacks` / `nasdaq_ef` / `nasdaq_em` / `stockanalysis`）があっても、\n\
         重複をそのまま残している。ソース列で絞ってから使うこと。\n",
    );

    out
}

/// `Option<f64>` の人数を整数へ。負・非有限は `None`。
fn count_value(value: Option<f64>) -> Option<i64> {
    value
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.round() as i64)
}

/// `as_of`（'YYYY-MM-DD'）の年ごとの行数。
fn year_counts<'a>(dates: impl Iterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for as_of in dates {
        let year = as_of.get(0..4).unwrap_or("?").to_owned();
        *counts.entry(year).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(
        ticker: &str,
        as_of: &str,
        fiscal_period: &str,
        period_type: &str,
        metric: Metric,
        lag_days: i64,
        value: Option<f64>,
    ) -> EstimatePoint {
        EstimatePoint {
            id: None,
            raw_id: 1,
            source: "wayback_qae".to_owned(),
            ticker: ticker.to_owned(),
            as_of: as_of.to_owned(),
            fiscal_period: fiscal_period.to_owned(),
            period_type: period_type.to_owned(),
            fiscal_period_estimated: false,
            metric,
            lag_days,
            value,
            unit: match metric {
                Metric::EpsN => "count".to_owned(),
                _ => "per_share".to_owned(),
            },
            currency: Some("USD".to_owned()),
            num_estimates: None,
        }
    }

    /// 4 指標を 1 系列ぶん作る。
    fn sample_points() -> Vec<EstimatePoint> {
        vec![
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsMean,
                0,
                Some(5.0),
            ),
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsMean,
                30,
                Some(5.5),
            ),
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsHigh,
                0,
                Some(6.0),
            ),
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsLow,
                0,
                Some(4.0),
            ),
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsN,
                0,
                Some(4.0),
            ),
        ]
    }

    #[test]
    fn parses_indicator_spec_in_canonical_order() -> Result<()> {
        assert_eq!(parse_indicators("all")?, ALL_INDICATORS.to_vec());
        assert_eq!(
            parse_indicators("2-4,2-1, 2-1")?,
            vec![INDICATOR_LEVEL, INDICATOR_REVISION_RATIO]
        );
        assert!(parse_indicators("2-9").is_err());
        assert!(parse_indicators("").is_err());
        Ok(())
    }

    #[test]
    fn d2_table_and_cap() {
        assert_eq!(d2_for(1), None);
        assert_eq!(d2_for(2), Some(1.128));
        assert_eq!(d2_for(4), Some(2.059));
        assert_eq!(d2_for(10), Some(3.078));
        assert_eq!(d2_for(11), Some(D2_CAP));
        assert_eq!(d2_for(1000), Some(D2_CAP));
    }

    #[test]
    fn level_uses_eps_n_for_num_estimates() -> Result<()> {
        let rows = level_rows(&sample_points());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].indicator, "2-1");
        assert_eq!(rows[0].metric, "eps_mean");
        assert_eq!(rows[0].value, Some(5.0));
        assert_eq!(rows[0].num_estimates, Some(4));
        Ok(())
    }

    #[test]
    fn revision_computes_delta_and_pct() -> Result<()> {
        let rows = revision_rows(&sample_points());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].lag_days, 30);
        assert_eq!(rows[0].level, Some(5.5));
        assert_eq!(rows[0].prev, Some(5.0));
        assert_eq!(rows[0].delta, Some(0.5));
        assert!((rows[0].pct_change.unwrap() - 0.1).abs() < 1e-12);
        assert_eq!(rows[0].ticker, "aapl");
        Ok(())
    }

    /// `prev = 0` は `pct_change = null`（無限大を出さない）。
    #[test]
    fn revision_pct_is_null_when_prev_is_zero() -> Result<()> {
        let mut points = sample_points();
        points[0].value = Some(0.0);
        let rows = revision_rows(&points);
        assert_eq!(rows[0].delta, Some(5.5));
        assert_eq!(rows[0].pct_change, None);
        Ok(())
    }

    #[test]
    fn dispersion_uses_d2_and_range_over_mean() -> Result<()> {
        let rows = dispersion_rows(&sample_points());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].range_over_mean, Some(0.4));
        assert_eq!(rows[0].d2, Some(2.059));
        let expected = 2.0 / 2.059;
        assert!((rows[0].sigma_hat_range.unwrap() - expected).abs() < 1e-12);
        Ok(())
    }

    /// 欠測は行ごと消さず `null` を残す。
    #[test]
    fn dispersion_keeps_missing_values_as_null() -> Result<()> {
        let points = vec![point(
            "aapl",
            "2009-01-04",
            "2009-09-30",
            "FY",
            Metric::EpsMean,
            0,
            Some(5.0),
        )];
        let rows = dispersion_rows(&points);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].high, None);
        assert_eq!(rows[0].low, None);
        assert_eq!(rows[0].range_over_mean, None);
        assert_eq!(rows[0].sigma_hat_range, None);
        assert_eq!(rows[0].d2, None);
        Ok(())
    }

    fn revision(window_days: i64, up: Option<i64>, down: Option<i64>) -> RevisionCount {
        RevisionCount {
            id: None,
            raw_id: 1,
            source: "wayback_qae".to_owned(),
            ticker: "aapl".to_owned(),
            as_of: "2007-01-03".to_owned(),
            fiscal_period: "2006-12-31".to_owned(),
            period_type: "FY".to_owned(),
            fiscal_period_estimated: false,
            window_days,
            up_count: up,
            down_count: down,
        }
    }

    #[test]
    fn revision_ratio_is_computed_per_window() -> Result<()> {
        let rows = revision_ratio_rows(&[revision(30, Some(4), Some(1)), revision(28, None, None)]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].window_days, 28);
        assert_eq!(rows[0].total, None);
        assert_eq!(rows[0].ratio, None);
        assert_eq!(rows[1].window_days, 30);
        assert_eq!(rows[1].total, Some(5));
        assert_eq!(rows[1].ratio, Some(0.8));
        assert_eq!(rows[1].net, Some(3));
        Ok(())
    }

    /// 7:1 分割をまたぐ 2 系列。境界日と比率を拾う。
    #[test]
    fn detects_split_like_jump() -> Result<()> {
        let points = vec![
            point(
                "aapl",
                "2014-02-10",
                "2014-09-30",
                "FY",
                Metric::EpsMean,
                0,
                Some(42.0),
            ),
            point(
                "aapl",
                "2014-07-01",
                "2014-09-30",
                "FY",
                Metric::EpsMean,
                0,
                Some(6.0),
            ),
            point(
                "aapl",
                "2014-02-10",
                "2014-06-30",
                "Q",
                Metric::EpsMean,
                0,
                Some(10.5),
            ),
            point(
                "aapl",
                "2014-07-01",
                "2014-06-30",
                "Q",
                Metric::EpsMean,
                0,
                Some(1.5),
            ),
        ];
        let splits = split_candidates(&level_rows(&points));
        assert_eq!(splits.len(), 1);
        assert_eq!(splits[0].ticker, "aapl");
        assert_eq!(splits[0].as_of, "2014-07-01");
        assert_eq!(splits[0].ratio, "1/7");
        assert_eq!(splits[0].series, 2);
        Ok(())
    }

    /// 通常の改定（数 %）は分割として拾わない。
    #[test]
    fn ignores_ordinary_revision() -> Result<()> {
        let points = vec![
            point(
                "aapl",
                "2009-01-04",
                "2009-09-30",
                "FY",
                Metric::EpsMean,
                0,
                Some(5.12),
            ),
            point(
                "aapl",
                "2009-01-24",
                "2009-09-30",
                "FY",
                Metric::EpsMean,
                0,
                Some(5.20),
            ),
        ];
        assert!(split_candidates(&level_rows(&points)).is_empty());
        Ok(())
    }
}
