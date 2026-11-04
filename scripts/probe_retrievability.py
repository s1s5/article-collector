#!/usr/bin/env python3
"""2008年9月の原因記事が今の web から取得できるかを測る（使い捨て検証スクリプト）。

測るのは「取得可能性」だけ。因果の正しさは測らない（後知恵バイアスを避ける）。

出力: thoughts/verify-retrievability/{m1,m2,m3}-results.json
"""
import json
import re
import subprocess
import sys
import time
import urllib.parse
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "thoughts" / "verify-retrievability"
SEARX = "http://searxng.localhost/search"
CRAWL = "http://crawl4ai.localhost/md"

# --- 対象20件（原因側を選ぶ。結果報道は避ける） ---
QUERIES = [
    ("GSE国有化", "ファニーメイ フレディマック 国有化 2008年9月"),
    ("リーマン株急落", "リーマン 株価 急落 韓国産業銀行 2008年9月"),
    ("リーマンQ3赤字", "リーマン 39億ドル 赤字 2008年9月"),
    ("OPEC減産", "OPEC 減産 52万バレル 2008年9月"),
    ("エルピーダDRAM減産", "エルピーダ 広島 DRAM 減産 2008年"),
    ("ワシントンミューチュアル急落", "ワシントン・ミューチュアル 預金流出 2008年9月"),
    ("米小売売上", "米 小売売上 8月 減少 2008年9月"),
    ("リーマン救済決裂", "リーマン 救済 交渉 決裂 2008年9月14日"),
    ("リーマン破綻", "リーマン・ブラザーズ 破綻 2008年9月15日"),
    ("BofAメリル買収", "バンク・オブ・アメリカ メリルリンチ 買収 2008年9月"),
    ("AIG救済", "AIG 救済 850億ドル FRB 2008年9月"),
    ("MMF元本割れ", "リザーブ・プライマリ・ファンド 元本割れ 2008年9月"),
    ("サムスンサンディスク", "サムスン サンディスク 買収提案 2008年9月"),
    ("英FSA空売り禁止", "英国 FSA 空売り 禁止 2008年9月"),
    ("TARP発表", "ポールソン 7000億ドル 不良資産 2008年9月"),
    ("GSMS銀行持株会社", "ゴールドマン モルガン 銀行持株会社 2008年9月"),
    ("三菱UFJモルガン出資", "三菱UFJ モルガン・スタンレー 出資 2008年9月"),
    ("原油急騰", "原油 急騰 120ドル 2008年9月22日"),
    ("WaMu破綻", "ワシントン・ミューチュアル FDIC 接収 2008年9月"),
    ("TARP否決", "TARP 下院 否決 2008年9月29日"),
]

# --- 日付パターン ---
DATE_PATTERNS = [
    re.compile(r"(\d{4})年\s*(\d{1,2})月\s*(\d{1,2})日"),
    re.compile(r"(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})"),
    re.compile(r"(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\.?\s+(\d{1,2}),?\s+(\d{4})", re.I),
]

# URL に 2008年9月 を示すパターン
URL_DATE = re.compile(r"(2008[-_/]?09|200809|0809\d{2}|2008/09|/2008/9/)")


def run(cmd, timeout=60):
    try:
        r = subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=timeout)
        return r.stdout
    except subprocess.TimeoutExpired:
        return ""


def searxng(query):
    """SearXNG で検索。結果のリストを返す。"""
    url = (
        f"{SEARX}?q={urllib.parse.quote(query)}"
        "&format=json&language=ja"
    )
    out = run(f'curl -s -m 25 "{url}"', timeout=35)
    try:
        d = json.loads(out)
        return d.get("results", [])
    except Exception:
        return []


def is_contemporary(url, title, content):
    """2008年9月当時の記事かどうかを機械判定する。"""
    # URL に日付パターン
    if URL_DATE.search(url):
        return True, "url_date"
    # 本文に 2008年9月 の日付
    blob = f"{title} {content}"
    for pat in DATE_PATTERNS:
        for m in pat.finditer(blob):
            g = m.groups()
            if g[0].isdigit():
                y, mo = int(g[0]), int(g[1])
                if y == 2008 and mo == 9:
                    return True, "text_date"
    return False, ""


