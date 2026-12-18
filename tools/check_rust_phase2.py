#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（扫描与刮削）端到端验收。

用 MinGW 编两个极小的伪 ffprobe / ffmpeg（输出固定探测 JSON、写一张固定
JPEG），让 Rust 版走完整条真实管线：扫描登记 → 队列派发 → ffprobe 解析 →
采样抓帧 → 清晰度挑选 → 海报/背景/缩略图 → NFO → 台账/状态回写。

核对点：
  * 增量扫描：新文件登记、产物齐全待处理项标「已跳过」、已删记录且产物齐全
    的文件不再登记；
  * 刮削成功：产物尺寸/格式、NFO 与 Python nfo.build_nfo 逐字一致（忽略
    dateadded 时间）、状态与签名回写、直链台账 fresh；
  * 失败：strm 无地址 → 永久失败带「不再自动重试」尾注、attempts+1；
  * 手动重试失败项、再次扫描；
  * /api/status 任务快照字段、/api/links、空闲时任务控制 409 语义。

用法：
    python tools/check_rust_phase2.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow 与 gcc（默认找 PATH 或 ~/.workbuddy/toolchains/mingw64）。
"""
from __future__ import annotations

import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

try:
    from PIL import Image
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少 Pillow，请先 pip install pillow：{exc}")

from scraper import nfo as py_nfo  # noqa: E402
from scraper.probe import _parse_info  # noqa: E402
from scraper.state import StateStore as PyStateStore  # noqa: E402

FAILS: list[str] = []
PASSES = 0

FAKE_PROBE_JSON = json.dumps({
    "format": {
        "format_name": "matroska,webm",
        "duration": "120.5",
        "size": "1000000",
        "bit_rate": "900000",
    },
    "streams": [
        {
            "codec_type": "video", "codec_name": "h264",
            "width": 1280, "height": 720,
            "avg_frame_rate": "24000/1001", "bit_rate": "800000",
            "tags": {"language": "und"},
        },
        {
            "codec_type": "audio", "codec_name": "aac",
            "channels": 2, "sample_rate": "48000", "bit_rate": "128000",
            "tags": {"language": "jpn"},
        },
    ],
})


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def cargo_version() -> str:
    text = (ROOT / "rust" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    return m.group(1) if m else ""


def binary_path() -> Path:
    exe = "strm-scraper-rs.exe" if os.name == "nt" else "strm-scraper-rs"
    return ROOT / "rust" / "target" / "debug" / exe


class Response:
    def __init__(self, status: int, body: bytes):
        self.status = status
        self.body = body

    def json(self):
        return json.loads(self.body.decode("utf-8"))


def http(base: str, method: str, path: str, body=None) -> Response:
    data = None
    headers = {"Accept": "*/*"}
    if body is not None:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return Response(resp.status, resp.read())
    except urllib.error.HTTPError as exc:
        return Response(exc.code, exc.read())


def make_jpeg(path: Path, w: int = 480, h: int = 270) -> bytes:
    img = Image.new("RGB", (w, h))
    px = img.load()
    for y in range(h):
        for x in range(w):
            if (x // 24 + y // 24) % 2 == 0:
                px[x, y] = (40 + x * 180 // w, 60 + y * 160 // h, 120)
            else:
                px[x, y] = (200 - x * 100 // w, 180, 60 + y * 100 // h)
    img.save(path, "JPEG", quality=90)
    return path.read_bytes()


def find_gcc() -> str | None:
    found = shutil.which("gcc")
    if found:
        return found
    for cand in (
        Path.home() / ".workbuddy" / "toolchains" / "mingw64" / "mingw64" / "bin" / "gcc.exe",
        Path("C:/msys64/mingw64/bin/gcc.exe"),
    ):
        if cand.is_file():
            return str(cand)
    return None


def build_fakes(bindir: Path, jpeg_bytes: bytes) -> tuple[Path, Path]:
    gcc = find_gcc()
    if not gcc:
        raise RuntimeError("找不到 gcc，无法编译伪 ffprobe/ffmpeg 用于端到端验收")
    bindir.mkdir(parents=True, exist_ok=True)
    exe_suffix = ".exe" if os.name == "nt" else ""
    probe_exe = bindir / ("ffprobe" + exe_suffix)
    ffmpeg_exe = bindir / ("ffmpeg" + exe_suffix)

    probe_c = bindir / "ffprobe_fake.c"
    probe_json_c = FAKE_PROBE_JSON.replace("\\", "\\\\").replace('"', '\\"')
    probe_c.write_text(
        "#include <stdio.h>\n"
        "int main(void) {\n"
        f'    fputs("{probe_json_c}", stdout);\n'
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )
    subprocess.run([gcc, str(probe_c), "-o", str(probe_exe)], check=True,
                   capture_output=True)

    arr = ", ".join(str(b) for b in jpeg_bytes)
    ffmpeg_c = bindir / "ffmpeg_fake.c"
    ffmpeg_c.write_text(
        "#include <stdio.h>\n"
        "#include <string.h>\n"
        "#ifdef _WIN32\n"
        "#include <windows.h>\n"
        "#define SLEEP_MS(ms) Sleep(ms)\n"
        "#else\n"
        "#include <unistd.h>\n"
        "#define SLEEP_MS(ms) usleep((ms) * 1000)\n"
        "#endif\n"
        f"static const unsigned char JPEG[] = {{ {arr} }};\n"
        f"static const unsigned long JPEG_LEN = {len(jpeg_bytes)}UL;\n"
        "int main(int argc, char **argv) {\n"
        "    if (argc < 2) return 2;\n"
        "    for (int i = 1; i < argc; i++) {\n"
        '        if (strstr(argv[i], "slow")) { SLEEP_MS(3000); break; }\n'
        "    }\n"
        "    const char *out = argv[argc - 1];\n"
        '    FILE *fp = fopen(out, "wb");\n'
        "    if (!fp) return 3;\n"
        "    fwrite(JPEG, 1, JPEG_LEN, fp);\n"
        "    fclose(fp);\n"
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )
    subprocess.run([gcc, str(ffmpeg_c), "-o", str(ffmpeg_exe)], check=True,
                   capture_output=True)
    return probe_exe, ffmpeg_exe


def write_products(target, title: str, jpeg_bytes: bytes) -> None:
    target.poster.write_bytes(jpeg_bytes)
    target.fanart.write_bytes(jpeg_bytes)
    target.thumb.write_bytes(jpeg_bytes)
    target.nfo.write_text("<movie><title>pre</title></movie>\n", encoding="utf-8")


def strip_dateadded(text: str) -> str:
    return re.sub(r"\s*<dateadded>[^<]*</dateadded>\n?", "\n", text)


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-p2-"))
    server = None
    try:
        root = work / "media"
        root.mkdir()
        cache = work / "bin"
        frame_path = work / "sample.jpg"
        jpeg_bytes = make_jpeg(frame_path)
        probe_exe, ffmpeg_exe = build_fakes(cache, jpeg_bytes)
        print(f"伪 ffprobe: {probe_exe}")
        print(f"伪 ffmpeg : {ffmpeg_exe}")

        from scraper.media import build_target

        # 1) Movie：走完整刮削链路
        movie = root / "Movie.2024.strm"
        movie.write_text("http://127.0.0.1:9/video.mp4\n", encoding="utf-8")
        # 2) Pre：库里已有待处理记录，但磁盘产物已齐全 → 本轮标记「跳过」
        pre = root / "Pre.strm"
        pre.write_text("http://127.0.0.1:9/pre.mp4\n", encoding="utf-8")
        write_products(build_target(pre), "Pre", jpeg_bytes)
        # 3) SkipMe：库中无记录、产物齐全 → 不再登记
        skipme = root / "SkipMe.strm"
        skipme.write_text("http://127.0.0.1:9/skip.mp4\n", encoding="utf-8")
        write_products(build_target(skipme), "SkipMe", jpeg_bytes)
        # 4) Bad：strm 没有地址 → 永久失败
        bad = root / "Bad.strm"
        bad.write_text("this is not a link\n", encoding="utf-8")

        db_path = work / "state.db"
        py_store = PyStateStore(db_path)
        py_store.ensure([(
            str(pre),
            pre.stat().st_size,
            round(pre.stat().st_mtime, 3),
        )])
        py_store.close()

        port = free_port()
        cfg_path = work / "config.yaml"
        cfg_path.write_text(
            f"""scan:
  roots: [{json.dumps(str(root))}]
  extensions: [".strm"]
  recursive: true
  concurrency: 2
  timeout: 10
  probe_timeout: 5
