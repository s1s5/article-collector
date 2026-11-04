#!/usr/bin/env python3
"""平穏な月（2005年4月）で取得可能性を測る。

2008年9月の検証は「既知の事件名」で検索できた。しかし実際の運用では
平穏な月に事件名は無く、**業種・テーマで検索する**。
その形で M1/M2/M3 を測るのが本来の検証。

出力: thoughts/verify-retrievability/calm-{m1,m2,m3}.json
"""
import json
import re
import subprocess
import urllib.parse
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "thoughts" / "verify-retrievability"
SEARX = "http://searxng.localhost/search"
CRAWL = "http://crawl4ai.localhost/md"

YEAR, MONTH = 2005, 4

# --- 業種・テーマ別クエリ（事件名ではなく、実運用の形） ---
QUERIES = [
    ("半導体需要",       f"半導体 需要 市場 {YEAR}年{MONTH}月"),
    ("自動車販売",       f"自動車 販売台数 {YEAR}年{MONTH}月"),
    ("鉄鋼価格",         f"鉄鋼 価格 値上げ {YEAR}年{MONTH}月"),
    ("原油価格",         f"原油 価格 {YEAR}年{MONTH}月"),
    ("金融政策",         f"日銀 金融政策 決定 {YEAR}年{MONTH}月"),
    ("株式市場",         f"日経平均 株価 {YEAR}年{MONTH}月"),
    ("企業決算",         f"決算 2005年3月期 発表 {YEAR}年{MONTH}月"),
    ("設備投資",         f"設備投資 計画 {YEAR}年 {MONTH}月"),
    ("小売売上",         f"小売 売上 {YEAR}年{MONTH}月"),
    ("雇用統計",         f"雇用 失業率 {YEAR}年{MONTH}月"),
    ("消費者物価",       f"消費者物価 指数 {YEAR}年{MONTH}月"),
    ("中国反日デモ",      f"中国 反日デモ 影響 {YEAR}年{MONTH}月"),
    ("JR福知山線事故",   f"JR福知山線 脱線事故 {YEAR}年{MONTH}月"),
    ("郵政民営化",       f"郵政民営化 {YEAR}年{MONTH}月"),
    ("為替相場",         f"円相場 ドル円 {YEAR}年{MONTH}月"),
    ("工作機械受注",      f"工作機械 受注 {YEAR}年{MONTH}月"),
    ("電子部品出荷",      f"電子部品 出荷 {YEAR}年{MONTH}月"),
    ("化学品",           f"化学 業界 {YEAR}年{MONTH}月"),
    ("電力",             f"電力 業界 {YEAR}年{MONTH}月"),
    ("銀行不良債権",      f"銀行 不良債権 {YEAR}年{MONTH}月"),
]

DATE_PATTERNS = [
    re.compile(r"(\d{4})年\s*(\d{1,2})月\s*(\d{1,2})日"),
    re.compile(r"(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})"),
    re.compile(r"(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*\.?\s+(\d{1,2}),?\s+(\d{4})", re.I),
]
URL_DATE = re.compile(r"2005[-_/]?0?4|200504|/2005/4/")


def run(cmd, timeout=60):
    try:
        return subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=timeout).stdout
    except subprocess.TimeoutExpired:
        return ""


def searxng(query):
    url = f"{SEARX}?q={urllib.parse.quote(query)}&format=json&language=ja"
    try:
        return json.loads(run(f'curl -s -m 25 "{url}"', 35)).get("results", [])
    except Exception:
        return []


def is_contemporary(url, title, content):
    if URL_DATE.search(url):
        return True
    blob = f"{title} {content}"
    for pat in DATE_PATTERNS:
        for m in pat.finditer(blob):
            g = m.groups()
            if g[0].isdigit() and int(g[0]) == YEAR and int(g[1]) == MONTH:
                return True
    return False


def fetch_body(url):
    payload = json.dumps({"url": url, "f": "fit"})
    out = run(f"curl -s -m 45 -X POST {CRAWL} -H 'Content-Type: application/json' -d '{payload}'", 55)
    try:
        return json.loads(out).get("markdown") or ""
    except Exception:
        return ""


def extract_dates(text, url):
    valid = {f"{YEAR}-{MONTH:02d}-{d:02d}" for d in range(1, 32)}
    found = []
    for pat in DATE_PATTERNS:
        for m in pat.finditer(text or ""):
            g = m.groups()
            if g[0].isdigit():
                y, mo, d = int(g[0]), int(g[1]), int(g[2])
                if y == YEAR and mo == MONTH:
                    s = f"{YEAR}-{MONTH:02d}-{d:02d}"
                    if s in valid:
                        found.append(s)
    m2 = re.search(r"(2005)[-_/]?(04)[-_/]?(\d{2})", url or "")
    if m2 and f"{YEAR}-{MONTH:02d}-{m2.group(3)}" in valid:
        found.append(f"{YEAR}-{MONTH:02d}-{m2.group(3)}")
    return sorted(set(found))


def main():
    m1, m2, m3 = [], [], []
    for i, (label, q) in enumerate(QUERIES, 1):
        print(f"[{i}/{len(QUERIES)}] {label}: {q}", flush=True)
        hits = searxng(q)
        import time; time.sleep(1.2)

        cont = [h for h in hits[:10] if is_contemporary(h.get("url", ""), h.get("title", ""), h.get("content", ""))]
        m1.append({"label": label, "query": q, "total_hits": len(hits),
                   "contemporary": len(cont), "hit": len(cont) > 0,
                   "urls": [{"url": c["url"], "title": c.get("title", "")} for c in cont[:3]]})
        print(f"     total={len(hits)} contemporary={len(cont)}", flush=True)

        for c in cont[:2]:
            body = fetch_body(c["url"])
            time.sleep(1.2)
            n = len(body or "")
            ok = n >= 500
            dates = extract_dates(body, c["url"]) if ok else []
            m2.append({"label": label, "url": c["url"], "chars": n, "fetched": ok})
            m3.append({"label": label, "url": c["url"], "dates": dates, "dated": len(dates) > 0})
            print(f"     fetch {n}ch dates={dates[:3]}", flush=True)

    def rate(a, b):
        return round(a / b, 3) if b else 0

    summary = {
        "month": f"{YEAR}-{MONTH:02d}",
        "m1": {"hit": sum(1 for x in m1 if x["hit"]), "total": len(m1)},
        "m2": {"ok": sum(1 for x in m2 if x["fetched"]), "total": len(m2)},
        "m3": {"ok": sum(1 for x in m3 if x["dated"]), "total": len(m3)},
    }
    summary["m1"]["rate"] = rate(summary["m1"]["hit"], summary["m1"]["total"])
    summary["m2"]["rate"] = rate(summary["m2"]["ok"], summary["m2"]["total"])
    summary["m3"]["rate"] = rate(summary["m3"]["ok"], summary["m3"]["total"])

    (OUT / "calm-m1.json").write_text(json.dumps({"summary": summary["m1"], "items": m1}, ensure_ascii=False, indent=2))
    (OUT / "calm-m2.json").write_text(json.dumps({"summary": summary["m2"], "items": m2}, ensure_ascii=False, indent=2))
    (OUT / "calm-m3.json").write_text(json.dumps({"summary": summary["m3"], "items": m3}, ensure_ascii=False, indent=2))
    print("\n=== SUMMARY ===")
    print(json.dumps(summary, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