def fetch_body(url):
    """crawl4ai で本文取得。"""
    payload = json.dumps({"url": url, "f": "fit"})
    out = run(
        f"curl -s -m 45 -X POST {CRAWL} "
        f"-H 'Content-Type: application/json' "
        f"-d '{payload}'",
        timeout=55,
    )
    try:
        d = json.loads(out)
        return d.get("markdown") or ""
    except Exception:
        return ""


def extract_dates(text, url):
    """本文＋URL から 2008年9月の日付を抽出。"""
    found = []
    for pat in DATE_PATTERNS:
        for m in pat.finditer(text or ""):
            g = m.groups()
            if g[0].isdigit():
                y, mo, d = int(g[0]), int(g[1]), int(g[2])
                if y == 2008 and mo == 9:
                    found.append(f"2008-09-{d:02d}")
            else:
                # 月名形式: (Mon, day, year)
                mon, day, yr = g[0], g[1], g[2]
                mon_map = {m: i + 1 for i, m in enumerate(
                    ["jan","feb","mar","apr","may","jun","jul","aug","sep","oct","nov","dec"])}
                if int(yr) == 2008 and mon_map.get(mon[:3].lower()) == 9:
                    found.append(f"2008-09-{int(day):02d}")
    # URL からも
    m = re.search(r"(2008)[-_/]?(09)[-_/]?(\d{2})", url or "")
    if m:
        found.append(f"2008-09-{m.group(3)}")
    return sorted(set(found))


def has_kana(text):
    return bool(re.search(r"[ぁ-んァ-ヶ]", text or ""))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    m1, m2, m3 = [], [], []

    for i, (label, q) in enumerate(QUERIES, 1):
        print(f"[{i}/{len(QUERIES)}] {label}: {q}", flush=True)
        hits = searxng(q)
        time.sleep(1.2)

        # 当時記事だけに絞る（上位10件を走査）
        contemporary = []
        for h in hits[:10]:
            url = h.get("url", "")
            ok, how = is_contemporary(url, h.get("title", ""), h.get("content", ""))
            if ok:
                contemporary.append({"url": url, "title": h.get("title", ""), "how": how})

        m1.append({
            "label": label,
            "query": q,
            "total_hits": len(hits),
            "contemporary": len(contemporary),
            "urls": contemporary[:3],
            "hit": len(contemporary) > 0,
        })
        print(f"     total={len(hits)} contemporary={len(contemporary)}", flush=True)

        # M2: 上位2件の本文取得
        for c in contemporary[:2]:
            body = fetch_body(c["url"])
            time.sleep(1.2)
            n = len(body or "")
            ok = n >= 500
            dates = extract_dates(body, c["url"]) if ok else []
            m2.append({
                "label": label,
                "url": c["url"],
                "chars": n,
                "fetched": ok,
            })
            m3.append({
                "label": label,
                "url": c["url"],
                "dates": dates,
                "dated": len(dates) > 0,
                "kana": has_kana(body),
            })
            print(f"     fetch {n}ch dates={dates[:3]}", flush=True)

    # 集計
    m1_hit = sum(1 for x in m1 if x["hit"])
    m2_tot = len([x for x in m2])
    m2_ok = sum(1 for x in m2 if x["fetched"])
    m3_tot = len([x for x in m3 if x["dates"] is not None])
    m3_ok = sum(1 for x in m3 if x["dated"])

    summary = {
        "m1": {"hit": m1_hit, "total": len(m1), "rate": round(m1_hit / len(m1), 3)},
        "m2": {"ok": m2_ok, "total": m2_tot,
               "rate": round(m2_ok / m2_tot, 3) if m2_tot else 0},
        "m3": {"ok": m3_ok, "total": m3_tot,
               "rate": round(m3_ok / m3_tot, 3) if m3_tot else 0},
    }

    (OUT / "m1-results.json").write_text(
        json.dumps({"summary": summary["m1"], "items": m1}, ensure_ascii=False, indent=2))
    (OUT / "m2-results.json").write_text(
        json.dumps({"summary": summary["m2"], "items": m2}, ensure_ascii=False, indent=2))
    (OUT / "m3-results.json").write_text(
        json.dumps({"summary": summary["m3"], "items": m3}, ensure_ascii=False, indent=2))

    print("\n=== SUMMARY ===")
    print(json.dumps(summary, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