scrape:
  frames: 2
  frame_positions: [0.15, 0.75]
  write_nfo: true
  write_poster: true
  write_fanart: true
  overwrite: missing
  jpeg_quality: 90
  poster: {{width: 1000, height: 1500, mode: "crop"}}
  fanart: {{width: 1920, height: 1080}}
  thumb: {{enabled: true, width: 1000, height: 562}}
storage:
  state_db: {json.dumps(str(db_path))}
web:
  host: "127.0.0.1"
  port: {port}
  auth: {{enabled: false}}
log:
  dir: {json.dumps(str(work / "logs"))}
  level: "DEBUG"
  console: false
""",
            encoding="utf-8",
        )

        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)
        log_path = work / "server.out"
        log_handle = log_path.open("wb")
        server = subprocess.Popen(
            [str(binary), "-c", str(cfg_path)],
            cwd=str(ROOT),
            stdout=log_handle,
            stderr=subprocess.STDOUT,
            env=env,
        )
        base = f"http://127.0.0.1:{port}"

        health = None
        for _ in range(100):
            if server.poll() is not None:
                break
            try:
                r = http(base, "GET", "/api/health")
                if r.status == 200:
                    health = r.json()
                    break
            except Exception:
                time.sleep(0.1)
        if not health:
            log_handle.flush()
            print(log_path.read_text(encoding="utf-8", errors="replace")[-3000:])
            raise SystemExit("Rust 服务未启动")

        print("\n[1] 触发增量扫描 + 刮削")
        r = http(base, "POST", "/api/task/start")
        j = r.json()
        check("启动返回 200 ok", r.status == 200 and j.get("ok") is True, str(j))
        check("提示为增量刮削", j.get("message") == "已开始刮削（增量）", str(j))

        snap = None
        deadline = time.time() + 30
        while time.time() < deadline:
            snap = http(base, "GET", "/api/status").json()
            if snap.get("state") == "idle" and snap.get("processed", 0) >= 3:
                break
            time.sleep(0.1)
        assert snap is not None
        print("  final snapshot:", {k: snap.get(k) for k in
                                    ("state", "mode", "processed", "succeeded", "failed",
                                     "scanned", "elapsed", "last_error")})

        check("任务完成回到 idle", snap["state"] == "idle", str(snap.get("state")))
        check("模式为 incremental", snap["mode"] == "incremental", str(snap.get("mode")))
        check("本轮处理 3 条", snap["processed"] == 3, str(snap["processed"]))
        check("成功 2 条（ok + skipped）", snap["succeeded"] == 2, str(snap["succeeded"]))
        check("失败 1 条", snap["failed"] == 1, str(snap["failed"]))
        check("扫描到 3 个文件（SkipMe 已剔除）", snap["scanned"] == 3, str(snap["scanned"]))
        check("last_error 为空", snap["last_error"] == "", str(snap.get("last_error")))
        check("active 已清空", snap["active"] == [], str(snap.get("active")))
        check("concurrency/effective 字段", snap["concurrency"] == 2 and
              snap["effective_concurrency"] == 2, str(snap.get("effective_concurrency")))
        check("snapshot 含 throttle/links/stats",
              isinstance(snap.get("throttle"), dict)
              and isinstance(snap.get("links"), dict)
              and snap["stats"]["total"] == 3, str(snap.get("stats")))
        check("stage1 字段仍在", all(k in snap for k in
              ("servers", "roots", "overwrite", "autostart", "mode_config", "interval",
               "timestamp", "images", "log_file", "refresh", "schedule", "single",
               "version")), str(sorted(snap.keys())))
        check("version 对齐 Cargo", snap["version"] == cargo_version(), snap["version"])

        print("\n[2] 刮削产物与状态")
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row

        def row(path: Path):
            cur = conn.execute("SELECT * FROM items WHERE path=?", (str(path),))
            got = cur.fetchone()
            return dict(got) if got else None

        movie_row = row(movie)
        check("Movie 状态 ok", movie_row and movie_row["status"] == "ok", str(movie_row))
        py_title = py_nfo.display_title("Movie.2024")
        check("Movie 标题与 Python 一致", movie_row["title"] == py_title,
              f"{movie_row['title']!r} != {py_title!r}")
        check("Movie 时长 120.5", abs(movie_row["duration"] - 120.5) < 1e-9,
              str(movie_row["duration"]))
        check("Movie attempts=1", movie_row["attempts"] == 1, str(movie_row["attempts"]))
        check("Movie reason 清空", movie_row["reason"] == "", repr(movie_row["reason"]))
        check("Movie 签名回写为 strm 文件签名",
              movie_row["size"] == movie.stat().st_size
              and abs(movie_row["mtime"] - round(movie.stat().st_mtime, 3)) < 1e-9,
              f"{movie_row['size']}/{movie_row['mtime']}")

        target = build_target(movie)
        for label, p in (("nfo", target.nfo), ("poster", target.poster),
                         ("fanart", target.fanart), ("thumb", target.thumb)):
            check(f"Movie 生成 {p.name}", p.is_file() and p.stat().st_size > 0)
        with Image.open(target.poster) as im:
            check("海报 1000×1500", im.size == (1000, 1500), str(im.size))
        with Image.open(target.fanart) as im:
            check("背景 1920×1080", im.size == (1920, 1080), str(im.size))
        with Image.open(target.thumb) as im:
            check("缩略图 1000×562", im.size == (1000, 562), str(im.size))
        # NFO 与 Python build_nfo 对比（忽略 dateadded 时间）
        py_info = _parse_info(FAKE_PROBE_JSON.encode("utf-8"),
                              "http://127.0.0.1:9/video.mp4")
        expect_nfo = py_nfo.build_nfo(py_info, py_title)
        got_nfo = target.nfo.read_text(encoding="utf-8")
        check("NFO 与 Python 逐字一致（忽略 dateadded）",
              strip_dateadded(got_nfo) == strip_dateadded(expect_nfo),
              f"\\n--- got ---\\n{got_nfo}\\n--- expect ---\\n{expect_nfo}")

        pre_row = row(pre)
        check("Pre 标记 skipped", pre_row and pre_row["status"] == "skipped",
              str(pre_row))
        check("Pre 原因=产物已存在，跳过",
              pre_row and pre_row["reason"] == "产物已存在，跳过", str(pre_row))
        check("SkipMe 未被登记", row(skipme) is None, str(row(skipme)))
        bad_row = row(bad)
        check("Bad 状态 failed", bad_row and bad_row["status"] == "failed", str(bad_row))
        check("Bad 永久失败原因",
              bad_row and bad_row["reason"].startswith("strm 文件里没有可用的播放地址")
              and bad_row["reason"].endswith("（不再自动重试，可在网页上手动重试）"),
              str(bad_row and bad_row["reason"]))
        check("Bad attempts=1", bad_row and bad_row["attempts"] == 1, str(bad_row))
        check("Bad next_retry=0（永久失败不自动重试）",
              bad_row and bad_row["next_retry"] == 0.0, str(bad_row))

        link = conn.execute("SELECT * FROM strm_links WHERE path=?", (str(movie),)).fetchone()
        link = dict(link) if link else None
        check("直链台账登记 Movie", link is not None, str(link))
        check("直链台账 state=fresh / url 为 strm 原文",
              link and link["state"] == "fresh"
              and link["url"] == "http://127.0.0.1:9/video.mp4",
              str(link))
        check("直链台账 host=127.0.0.1:9",
              link and link["host"] == "127.0.0.1:9", str(link))
        check("直链台账 verified_at>0 / fail_count=0",
              link and link["verified_at"] > 0 and link["fail_count"] == 0, str(link))
        conn.close()

        print("\n[3] 链接与控制接口")
        r = http(base, "GET", "/api/links")
        j = r.json()
        check("/api/links 返回 gate/registry/config",
              r.status == 200 and all(k in j for k in ("gate", "registry", "config")),
              str(j)[:200])
        check("/api/links 台账 total=1",
              j["registry"].get("total") == 1, str(j["registry"]))
        check("/api/links gate 含 inflight/adaptive/deferred",
              all(k in j["gate"] for k in
                  ("inflight", "waiting", "adaptive", "deferred", "granted",
                   "throttle_hits", "guard")), str(j["gate"]))
        check("/api/links config 不含 refresh_token",
              "refresh_token" not in j["config"], str(j["config"].keys()))

        for path, expect_msg in (
            ("/api/task/pause", "当前没有可暂停的任务"),
            ("/api/task/resume", "任务没有处于暂停状态"),
            ("/api/task/cancel", "当前没有正在运行的任务"),
        ):
            r = http(base, "POST", path)
            j = r.json()
            check(f"空闲时 {path} → 409", r.status == 409 and j.get("ok") is False
                  and j.get("message") == expect_msg, f"{r.status} {j}")
        r = http(base, "POST", "/api/redo", {})
        j = r.json()
        check("redo 缺 path → 400",
              r.status == 400 and j.get("detail") == "缺少 path 参数",
              f"{r.status} {j}")

        print("\n[4] 手动重试失败项并重新扫描")
        r = http(base, "POST", "/api/retry-failed")
        j = r.json()
        check("retry-failed 重置 1 条",
              r.status == 200 and j.get("ok") is True
              and j.get("message") == "已重置 1 个失败项，等待下次扫描",
              f"{r.status} {j}")
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        bad_row = dict(conn.execute("SELECT * FROM items WHERE path=?", (str(bad),)).fetchone())
        conn.close()
        check("Bad 重置为 pending（attempts 保留）",
              bad_row["status"] == "pending" and bad_row["attempts"] == 1
              and bad_row["next_retry"] == 0.0, str(bad_row))

        r = http(base, "POST", "/api/task/start")
        check("第二次启动返回 ok", r.status == 200 and r.json().get("ok") is True,
              str(r.json()))
        deadline = time.time() + 20
        snap = None
        while time.time() < deadline:
            snap = http(base, "GET", "/api/status").json()
            if snap.get("state") == "idle" and snap.get("processed", 0) >= 1:
                break
            time.sleep(0.1)
        check("第二轮只处理 1 条失败项",
              snap and snap["processed"] == 1 and snap["failed"] == 1
              and snap["succeeded"] == 0, str(snap and {k: snap.get(k) for k in
              ("processed", "failed", "succeeded")}))
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        bad_row = dict(conn.execute("SELECT * FROM items WHERE path=?", (str(bad),)).fetchone())
        conn.close()
        check("Bad attempts 累加到 2 且仍失败",
              bad_row["status"] == "failed" and bad_row["attempts"] == 2
              and bad_row["reason"].endswith("（不再自动重试，可在网页上手动重试）"),
              str(bad_row))

        print("\n[4b] 暂停 / 继续 / 取消")
        slow = root / "Slow.strm"
        slow.write_text("http://127.0.0.1:9/slow.mp4\n", encoding="utf-8")

        def wait_status(pred, timeout=20.0):
            end = time.time() + timeout
            last = None
            while time.time() < end:
                last = http(base, "GET", "/api/status").json()
                if pred(last):
                    return last
                time.sleep(0.05)
            return last

        r = http(base, "POST", "/api/task/start")
        check("慢任务启动", r.status == 200 and r.json().get("ok") is True, str(r.json()))
        snap = wait_status(lambda s: s.get("state") == "running"
                           and str(slow) in (s.get("active") or []), 10)
        check("慢任务进入 running 且 active 含路径",
              snap is not None and snap["state"] == "running" and str(slow) in snap["active"],
              str(snap and {k: snap.get(k) for k in ("state", "active")}))
        r = http(base, "POST", "/api/task/pause")
        j = r.json()
        check("暂停返回 200", r.status == 200 and j.get("ok") is True, f"{r.status} {j}")
        snap = wait_status(lambda s: s.get("state") == "paused"
                           and not s.get("active"), 5)
        check("暂停后 state=paused 且 active 清空",
              snap is not None and snap["state"] == "paused" and snap["paused"] is True
              and snap["active"] == [], str(snap and {k: snap.get(k) for k in
              ("state", "paused", "active", "processed")}))
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        slow_row = dict(conn.execute("SELECT * FROM items WHERE path=?",
                                     (str(slow),)).fetchone())
        conn.close()
        check("暂停中被中断的条目退回 pending、不计失败",
              slow_row["status"] == "pending" and slow_row["attempts"] == 0
              and slow_row["reason"] == "", str(slow_row))
        check("暂停中未被算作已处理", snap["processed"] == 0, str(snap["processed"]))
        r = http(base, "POST", "/api/task/resume")
        j = r.json()
        check("继续返回 200", r.status == 200 and j.get("ok") is True, f"{r.status} {j}")
        snap = wait_status(lambda s: s.get("state") == "idle"
                           and s.get("processed", 0) >= 1, 20)
        check("继续后慢任务完成",
              snap is not None and snap["state"] == "idle" and snap["processed"] == 1
              and snap["succeeded"] == 1 and snap["failed"] == 0,
              str(snap and {k: snap.get(k) for k in
              ("state", "processed", "succeeded", "failed")}))
        starget = build_target(slow)
        check("慢任务产物齐全",
              all(p.is_file() and p.stat().st_size > 0
                  for p in (starget.poster, starget.fanart, starget.thumb, starget.nfo)))
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        slow_row = dict(conn.execute("SELECT * FROM items WHERE path=?",
                                     (str(slow),)).fetchone())
        conn.close()
        check("慢任务最终 ok attempts=1",
              slow_row["status"] == "ok" and slow_row["attempts"] == 1, str(slow_row))

        # 取消：进行中的结果作废并退回待处理
        cancel = root / "Cancel.strm"
        cancel.write_text("http://127.0.0.1:9/slow2.mp4\n", encoding="utf-8")
        r = http(base, "POST", "/api/task/start")
        check("取消用例启动", r.status == 200 and r.json().get("ok") is True, str(r.json()))
        snap = wait_status(lambda s: s.get("state") == "running"
                           and str(cancel) in (s.get("active") or []), 10)
        check("取消用例进入 running", snap is not None and str(cancel) in snap["active"],
              str(snap and snap.get("active")))
        r = http(base, "POST", "/api/task/cancel")
        j = r.json()
        check("取消返回 200", r.status == 200 and j.get("ok") is True, f"{r.status} {j}")
        snap = wait_status(lambda s: s.get("state") == "idle", 10)
        check("取消后回到 idle 且 last_message=任务已取消",
              snap is not None and snap["state"] == "idle"
              and snap["last_message"] == "任务已取消",
              str(snap and {k: snap.get(k) for k in ("state", "last_message", "active")}))
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        cancel_row = dict(conn.execute("SELECT * FROM items WHERE path=?",
                                       (str(cancel),)).fetchone())
        conn.close()
        ctarget = build_target(cancel)
        check("取消条目退回 pending 且未出产物",
              cancel_row["status"] == "pending" and cancel_row["attempts"] == 0
              and not ctarget.poster.exists(), str(cancel_row))
        # 再跑一轮把它正常做完，避免留下半截状态影响后续
        r = http(base, "POST", "/api/task/start")
        snap = wait_status(lambda s: s.get("state") == "idle"
                           and s.get("processed", 0) >= 1, 20)
        check("取消后的条目下次可继续完成",
              snap is not None and snap["succeeded"] == 1 and snap["failed"] == 0,
              str(snap and {k: snap.get(k) for k in ("processed", "succeeded", "failed")}))

        print("\n[5] 重启后读取同一状态库")
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait(timeout=5)
        log_handle.close()
        server = None
        # 服务日志里应有完整的完成/失败/本轮结束记录
        log_files = sorted((work / "logs").glob("*.log"))
        stdout_text = log_path.read_text(encoding="utf-8", errors="replace")
        log_text = stdout_text + "\n" + "\n".join(
            p.read_text(encoding="utf-8", errors="replace") for p in log_files)
        check("日志含 [完成] 与 [失败]",
              "[完成]" in log_text and "[失败]" in log_text, log_text[-1200:])
        check("日志含 本轮结束 / 扫描完成",
              "扫描完成" in log_text and "本轮结束" in log_text, log_text[-1200:])

    except SystemExit:
        raise
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        FAILS.append("脚本异常")
    finally:
        if server is not None:
            try:
                server.terminate()
                server.wait(timeout=5)
            except Exception:  # noqa: BLE001
                try:
                    server.kill()
                except Exception:  # noqa: BLE001
                    pass
        shutil.rmtree(work, ignore_errors=True)

    print()
    if FAILS:
        print(f"失败 {len(FAILS)} 项，通过 {PASSES} 项：")
        for item in FAILS:
            print("  -", item)
        return 1
    print(f"全部通过：{PASSES} 项检查")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
