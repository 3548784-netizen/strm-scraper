#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（手动选帧 picker）端到端验收。

用 MinGW 编两个伪 ffprobe / ffmpeg（带调用日志，URL 含 slow 时慢 3 秒，
含 badframe 时失败），让 Rust 版走完整条选帧链路：规划候选帧 → 抓帧并缓存
→ 复用原图缩放 → 取景框裁切预览 → 选帧重出图（含取景框）→ 恢复自动选帧
→ 手选位置接入重刮；并核对错误码、取消接管（499）与 Python 端算法一致。

用法：
    python tools/check_rust_phase2_picker.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow 与 gcc（默认找 PATH 或 ~/.workbuddy/toolchains/mingw64）。
"""
from __future__ import annotations

import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.parse
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))

try:
    from PIL import Image
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少 Pillow，请先 pip install pillow：{exc}")

from check_rust_phase2 import FAKE_PROBE_JSON, binary_path  # noqa: E402
from scraper import nfo as py_nfo  # noqa: E402
from scraper import picker as py_picker  # noqa: E402
from scraper.media import artifacts as py_artifacts  # noqa: E402
from scraper.media import build_target  # noqa: E402
from scraper.state import StateStore as PyStateStore  # noqa: E402

FAILS: list[str] = []
PASSES = 0


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def free_port() -> int:
    import socket

    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Response:
    def __init__(self, status: int, body: bytes, headers: dict | None = None):
        self.status = status
        self.body = body
        self.headers = headers or {}

    def json(self):
        return json.loads(self.body.decode("utf-8"))

    def header(self, name: str) -> str:
        for k, v in self.headers.items():
            if k.lower() == name.lower():
                return v
        return ""


def http(base: str, method: str, path: str, body=None, timeout: float = 15) -> Response:
    import urllib.error
    import urllib.request

    data = None
    headers = {"Accept": "*/*"}
    if body is not None:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return Response(resp.status, resp.read(), dict(resp.headers))
    except urllib.error.HTTPError as exc:
        return Response(exc.code, exc.read(), dict(exc.headers))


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


def build_logging_fakes(bindir: Path, jpeg_bytes: bytes, log_path: Path) -> tuple[Path, Path]:
    """与阶段二相同的伪二进制，但每次调用都把参数追加到 log_path。"""
    gcc = find_gcc()
    if not gcc:
        raise RuntimeError("找不到 gcc，无法编译伪 ffprobe/ffmpeg 用于端到端验收")
    bindir.mkdir(parents=True, exist_ok=True)
    exe_suffix = ".exe" if os.name == "nt" else ""
    probe_exe = bindir / ("ffprobe" + exe_suffix)
    ffmpeg_exe = bindir / ("ffmpeg" + exe_suffix)
    log_c = log_path.as_posix()

    probe_json_c = FAKE_PROBE_JSON.replace("\\", "\\\\").replace('"', '\\"')
    probe_c = bindir / "ffprobe_fake.c"
    probe_c.write_text(
        "#include <stdio.h>\n"
        "int main(int argc, char **argv) {\n"
        f'    FILE *lg = fopen("{log_c}", "a");\n'
        "    if (lg) {\n"
        '        fputs("ffprobe", lg);\n'
        "        for (int i = 1; i < argc; i++) { fputc(' ', lg); fputs(argv[i], lg); }\n"
        "        fputc('\\n', lg);\n"
        "        fclose(lg);\n"
        "    }\n"
        f'    fputs("{probe_json_c}", stdout);\n'
        "    return 0;\n"
        "}\n",
        encoding="utf-8",
    )
    subprocess.run([gcc, str(probe_c), "-o", str(probe_exe)], check=True, capture_output=True)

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
        f'    FILE *lg = fopen("{log_c}", "a");\n'
        "    if (lg) {\n"
        '        fputs("ffmpeg", lg);\n'
        "        for (int i = 1; i < argc; i++) { fputc(' ', lg); fputs(argv[i], lg); }\n"
        "        fputc('\\n', lg);\n"
        "        fclose(lg);\n"
        "    }\n"
        "    for (int i = 1; i < argc; i++) {\n"
        '        if (strstr(argv[i], "badframe")) return 1;\n'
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
    subprocess.run([gcc, str(ffmpeg_c), "-o", str(ffmpeg_exe)], check=True, capture_output=True)
    return probe_exe, ffmpeg_exe


def py_cache_key(source: Path, seconds: float, width: int) -> str:
    key = f"{source}|{round(source.stat().st_mtime, 3)}|{seconds:.2f}|{width}"
    return hashlib.sha1(key.encode("utf-8")).hexdigest()[:20]


def py_crop_name(frame: Path, crop) -> str:
    x, y, w, h = py_picker._norm_crop(crop)
    digest = hashlib.sha1(
        f"{frame.name}|{x:.4f}|{y:.4f}|{w:.4f}|{h:.4f}".encode("utf-8")
    ).hexdigest()[:20]
    return f"c_{digest}.jpg"


def read_log(log_path: Path) -> list[str]:
    if not log_path.is_file():
        return []
    lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()
    # 启动时的环境日志会跑一次 `ffmpeg -version` / `ffprobe -version`（与 Python 版一致），
    # 那是版本探测，不算选帧/探测调用
    return [line for line in lines if line and not line.endswith("-version")]


def count_lines(log_path: Path, prefix: str) -> int:
    return sum(1 for line in read_log(log_path) if line.startswith(prefix))


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-pick-"))
    server = None
    try:
        root = work / "media"
        root.mkdir()
        outside = work / "outside"
        outside.mkdir()
        cache_bin = work / "bin"
        frame_path = work / "sample.jpg"
        jpeg_bytes = make_jpeg(frame_path)
        call_log = work / "calls.log"
        probe_exe, ffmpeg_exe = build_logging_fakes(cache_bin, jpeg_bytes, call_log)
        print(f"伪 ffprobe: {probe_exe}")
        print(f"伪 ffmpeg : {ffmpeg_exe}")

        movie = root / "Movie.strm"
        movie.write_text("http://127.0.0.1:9/video.mp4\n", encoding="utf-8")
        slow = root / "Slow.strm"
        slow.write_text("http://127.0.0.1:9/slow.mp4\n", encoding="utf-8")
        bad = root / "BadFrame.strm"
        bad.write_text("http://127.0.0.1:9/badframe.mp4\n", encoding="utf-8")
        nolink = root / "NoLink.strm"
        nolink.write_text("this is not a link\n", encoding="utf-8")
        titled = root / "Titled.strm"
        titled.write_text("http://127.0.0.1:9/titled.mp4\n", encoding="utf-8")
        stranger = outside / "Other.strm"
        stranger.write_text("http://127.0.0.1:9/other.mp4\n", encoding="utf-8")

        db_path = work / "state.db"
        py_store = PyStateStore(db_path)
        py_store.ensure([
            (str(titled), titled.stat().st_size, round(titled.stat().st_mtime, 3)),
        ])
        py_store.mark_ok(str(titled), "自定义标题", 88.0)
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

        framecache = work / "framecache"
        movie_s = str(movie)
        target = build_target(movie)
        expected_cands = py_picker.FramePicker._candidates(None, 120.5, 12)

        print("\n[1] /api/frames/plan 候选帧与探测缓存")
        q_path = urllib.parse.quote(movie_s, safe="")
        r = http(base, "GET", f"/api/frames/plan?path={q_path}&count=12")
        j = r.json()
        check("plan 返回 200", r.status == 200, f"{r.status} {j}")
        check("plan.path 为解析后的绝对路径", j.get("path") == movie_s, str(j.get("path")))
        check("plan.url 为 strm 里的播放地址", j.get("url") == "http://127.0.0.1:9/video.mp4",
              str(j.get("url")))
        check("plan 时长与视频尺寸",
              j.get("duration") == 120.5 and j.get("size") == 1000000
              and j.get("width") == 1280 and j.get("height") == 720,
              str({k: j.get(k) for k in ("duration", "size", "width", "height")}))
        check("plan 候选时间点与 Python 一致", j.get("candidates") == expected_cands,
              f"{j.get('candidates')} != {expected_cands}")
        check("plan 状态默认 new、无手选",
              j.get("status") == "new" and j.get("title") == "" and j.get("frame_at") == 0,
              str({k: j.get(k) for k in ("status", "title", "frame_at")}))
        check("plan.artifacts 全为 0",
              j.get("artifacts") == {"nfo": 0, "poster": 0, "fanart": 0, "thumb": 0},
              str(j.get("artifacts")))
        check("plan.ratios 与配置一致",
              j.get("ratios") == {"poster": [1000, 1500], "fanart": [1920, 1080],
                                  "thumb": [1000, 562]},
              str(j.get("ratios")))
        check("首次 plan 调用了一次 ffprobe", count_lines(call_log, "ffprobe") == 1,
              str(count_lines(call_log, "ffprobe")))
        r = http(base, "GET", f"/api/frames/plan?path={q_path}&count=4")
        j4 = r.json()
        check("再次 plan 走缓存不再探测", count_lines(call_log, "ffprobe") == 1
              and len(j4.get("candidates") or []) == 4,
              f"ffprobe={count_lines(call_log, 'ffprobe')} n={len(j4.get('candidates') or [])}")
        check("短候选列表与 Python 一致",
              j4.get("candidates") == py_picker.FramePicker._candidates(None, 120.5, 4),
              str(j4.get("candidates")))
        r = http(base, "GET", f"/api/frames/plan?path={q_path}&count=3")
        check("count 越界返回 422", r.status == 422, f"{r.status} {r.body[:120]!r}")

        print("\n[2] /api/frames/frame 抓帧、缓存与裁切预览")
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=12.5&sid=tabA")
        check("主帧返回 200", r.status == 200, f"{r.status} {r.body[:120]!r}")
        check("主帧 Content-Type 为 image/jpeg",
              r.header("content-type").startswith("image/jpeg"), r.header("content-type"))
        check("主帧 Cache-Control 为 private, max-age=1800",
              r.header("cache-control") == "private, max-age=1800", r.header("cache-control"))
        check("主帧内容为伪 ffmpeg 输出的 JPEG", r.body == jpeg_bytes,
              f"{len(r.body)} vs {len(jpeg_bytes)}")
        full_key = py_cache_key(movie, 12.5, 0)
        full_file = framecache / f"{full_key}.jpg"
        check("帧缓存文件名与 Python 算法一致", full_file.is_file()
              and full_file.read_bytes() == jpeg_bytes, str(full_file))
        ff_after_main = count_lines(call_log, "ffmpeg")
        check("主帧调用了一次 ffmpeg", ff_after_main == 1, str(ff_after_main))
        last_call = [line for line in read_log(call_log) if line.startswith("ffmpeg")][-1]
        check("主帧定位包含 -ss 与目标秒数",
              "-ss 12.500" in last_call and "video.mp4" in last_call, last_call[:200])
        # 缓存命中：不再调用 ffmpeg，mtime 被刷新
        before_mtime = full_file.stat().st_mtime
        time.sleep(1.1)
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=12.5&sid=tabA")
        check("同参数再请求命中缓存", r.status == 200 and r.body == jpeg_bytes
              and count_lines(call_log, "ffmpeg") == ff_after_main,
              f"ffmpeg={count_lines(call_log, 'ffmpeg')}")
        check("命中缓存刷新文件时间戳（避免被清掉）",
              full_file.stat().st_mtime > before_mtime + 0.5,
              f"{before_mtime} -> {full_file.stat().st_mtime}")

        # 缩略图：同秒原图已在缓存里，直接缩放，不再调 ffmpeg
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=12.5&width=260&fast=1")
        small_file = framecache / f"{py_cache_key(movie, 12.5, 260)}.jpg"
        check("缩略图复用原图缩放成功", r.status == 200 and small_file.is_file()
              and count_lines(call_log, "ffmpeg") == ff_after_main,
              f"{r.status} ffmpeg={count_lines(call_log, 'ffmpeg')}")
        if small_file.is_file():
            size = Image.open(small_file).size
            check("缩略图尺寸按原图比例缩到 260 宽",
                  size == (260, round(270 * 260 / 480)), str(size))

        # 没有原图缓存的候选缩略图：走快速通道，自己抓一次
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=20&width=260&fast=1")
        check("新候选缩略图走 ffmpeg 抓取", r.status == 200
              and count_lines(call_log, "ffmpeg") == ff_after_main + 1,
              f"{r.status} ffmpeg={count_lines(call_log, 'ffmpeg')}")

        # 取景框裁切预览
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=12.5&crop=0.25,0.25,0.5,0.5")
        check("取景框预览返回 200", r.status == 200, f"{r.status} {r.body[:120]!r}")
        crop_file = framecache / py_crop_name(full_file, (0.25, 0.25, 0.5, 0.5))
        check("取景框缓存文件名与 Python 一致", crop_file.is_file(), str(crop_file))
        if crop_file.is_file():
            size = Image.open(crop_file).size
            check("取景框裁切尺寸与 Python 一致", size == (240, 135), str(size))
        check("取景框预览不额外调用 ffmpeg",
              count_lines(call_log, "ffmpeg") == ff_after_main + 1,
              str(count_lines(call_log, "ffmpeg")))

        # 抓帧失败 → 504
        bad_q = urllib.parse.quote(str(bad), safe="")
        r = http(base, "GET", f"/api/frames/frame?path={bad_q}&t=33&sid=tabB")
        expect_detail = (py_picker.clock(33) + " 这一帧抓不下来：链接可能已失效，"
                         "或这个位置无法解码（换一个时间点再试）")
        check("抓不下帧返回 504 与提示文案",
              r.status == 504 and r.json().get("detail") == expect_detail,
              f"{r.status} {r.body[:200]!r}")

        # 参数与越界错误
        r = http(base, "GET", "/api/frames/frame?t=1")
        check("缺少 path 返回 422", r.status == 422, f"{r.status}")
        r = http(base, "GET", "/api/frames/frame?path=&t=1")
        check("空 path 返回 400 缺少路径参数",
              r.status == 400 and r.json().get("detail") == "缺少路径参数",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "GET", "/api/frames/frame?path=relative.strm&t=1")
        check("相对路径返回 400", r.status == 400
              and r.json().get("detail") == "路径必须是绝对路径",
              f"{r.status} {r.body[:120]!r}")
        out_q = urllib.parse.quote(str(stranger), safe="")
        r = http(base, "GET", f"/api/frames/frame?path={out_q}&t=1")
        check("扫描目录外返回 403", r.status == 403
              and r.json().get("detail") == "该路径不在扫描目录内，已拒绝",
              f"{r.status} {r.body[:120]!r}")
        miss_q = urllib.parse.quote(str(root / "missing.strm"), safe="")
        r = http(base, "GET", f"/api/frames/frame?path={miss_q}&t=1")
        check("文件不存在返回 404", r.status == 404
              and r.json().get("detail") == "文件不存在", f"{r.status} {r.body[:120]!r}")
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=1&crop=1,2,3")
        check("取景框格式不对返回 400",
              r.status == 400 and r.json().get("detail") == "取景框格式不对，应为 x,y,w,h",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=1&crop=0.1,0.1,a,0.5")
        check("取景框数值不合法返回 400",
              r.status == 400 and r.json().get("detail") == "取景框数值不合法",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "GET", f"/api/frames/frame?path={q_path}&t=1&crop=1.0,0,0.5,0.5")
        check("取景框越界返回 400",
              r.status == 400 and r.json().get("detail") == "取景框超出画面范围",
              f"{r.status} {r.body[:120]!r}")

        print("\n[3] /api/frames/apply 用选中帧重出图")
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 12.5,
            "kinds": ["poster", "fanart", "thumb"], "refresh": False,
        })
        j = r.json()
        check("apply 返回 200 与成功文案", r.status == 200 and j.get("ok") is True
              and j.get("message") == "已用 0:12 这一帧生成海报、背景图、缩略图",
              f"{r.status} {j}")
        check("apply 返回 seconds/label",
              j.get("seconds") == 12.5 and j.get("label") == "0:12", str(j))
        check("apply 产物尺寸 1000×1500 / 1920×1080 / 1000×562",
              {k: Image.open(p).size for k, p in
               (("poster", target.poster), ("fanart", target.fanart), ("thumb", target.thumb))}
              == {"poster": (1000, 1500), "fanart": (1920, 1080), "thumb": (1000, 562)},
              str({k: (p.exists(), Image.open(p).size if p.exists() else None)
                   for k, p in (("poster", target.poster), ("fanart", target.fanart),
                                ("thumb", target.thumb))}))
        check("apply 返回的 artifacts 与磁盘一致",
              j.get("artifacts") == py_artifacts(target),
              f"{j.get('artifacts')} != {py_artifacts(target)}")

        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        row = dict(conn.execute("SELECT * FROM items WHERE path=?", (movie_s,)).fetchone())
        conn.close()
        check("apply 新建记录并标记 ok",
              row["status"] == "ok" and row["attempts"] == 1 and row["reason"] == "",
              str({k: row[k] for k in ("status", "attempts", "reason")}))
        check("apply 回写标题、时长与手选位置",
              row["title"] == py_nfo.display_title("Movie") and row["duration"] == 120.5
              and row["frame_at"] == 12.5,
              str({k: row[k] for k in ("title", "duration", "frame_at")}))
        check("apply 回写文件签名",
              row["size"] == movie.stat().st_size
              and abs(row["mtime"] - round(movie.stat().st_mtime, 3)) < 0.002,
              f"size={row['size']} mtime={row['mtime']} vs {movie.stat().st_size}")

        # 指定 kinds + 取景框只裁海报
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 12.5,
            "kinds": ["poster", "fanart"], "crop": [0.0, 0.0, 0.5, 1.0],
            "crop_for": "poster", "refresh": False,
        })
        j = r.json()
        check("取景框 apply 返回 200 与裁切说明", r.status == 200
              and j.get("message") == "已用 0:12 这一帧生成海报、背景图（海报按取景框裁切）",
              f"{r.status} {j}")
        crop_poster = framecache / py_crop_name(full_file, (0.0, 0.0, 0.5, 1.0))
        check("海报取景框裁切缓存存在且尺寸正确",
              crop_poster.is_file() and Image.open(crop_poster).size == (240, 270),
              str(crop_poster))
        check("海报仍为 1000×1500、背景图未按取景框裁切",
              Image.open(target.poster).size == (1000, 1500)
              and Image.open(target.fanart).size == (1920, 1080),
              str(Image.open(target.poster).size))

        # 背景图取景框：crop_for=fanart，scope 文案只提背景图
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 20.0, "kinds": ["poster", "fanart"],
            "crop": [0.0, 0.0, 1.0, 0.5], "crop_for": "fanart", "refresh": False,
        })
        j = r.json()
        check("fanart 取景框 scope 文案", r.status == 200
              and j.get("message") == "已用 0:20 这一帧生成海报、背景图（背景图按取景框裁切）"
              and j.get("seconds") == 20.0, f"{r.status} {j}")
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 12.5, "kinds": ["poster"],
            "crop": [0.0, 0.0, 1.0, 0.5], "crop_for": "weird", "refresh": False,
        })
        j = r.json()
        check("非法 crop_for 退化为 all 文案", r.status == 200
              and j.get("message") == "已用 0:12 这一帧生成海报（按取景框裁切）",
              f"{r.status} {j}")

        # kinds 缺省 → poster + fanart
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 12.5, "refresh": False,
        })
        j = r.json()
        check("kinds 缺省为海报+背景图", r.status == 200
              and j.get("message") == "已用 0:12 这一帧生成海报、背景图", f"{r.status} {j}")

        # 已有标题的条目保留原标题
        r = http(base, "POST", "/api/frames/apply", {
            "path": str(titled), "seconds": 8.0, "kinds": ["poster"], "refresh": False,
        })
        check("已有标题文件 apply 成功", r.status == 200, f"{r.status} {r.body[:100]!r}")
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        row = dict(conn.execute("SELECT * FROM items WHERE path=?", (str(titled),)).fetchone())
        conn.close()
        check("已有标题条目保留原标题", row["title"] == "自定义标题"
              and row["status"] == "ok" and row["frame_at"] == 8.0, str(row))
        check("apply(8s) 画面缓存与缩略图渲染完成",
              Image.open(build_target(titled).poster).size == (1000, 1500))

        # 错误入参
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "seconds": 1.0,
                                                     "kinds": []})
        check("kinds 为空返回 400",
              r.status == 400
              and r.json().get("detail") == "至少选一种图片（海报 / 背景图 / 缩略图）",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "seconds": 1.0,
                                                     "kinds": ["banner"]})
        check("kinds 全部非法按空处理", r.status == 400, f"{r.status} {r.body[:120]!r}")
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "kinds": ["poster"]})
        check("缺 seconds 返回 400 时间点不合法",
              r.status == 400 and r.json().get("detail") == "时间点不合法",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "seconds": -1,
                                                     "kinds": ["poster"]})
        check("负 seconds 返回 400", r.status == 400
              and r.json().get("detail") == "时间点不合法", f"{r.status}")
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "seconds": 1.0,
                                                     "kinds": ["poster"],
                                                     "crop": [0.1, 0.2, 0.5]})
        check("apply 取景框长度不对返回 400",
              r.status == 400 and r.json().get("detail") == "取景框格式不对，应为 x,y,w,h",
              f"{r.status} {r.body[:120]!r}")
        r = http(base, "POST", "/api/frames/apply", {"path": movie_s, "seconds": 1.0,
                                                     "kinds": ["poster"],
                                                     "crop": [0.0, 0.0, 0.01, 0.5]})
        check("apply 取景框越界返回 400",
              r.status == 400 and r.json().get("detail") == "取景框超出画面范围",
              f"{r.status} {r.body[:120]!r}")

        print("\n[4] plan 回看与 /api/frames/auto")
        r = http(base, "GET", f"/api/frames/plan?path={q_path}&count=12")
        j = r.json()
        art = py_artifacts(target)
        check("plan 现在带出 ok 状态、标题、手选位置与产物",
              j.get("status") == "ok" and j.get("title") == py_nfo.display_title("Movie")
              and j.get("frame_at") == 12.5 and j.get("artifacts") == art,
              str({k: j.get(k) for k in ("status", "title", "frame_at", "artifacts")}))

        r = http(base, "POST", "/api/frames/auto", {"path": movie_s})
        j = r.json()
        check("auto 返回 200 与提示文案", r.status == 200 and j.get("ok") is True
              and j.get("message") == "已取消手选，下次重刮会按采样自动挑帧（现有图片不变）",
              f"{r.status} {j}")
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        row = dict(conn.execute("SELECT * FROM items WHERE path=?", (movie_s,)).fetchone())
        conn.close()
        check("auto 后 frame_at 归零且状态仍为 ok",
              row["frame_at"] == 0.0 and row["status"] == "ok", str(row))
        r = http(base, "GET", f"/api/frames/plan?path={q_path}&count=12")
        check("plan 反映已恢复自动选帧", r.json().get("frame_at") == 0,
              str(r.json().get("frame_at")))

        # 重新手选一个位置，供下一步验证重刮沿用手选帧
        r = http(base, "POST", "/api/frames/apply", {
            "path": movie_s, "seconds": 30.0, "kinds": ["poster", "fanart", "thumb"],
            "refresh": False,
        })
        check("再次手选 30 秒", r.status == 200 and r.json().get("label") == "0:30",
              f"{r.status} {r.body[:120]!r}")

        print("\n[5] 手选帧接入整轮重刮")
        # 删掉海报，让「产物缺失」的它必须重新抓帧（overwrite=missing 下齐全的会跳过）
        target.poster.unlink()
        before_ff = count_lines(call_log, "ffmpeg")
        r = http(base, "POST", "/api/task/start?full=true")
        check("全量重刮启动", r.status == 200 and r.json().get("ok") is True
              and r.json().get("message") == "已开始全量重刮", f"{r.status} {r.json()}")
        snap = None
        deadline = time.time() + 30
        while time.time() < deadline:
            snap = http(base, "GET", "/api/status").json()
            if snap.get("state") == "idle" and snap.get("processed", 0) >= 1:
                break
            time.sleep(0.05)
        new_calls = [line for line in read_log(call_log)
                     if line.startswith("ffmpeg")][before_ff:]
        check("重刮时按手选位置 30s 抓帧",
              any("-ss 30.000" in line and "video.mp4" in line for line in new_calls),
              "\n".join(new_calls)[:600])
        check("缺的海报被补回 1000×1500",
              target.poster.is_file() and Image.open(target.poster).size == (1000, 1500),
              str(target.poster))
        conn = sqlite3.connect(str(db_path))
        conn.row_factory = sqlite3.Row
        row = dict(conn.execute("SELECT * FROM items WHERE path=?", (movie_s,)).fetchone())
        conn.close()
        check("重刮后手选位置保留", row["frame_at"] == 30.0 and row["status"] == "ok",
              str({k: row[k] for k in ("frame_at", "status")}))

        print("\n[6] 主帧后来者接管（旧请求返回 499）")
        slow_q = urllib.parse.quote(str(slow), safe="")
        result_a: dict = {}
        t0 = time.time()

        def run_a() -> None:
            r = http(base, "GET", f"/api/frames/frame?path={slow_q}&t=10&sid=tab1", timeout=20)
            result_a["status"] = r.status
            result_a["at"] = time.time()

        th = threading.Thread(target=run_a, daemon=True)
        th.start()
        deadline = time.time() + 6
        while time.time() < deadline:
            if any("slow" in line for line in read_log(call_log) if line.startswith("ffmpeg")):
                break
            time.sleep(0.05)
        time.sleep(0.15)
        b_start = time.time()
        r_b = http(base, "GET", f"/api/frames/frame?path={slow_q}&t=20&sid=tab1", timeout=20)
        b_end = time.time()
        th.join(6)
        check("新主帧正常返回 200", r_b.status == 200 and len(r_b.body) == len(jpeg_bytes),
              f"{r_b.status} len={len(r_b.body)}")
        check("被接管的旧主帧返回 499 空响应",
              result_a.get("status") == 499, str(result_a))
        check("旧主帧在新请求到达后很快被中断（不等 3 秒）",
              bool(result_a) and result_a["at"] - b_start < 2.0,
              f"delta={result_a.get('at', 0) - b_start:.2f}s")
        check("旧请求先于新请求结束", bool(result_a) and result_a["at"] < b_end,
              f"a={result_a.get('at', 0) - t0:.2f}s b={b_end - t0:.2f}s")

        print("\n[7] 探测失败的报错")
        nolink_q = urllib.parse.quote(str(nolink), safe="")
        r = http(base, "GET", f"/api/frames/plan?path={nolink_q}&count=12")
        detail = (r.json() or {}).get("detail", "")
        check("strm 无地址 plan 返回 400 并带前缀",
              r.status == 400 and detail.startswith("读不到视频信息：") and "播放地址" in detail,
              f"{r.status} {r.body[:200]!r}")

        # 日志里应有手动选帧记录
        log_files = sorted((work / "logs").glob("*.log"))
        stdout_text = log_path.read_text(encoding="utf-8", errors="replace")
        log_text = stdout_text + "\n" + "\n".join(
            p.read_text(encoding="utf-8", errors="replace") for p in log_files)
        check("日志含「手动选帧」与「已恢复自动选帧」",
              "手动选帧" in log_text and "已恢复自动选帧" in log_text, log_text[-800:])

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
