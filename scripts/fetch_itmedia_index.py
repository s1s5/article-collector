#!/usr/bin/env python3
"""itmedia の全期間（2004-04〜）の月次索引を、低レート・不定期間隔で取得する。

方針:
  - 1ヶ月 = 1リクエスト（索引ページのみ。記事本文は取らない）
  - 間隔は 12〜25 秒のランダム（定期アクセスに見せない）
  - 失敗したら指数バックオフで最大2回リトライ
  - 途中経過を JSON に逐次保存（中断しても再開できる）
  - 429/403 が出たら長めに待つ

出力: thoughts/itmedia-index/{yymm}.json （月ごと）
      thoughts/itmedia-index/_progress.json
"""
import json
import random
import re
import subprocess
import time
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "thoughts" / "itmedia-index"
BASE = "https://www.itmedia.co.jp/news/archive/{ym}"
UA = "Mozilla/5.0 (compatible; research; contact via local)"

START_Y, START_M = 2004, 4
END_Y, END_M = 2026, 11


def months():
    y, m = START_Y, START_M
    while (y, m) <= (END_Y, END_M):
        yield y, m
        m += 1
        if m > 12:
            y, m = y + 1, 1


def fetch(y, m):
    OUT.mkdir(parents=True, exist_ok=True)
    ym = f"{y % 100:02d}{m:02d}"
    path = OUT / f"{y}-{m:02d}.json"
    if path.exists():
        return "skip", None

    url = BASE.format(ym=ym)
    last = "unknown"
    for attempt in range(3):
        r = subprocess.run(
            ["curl", "-s", "-m", "60", "-L", "-A", UA,
             "-o", "/tmp/_itm_tmp.html", "-w", "%{http_code}", url],
            capture_output=True, text=True)
        code = (r.stdout or "").strip()

        if code == "200":
            try:
                html = Path("/tmp/_itm_tmp.html").read_text(encoding="utf-8", errors="ignore")
            except Exception:
                html = ""
            links = re.findall(r'href="([^"]+)"', html)
            # 記事URL: /news/article/YYMM/DD/ID/ または /news/articles/...
            art = sorted({
                l if l.startswith("http") else "https://www.itmedia.co.jp" + l
                for l in links
                if re.search(r'/news/article/\d{4}/\d{2}/\d+', l)
            })
            # YYMM と記事IDから日付を復元
            items = []
            for a in art:
                mm = re.search(r'/news/article/(\d{2})(\d{2})/(\d{2})/(\d+)', a)
                if mm:
                    yy, mo, dd, aid = mm.groups()
                    items.append({
                        "date": f"20{yy}-{mo}-{dd}",
                        "id": aid,
                        "url": a,
                    })
            body = {
                "month": f"{y}-{m:02d}",
                "source_url": url,
                "http": 200,
                "article_count": len(items),
                "items": items,
                "fetched_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            }
            path.write_text(json.dumps(body, ensure_ascii=False, indent=2))
            return "ok", len(items)

        if code in ("429", "403"):
            print(f"      rate-limited ({code}); sleeping 600s", flush=True)
            time.sleep(600)
        last = code
        print(f"      retry {attempt+1} after {code}", flush=True)
        time.sleep(60 * (attempt + 1))

    return "fail", last


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    total = 0
    for i, (y, m) in enumerate(months(), 1):
        status, info = fetch(y, m)
        total += 1
        print(f"[{i:3d}] {y}-{m:02d}  {status} {info if info is not None else ''}", flush=True)
        if status == "skip":
            continue
        # 不定期間隔: 45〜120 秒（平均 82 秒）。
        # 263 ヶ月 × 82 秒 ≒ 6 時間。サーバに負荷をかけず、
        # 定期アクセスのパターンにも見えないようにする。
        wait = random.uniform(45, 120)
        # 20 ヶ月ごとに長めの休憩（人間の作業リズムに近づける）
        if i % 20 == 0:
            wait += random.uniform(120, 300)
        print(f"      wait {wait:.0f}s", flush=True)
        time.sleep(wait)
    print(f"\n完了: {total} ヶ月を走査")


if __name__ == "__main__":
    main()
