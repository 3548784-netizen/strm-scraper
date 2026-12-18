#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（缩略图缓存 thumbs）端到端验收。

让真实 Rust 进程跑起来，用 Pillow 造原图（海报 1000×1500、背景图 1920×1080、
缩略图 1000×562），核对：

- `/api/files/image`：未登录 401、参数校验 422/400/403/404、原图直出、
  `w` 缩略图尺寸、缓存文件名与 Python `ThumbCache` 同一指纹算法、命中刷新
  mtime、原图不比宽度宽时直出原图、源图更新后自动换缓存；
- 跨语言共用缓存：Python 先生成的缓存 Rust 直接复用（字节一致），
  Rust 生成的缓存 Python 也认（返回同一路径）；
- `/api/files/art-image`：JPG / PNG 原图与缩略图、媒体类型、非图片 404；
- 并发生成同宽度缩略图只落一个缓存文件；
- 缓存宽度夹取（16～512）。

用法：
    python tools/check_rust_phase2_thumbs.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有 Pillow。
"""
from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))

try:
    from PIL import Image
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少 Pillow，请先 pip install pillow：{exc}")

from check_rust_phase2 import binary_path, free_port  # noqa: E402
from scraper.thumbs import ThumbCache as PyThumbCache  # noqa: E402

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


class Client:
    """带 cookie 的简易 HTTP 客户端。"""

    def __init__(self, base: str):
        self.base = base
        self.opener = urllib.request.build_opener(
            urllib.request.HTTPCookieProcessor()
        )

    def request(self, method: str, path: str, body=None, timeout: float = 30) -> Response:
        data = None
        headers = {"Accept": "*/*"}
        if body is not None:
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(
            self.base + path, data=data, headers=headers, method=method
        )
        try:
            with self.opener.open(req, timeout=timeout) as resp:
                return Response(resp.status, resp.read(), dict(resp.headers))
        except urllib.error.HTTPError as exc:
            return Response(exc.code, exc.read(), dict(exc.headers))


def make_image(path: Path, w: int, h: int, fmt: str = "JPEG", quality: int = 90) -> bytes:
    img = Image.new("RGB", (w, h))
    px = img.load()
    for y in range(h):
        for x in range(w):
            if (x // 24 + y // 24) % 2 == 0:
                px[x, y] = (30 + x * 200 // w, 60 + y * 170 // h, 120)
            else:
                px[x, y] = (210 - x * 120 // w, 180, 50 + y * 130 // h)
    if fmt == "JPEG":
        img.save(path, "JPEG", quality=quality)
    else:
        img.save(path, fmt)
    return path.read_bytes()


def q(text: str) -> str:
    return urllib.parse.quote(text, safe="")


def py_thumb_name(source: Path, width: int) -> str:
    st = source.stat()
    fp = f"{source}|{st.st_mtime_ns}|{st.st_size}"
    digest = hashlib.sha1(f"{fp}|{width}".encode("utf-8")).hexdigest()[:20]
    return f"{digest}.jpg"


def cache_files(thumbs_dir: Path) -> list[Path]:
    if not thumbs_dir.is_dir():
        return []
    return sorted(p for p in thumbs_dir.glob("*.jpg") if p.is_file())


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-thumb-"))
    server = None
    try:
        root = work / "media"
        root.mkdir()
        outside = work / "outside"
        outside.mkdir()
        thumbs_dir = work / "thumbs"
        db_path = work / "state.db"

        movie = root / "Movie.strm"
        movie.write_text("http://127.0.0.1:9/video.mp4\n", encoding="utf-8")
        small = root / "Small.strm"
        small.write_text("http://127.0.0.1:9/small.mp4\n", encoding="utf-8")
        ghost = root / "Ghost.strm"
        ghost.write_text("http://127.0.0.1:9/ghost.mp4\n", encoding="utf-8")
        raw_stranger = outside / "Other.strm"
        raw_stranger.write_text("http://127.0.0.1:9/other.mp4\n", encoding="utf-8")

        poster = root / "Movie-poster.jpg"
        fanart = root / "Movie-fanart.jpg"
        thumb = root / "Movie-thumb.jpg"
        make_image(poster, 1000, 1500)
        make_image(fanart, 1920, 1080)
        make_image(thumb, 1000, 562)
        small_poster = root / "Small-poster.jpg"
        make_image(small_poster, 60, 90)

        art_jpg = root / "art.jpg"
        make_image(art_jpg, 800, 600)
        art_png = root / "art.png"
        make_image(art_png, 640, 480, fmt="PNG")
        note = root / "note.txt"
        note.write_text("hello", encoding="utf-8")
        outside_jpg = outside / "secret.jpg"
        make_image(outside_jpg, 300, 300)

        # Python 端先生成 poster@96 的缓存，稍后验证 Rust 直接复用同一文件
        poster_q = q(str(poster))
        py_cache = PyThumbCache(thumbs_dir)
        py_served = py_cache.get(poster, 96)
        py_served_bytes = py_served.read_bytes()
        check(
            "Python 预生成缓存文件名符合指纹规则",
            py_served.name == py_thumb_name(poster, 96),
            f"{py_served.name} != {py_thumb_name(poster, 96)}",
        )
        py_served_mtime = py_served.stat().st_mtime_ns

        port = free_port()
        cfg_path = work / "config.yaml"
        cfg_path.write_text(
            f"""scan:
  roots: [{json.dumps(str(root))}]
  extensions: [".strm"]
  recursive: true
  concurrency: 2
scrape:
  poster: {{width: 1000, height: 1500}}
  fanart: {{width: 1920, height: 1080}}
  thumb: {{enabled: true, width: 1000, height: 562}}
storage:
  state_db: {json.dumps(str(db_path))}
web:
  host: "127.0.0.1"
  port: {port}
  auth:
    enabled: true
    file: {json.dumps(str(work / "auth.json"))}
    session_hours: 12
log:
  dir: {json.dumps(str(work / "logs"))}
  level: "INFO"
  console: false
""",
            encoding="utf-8",
        )

        env = dict(os.environ)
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
        anon = Client(base)
        health = None
        for _ in range(120):
            if server.poll() is not None:
                break
            try:
                r = anon.request("GET", "/api/health")
                if r.status == 200:
                    health = r.json()
                    break
            except Exception:
                time.sleep(0.1)
        if not health:
            log_handle.flush()
            print(log_path.read_text(encoding="utf-8", errors="replace")[-3000:])
            raise SystemExit("Rust 服务未启动")

        print("\n[1] 鉴权与参数校验")
        r = anon.request("GET", f"/api/files/image?kind=poster&path={poster_q}&w=96")
        j = r.json() if r.body.startswith(b"{") else {}
        check(
            "未登录访问 /api/files/image 返回 401 + need_login",
            r.status == 401 and j.get("need_login") is True,
            f"{r.status} {r.body[:120]!r}",
        )
        r = anon.request("GET", f"/api/files/art-image?path={q(str(art_jpg))}&w=96")
        check("未登录访问 /api/files/art-image 返回 401", r.status == 401, str(r.status))

        client = Client(base)
        r = client.request(
            "POST", "/api/login", {"username": "admin", "password": "admin"}
        )
        check(
            "登录成功且拿到 ws_session",
            r.status == 200 and r.json().get("ok") is True
            and "ws_session=" in r.header("Set-Cookie"),
            f"{r.status} {r.header('Set-Cookie')}",
        )

        r = client.request("GET", "/api/files/image?kind=poster")
        check("缺少 path → 422", r.status == 422, f"{r.status} {r.json()}")
        for bad_w in ("600", "-1", "abc", "1.5"):
            r = client.request("GET", f"/api/files/image?kind=poster&path={poster_q}&w={bad_w}")
            check(f"w={bad_w} → 422", r.status == 422, f"{r.status} {r.body[:80]!r}")
        r = client.request("GET", f"/api/files/image?kind=poster&path={q('Movie.strm')}")
        check(
            "相对路径 → 400",
            r.status == 400 and r.json().get("detail") == "路径必须是绝对路径",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "GET", f"/api/files/image?kind=poster&path={q(str(root / '..' / 'outside' / 'Other.strm'))}"
        )
        check(
            "越界路径 → 403",
            r.status == 403 and "不在扫描目录内" in r.json().get("detail", ""),
            f"{r.status} {r.json()}",
        )
        r = client.request("GET", f"/api/files/image?kind=bogus&path={poster_q}")
        check(
            "未知 kind → 404 图片还没生成",
            r.status == 404 and r.json().get("detail") == "图片还没生成",
            f"{r.status} {r.json()}",
        )
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(ghost))}")
        check(
            "产物不存在 → 404 图片还没生成",
            r.status == 404 and r.json().get("detail") == "图片还没生成",
            f"{r.status} {r.json()}",
        )

        print("\n[2] /api/files/image 原图与缩略图")
        r = client.request("GET", f"/api/files/image?kind=fanart&path={q(str(movie))}")
        check(
            "不传 w 直出原图（字节一致）",
            r.status == 200 and r.body == fanart.read_bytes(),
            f"{r.status} len={len(r.body)}",
        )
        check(
            "响应头 image/jpeg + 私有缓存 1 天",
            r.header("Content-Type").startswith("image/jpeg")
            and r.header("Cache-Control") == "private, max-age=86400",
            f"{r.header('Content-Type')} | {r.header('Cache-Control')}",
        )
        before_files = cache_files(thumbs_dir)

        # Python 预生成的海报@96 缓存：Rust 应直接复用，字节与 Python 一致
        time.sleep(0.02)
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(movie))}&w=96")
        check("poster@96 返回 200", r.status == 200, f"{r.status} {r.body[:120]!r}")
        check(
            "Rust 复用 Python 生成的缓存（字节一致）",
            r.body == py_served_bytes,
            f"len {len(r.body)} != {len(py_served_bytes)}",
        )
        with Image.open(py_served) as im:
            check("poster@96 尺寸 96×144", im.size == (96, 144), str(im.size))
        check(
            "未新增缓存文件",
            [p.name for p in cache_files(thumbs_dir)] == [p.name for p in before_files],
            str([p.name for p in cache_files(thumbs_dir)]),
        )
        check(
            "缓存命中刷新 mtime",
            py_served.stat().st_mtime_ns > py_served_mtime,
            f"{py_served_mtime} -> {py_served.stat().st_mtime_ns}",
        )

        # 第一次由 Rust 生成的缓存：fanart@144
        r = client.request("GET", f"/api/files/image?kind=fanart&path={q(str(movie))}&w=144")
        check("fanart@144 返回 200", r.status == 200, f"{r.status}")
        with Image.open(fanart) as _:
            pass
        tmp = work / "got-fanart.jpg"
        tmp.write_bytes(r.body)
        with Image.open(tmp) as im:
            check("fanart@144 尺寸 144×81", im.size == (144, 81), str(im.size))
        fan_cache = thumbs_dir / py_thumb_name(fanart, 144)
        check(
            "Rust 生成的缓存文件名与 Python 指纹算法一致",
            fan_cache.is_file() and r.body == fan_cache.read_bytes(),
            f"{[p.name for p in cache_files(thumbs_dir)]}",
        )
        # Python 端也应认这个文件（已是最新，不会重写）
        got = PyThumbCache(thumbs_dir).get(fanart, 144)
        check(
            "Python ThumbCache 直接认 Rust 生成的缓存文件",
            got == fan_cache and got.read_bytes() == fan_cache.read_bytes(),
            f"{got} != {fan_cache}",
        )

        # 原图本身不比宽度宽：直出原图，不生成缓存
        count_before = len(cache_files(thumbs_dir))
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(small))}&w=96")
        check(
            "原图 60 宽、请求 w=96 时直出原图",
            r.status == 200 and r.body == small_poster.read_bytes(),
            f"{r.status} len={len(r.body)}",
        )
        check(
            "此时不产生新缓存",
            len(cache_files(thumbs_dir)) == count_before,
            str([p.name for p in cache_files(thumbs_dir)]),
        )
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(small))}&w=32")
        p32 = work / "got-small.jpg"
        p32.write_bytes(r.body)
        with Image.open(p32) as im:
            check("原图 60 宽、请求 w=32 时生成 32×48", im.size == (32, 48), str(im.size))
        check(
            "对应缓存文件存在",
            (thumbs_dir / py_thumb_name(small_poster, 32)).is_file(),
            str([p.name for p in cache_files(thumbs_dir)]),
        )

        # 缩略图产物 kind=thumb，宽度 64 → 高度按 562/1000 银行家舍入
        r = client.request("GET", f"/api/files/image?kind=thumb&path={q(str(movie))}&w=64")
        pt = work / "got-thumb.jpg"
        pt.write_bytes(r.body)
        with Image.open(pt) as im:
            check("thumb@64 尺寸 64×36", im.size == (64, 36), str(im.size))

        # w=512 上限（允许值）与 w=0（原图）
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(movie))}&w=512")
        p512 = work / "got-512.jpg"
        p512.write_bytes(r.body)
        with Image.open(p512) as im:
            check("poster@512 尺寸 512×768", im.size == (512, 768), str(im.size))
        check(
            "w=512 缓存名按 512 计算",
            (thumbs_dir / py_thumb_name(poster, 512)).is_file(),
            str([p.name for p in cache_files(thumbs_dir)]),
        )
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(movie))}&w=0")
        check(
            "w=0 等同于原图",
            r.status == 200 and r.body == poster.read_bytes(),
            f"{r.status} len={len(r.body)}",
        )

        # 源图更新（尺寸/内容变化）→ 指纹变化 → 自动换新缓存
        old_96 = py_served.read_bytes()
        make_image(poster, 1000, 1500, quality=60)
        # 让 mtime 明确变化
        st = poster.stat()
        os.utime(poster, ns=(st.st_atime_ns, st.st_mtime_ns + 5_000_000_000))
        new_name = py_thumb_name(poster, 96)
        check("源图更新后指纹名变化", new_name != py_served.name, new_name)
        r = client.request("GET", f"/api/files/image?kind=poster&path={q(str(movie))}&w=96")
        new_file = thumbs_dir / new_name
        check(
            "源图更新后重新生成缓存（旧缓存不再被引用）",
            r.status == 200 and new_file.is_file() and r.body != old_96
            and r.body == new_file.read_bytes(),
            f"{r.status} {new_name} exists={new_file.is_file()}",
        )

        print("\n[3] /api/files/art-image 候选封面图")
        art_q = q(str(art_jpg))
        r = client.request("GET", f"/api/files/art-image?path={art_q}&w=192")
        check(
            "art.jpg@192 返回 jpeg 192×144",
            r.status == 200
            and r.header("Content-Type").startswith("image/jpeg")
            and r.header("Cache-Control") == "private, max-age=86400",
            f"{r.status} {r.header('Content-Type')}",
        )
        pa = work / "got-art.jpg"
        pa.write_bytes(r.body)
        with Image.open(pa) as im:
            check("art.jpg@192 尺寸 192×144", im.size == (192, 144), str(im.size))
        check(
            "art-image 缓存文件与 Python 指纹一致",
            (thumbs_dir / py_thumb_name(art_jpg, 192)).is_file(),
            str([p.name for p in cache_files(thumbs_dir)]),
        )

        png_q = q(str(art_png))
        r = client.request("GET", f"/api/files/art-image?path={png_q}")
        check(
            "art.png 不传 w 直出 PNG 原图",
            r.status == 200
            and r.header("Content-Type").startswith("image/png")
            and r.body == art_png.read_bytes(),
            f"{r.status} {r.header('Content-Type')}",
        )
        r = client.request("GET", f"/api/files/art-image?path={png_q}&w=160")
        pa2 = work / "got-art-png.jpg"
        pa2.write_bytes(r.body)
        with Image.open(pa2) as im:
            check(
                "art.png@160 压成 JPEG 160×120",
                r.status == 200
                and r.header("Content-Type").startswith("image/jpeg")
                and im.size == (160, 120),
                f"{r.status} {r.header('Content-Type')}",
            )
        r = client.request("GET", f"/api/files/art-image?path={q(str(movie))}")
        check(
            "非图片后缀 → 404 图片不存在",
            r.status == 404 and r.json().get("detail") == "图片不存在",
            f"{r.status} {r.json()}",
        )
        r = client.request("GET", f"/api/files/art-image?path={q(str(note))}")
        check("txt 文件 → 404", r.status == 404, str(r.status))
        r = client.request("GET", f"/api/files/art-image?path={q(str(root / 'missing.jpg'))}")
        check("不存在的图片 → 404", r.status == 404, str(r.status))
        r = client.request(
            "GET", f"/api/files/art-image?path={q(str(outside_jpg))}&w=96"
        )
        check("越界图片 → 403", r.status == 403, f"{r.status} {r.json()}")
        r = client.request("GET", f"/api/files/art-image?path={png_q}&w=999")
        check("art-image w 超范围 → 422", r.status == 422, str(r.status))

        print("\n[4] 并发生成同一缩略图")
        before = len(cache_files(thumbs_dir))
        conc_name = py_thumb_name(fanart, 200)
        conc_ok: list[bool] = []
        bodies: list[bytes] = []
        lock = threading.Lock()

        def worker():
            resp = client.request(
                "GET", f"/api/files/image?kind=fanart&path={q(str(movie))}&w=200"
            )
            with lock:
                conc_ok.append(resp.status == 200)
                bodies.append(resp.body)

        threads = [threading.Thread(target=worker) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        check(
            "8 路并发都返回 200 且内容一致",
            len(conc_ok) == 8 and all(conc_ok)
            and len(set(bodies)) == 1 and len(bodies[0]) > 0,
            f"ok={conc_ok} uniq={len(set(bodies))}",
        )
        after_files = cache_files(thumbs_dir)
        check(
            "并发只新增这一个缓存文件",
            len(after_files) == before + 1
            and (thumbs_dir / conc_name).is_file(),
            f"{before} -> {len(after_files)} expect {conc_name}",
        )
        pc = work / "got-conc.jpg"
        pc.write_bytes(bodies[0])
        with Image.open(pc) as im:
            # 1080×200/1920 = 112.5，Python round 与 Rust round_ties_even 都取 112
            check("并发结果尺寸 200×112", im.size == (200, 112), str(im.size))

        print("\n[5] 汇总")
        print(f"通过 {PASSES} 项，失败 {len(FAILS)} 项")
        if FAILS:
            print("\n失败明细：")
            for line in FAILS:
                print("  -", line)
            return 1
        return 0
    finally:
        if server is not None and server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except Exception:
                server.kill()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
