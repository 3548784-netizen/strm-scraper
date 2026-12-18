#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（文件夹封面 folderart）端到端验收。

让真实 Rust 进程跑起来，用 Pillow 造图与目录树，核对：

- `/api/files/folder-poster`：只给「只有子目录」的层补 folder.jpg / poster.jpg /
  fanart.jpg；向上补到扫描根下一层；产物尺寸与 Python `folderart` 对照；
  已就绪跳过；旧版 NFO / 多余副本清理（字节相同的才删）；force 重画；
  指定封面优先；指定图被删后退回自动挑；无源图 / 路径越界 / 空目标文案；
- `/api/files/art-candidates`：候选排序与字段、衍生物排除、当前封面反查、
  指定后 current 取指定值；
- `/api/files/art-pin`：指定 / 换指定 / 取消指定（立即重画并落库）、
  取景框外图片拒绝、坏图不覆盖旧图、源图是本层旧封面时先裁旧名字条；
- 参数与权限错误码（400 / 403 / 404 / 422 / 401）。

用法：
    python tools/check_rust_phase2_folderart.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有 Pillow。
"""
from __future__ import annotations

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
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
from scraper import folderart as py_folderart  # noqa: E402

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
    def __init__(self, base: str):
        self.base = base
        self.opener = urllib.request.build_opener(
            urllib.request.HTTPCookieProcessor()
        )

    def request(self, method: str, path: str, body=None, timeout: float = 60) -> Response:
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


def make_image(path: Path, w: int, h: int, fmt: str | None = None, seed: int = 0) -> bytes:
    img = Image.new("RGB", (w, h))
    px = img.load()
    for y in range(h):
        for x in range(w):
            if (x // 30 + y // 30 + seed) % 2 == 0:
                px[x, y] = (30 + (x * 180 // max(w, 1)), 60 + (y * 150 // max(h, 1)), 110)
            else:
                px[x, y] = (200 - (x * 100 // max(w, 1)), 170, 60 + (y * 120 // max(h, 1)))
    path.parent.mkdir(parents=True, exist_ok=True)
    if fmt is None:
        fmt = "PNG" if path.suffix.lower() == ".png" else "JPEG"
    img.save(path, fmt, quality=90) if fmt == "JPEG" else img.save(path, fmt)
    return path.read_bytes()


def q(text: str) -> str:
    return urllib.parse.quote(text, safe="")


def dims(path: Path) -> tuple[int, int]:
    with Image.open(path) as im:
        return im.size


def is_jpeg(path: Path) -> bool:
    raw = path.read_bytes()
    return raw[:2] == b"\xff\xd8" and len(raw) > 200


def norm_key(path: Path) -> str:
    return os.path.normcase(os.path.normpath(os.path.abspath(str(path))))


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-folderart-"))
    server = None
    try:
        root = work / "media"
        root.mkdir()
        outside = work / "outside"
        outside.mkdir()
        make_image(outside / "secret.jpg", 300, 400)

        # ---------- 夹具：合集（只有子目录） ----------
        coll = root / "合集"
        ep1 = coll / "第 1 部"
        ep2 = coll / "第 2 部"
        ep1.mkdir(parents=True)
        ep2.mkdir(parents=True)
        (ep1 / "A.strm").write_text("http://127.0.0.1:9/a.mp4\n", encoding="utf-8")
        (ep2 / "B.strm").write_text("http://127.0.0.1:9/b.mp4\n", encoding="utf-8")
        make_image(ep1 / "A-poster.jpg", 800, 1200, seed=1)
        make_image(ep2 / "B-poster.jpg", 600, 900, seed=2)

        # 直接放视频的单层目录：不该补文件夹封面
        series = root / "剧集"
        series.mkdir()
        (series / "C.strm").write_text("http://127.0.0.1:9/c.mp4\n", encoding="utf-8")
        make_image(series / "C-poster.jpg", 1000, 1500, seed=3)

        # 多层链：从最底层文件往上补到扫描根下一层
        chain = root / "合集链"
        season = chain / "第一季"
        epx = season / "第1部"
        epx.mkdir(parents=True)
        (epx / "X.strm").write_text("http://127.0.0.1:9/x.mp4\n", encoding="utf-8")
        make_image(epx / "X-poster.jpg", 600, 900, seed=4)

        # 整棵子树都没有海报
        nosrc = root / "无图合集"
        (nosrc / "第1部").mkdir(parents=True)
        (nosrc / "第1部" / "N.strm").write_text("http://127.0.0.1:9/n.mp4\n", encoding="utf-8")

        # ---------- 夹具：候选封面 / 指定封面 ----------
        c3 = root / "合集3"
        c3.mkdir()
        (c3 / "E.strm").write_text("http://127.0.0.1:9/e.mp4\n", encoding="utf-8")
        make_image(c3 / "folder.jpg", 100, 150, seed=5)
        c3_ep1 = c3 / "第1部"
        c3_ep1.mkdir()
        make_image(c3_ep1 / "A-poster.jpg", 800, 1200, seed=6)
        make_image(c3_ep1 / "A-fanart.jpg", 1920, 1080, seed=7)
        make_image(c3_ep1 / "folder.jpg", 120, 180, seed=8)
        make_image(c3_ep1 / "第1部-poster.jpg", 800, 1200, seed=9)
        c3_deep = c3 / "第2部" / "sub"
        c3_deep.mkdir(parents=True)
        make_image(c3_deep / "深处-poster.jpg", 600, 900, seed=10)
        (c3 / "坏图.jpg").write_bytes(b"broken image bytes")

        # 空文件夹（无候选）
        empty = root / "空合集"
        (empty / "第1部").mkdir(parents=True)
        (empty / "第1部" / "Only.strm").write_text(
            "http://127.0.0.1:9/o.mp4\n", encoding="utf-8"
        )

        db_path = work / "state.db"
        port = free_port()
        cfg_path = work / "config.yaml"
        cfg_path.write_text(
            f"""scan:
  roots: [{json.dumps(str(root))}]
  extensions: [".strm"]
  recursive: true
  concurrency: 2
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

        log_path = work / "server.out"
        log_handle = log_path.open("wb")
        server = subprocess.Popen(
            [str(binary), "-c", str(cfg_path)],
            cwd=str(ROOT),
            stdout=log_handle,
            stderr=subprocess.STDOUT,
            env=dict(os.environ),
        )
        base = f"http://127.0.0.1:{port}"
        anon = Client(base)
        health = None
        for _ in range(150):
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
        r = anon.request("POST", "/api/files/folder-poster", {"dirs": [str(coll)]})
        check(
            "未登录 POST folder-poster → 401 + need_login",
            r.status == 401 and r.json().get("need_login") is True,
            f"{r.status} {r.body[:120]!r}",
        )
        r = anon.request("GET", f"/api/files/art-candidates?path={q(str(c3))}")
        check("未登录 art-candidates → 401", r.status == 401, str(r.status))
        r = anon.request(
            "POST", "/api/files/art-pin", {"dir": str(c3), "source": ""}
        )
        check("未登录 art-pin → 401", r.status == 401, str(r.status))

        client = Client(base)
        r = client.request(
            "POST", "/api/login", {"username": "admin", "password": "admin"}
        )
        check(
            "登录成功",
            r.status == 200 and r.json().get("ok") is True,
            f"{r.status} {r.body[:100]!r}",
        )

        r = client.request("POST", "/api/files/folder-poster", {})
        check(
            "folder-poster 没勾选 → 400 先勾选文件夹",
            r.status == 400 and r.json().get("detail") == "先勾选文件夹",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(outside)]}
        )
        check(
            "folder-poster 全越界 → 400 都不在媒体库目录里",
            r.status == 400
            and r.json().get("detail") == "选中的路径都不在媒体库目录里",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(root / "不存在")]}
        )
        check(
            "folder-poster 不存在的目录也算拒绝 → 400",
            r.status == 400
            and r.json().get("detail") == "选中的路径都不在媒体库目录里",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/art-pin", {"source": "x"}
        )
        check(
            "art-pin 缺 dir → 400 缺少路径参数",
            r.status == 400 and r.json().get("detail") == "缺少路径参数",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": "合集3", "source": ""}
        )
        check(
            "art-pin 相对路径 → 400 路径必须是绝对路径",
            r.status == 400
            and r.json().get("detail") == "路径必须是绝对路径",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(outside), "source": ""}
        )
        check(
            "art-pin 越界目录 → 403",
            r.status == 403
            and r.json().get("detail") == "该路径不在扫描目录内，已拒绝",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(root / "不存在"), "source": ""}
        )
        check(
            "art-pin 不存在目录 → 404 文件夹不存在",
            r.status == 404 and r.json().get("detail") == "文件夹不存在",
            f"{r.status} {r.json()}",
        )
        r = client.request("GET", "/api/files/art-candidates")
        check(
            "art-candidates 缺 path → 422 缺少 path 参数",
            r.status == 422 and r.json().get("detail") == "缺少 path 参数",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(coll / '第 1 部' / 'A.strm'))}"
        )
        check(
            "art-candidates 传文件 → 404 文件夹不存在",
            r.status == 404 and r.json().get("detail") == "文件夹不存在",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(outside))}"
        )
        check("art-candidates 越界 → 403", r.status == 403, f"{r.status} {r.json()}")

        # ---------- Python 基准渲染尺寸 ----------
        py_cover = py_folderart.render_cover(ep1 / "A-poster.jpg", "合集", crop_band=False)
        py_backdrop = py_folderart.render_backdrop(
            ep1 / "A-poster.jpg", "合集", crop_band=False
        )
        py_cover_img = Image.open(__import__("io").BytesIO(py_cover))
        py_backdrop_img = Image.open(__import__("io").BytesIO(py_backdrop))
        py_cover_size = py_cover_img.size
        py_backdrop_size = py_backdrop_img.size
        check(
            "Python 基准：800×1200 源图封面 800×1200、背景 800×450",
            py_cover_size == (800, 1200) and py_backdrop_size == (800, 450),
            f"{py_cover_size} {py_backdrop_size}",
        )

        print("\n[2] folder-poster 补封面（只补只有子目录的层）")
        before_src = (ep1 / "A-poster.jpg").read_bytes()
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)]}
        )
        j = r.json()
        coll_res = str(coll.resolve())
        check(
            "首次补封面返回 200 且 ok/files=3",
            r.status == 200 and j.get("ok") is True and j.get("files") == 3,
            f"{r.status} {j}",
        )
        check(
            "created 只含 合集，kept/noSource/failed 为空",
            [os.path.normcase(x) for x in j.get("created", [])]
            == [os.path.normcase(coll_res)]
            and j.get("kept") == []
            and j.get("noSource") == []
            and j.get("failed") == []
            and j.get("pinned") == 0
            and j.get("notified") == 0,
            str(j),
        )
        check(
            "文案：已补 1 个文件夹的封面和背景图（3 个文件）…",
            j.get("message")
            == "已补 1 个文件夹的封面和背景图（3 个文件）；Emby / Jellyfin 里刷新元数据后生效",
            str(j.get("message")),
        )
        folder_jpg = coll / "folder.jpg"
        poster_jpg = coll / "poster.jpg"
        fanart_jpg = coll / "fanart.jpg"
        check(
            "写出 folder.jpg / poster.jpg / fanart.jpg 且都是真 JPEG",
            all(p.is_file() and is_jpeg(p) for p in (folder_jpg, poster_jpg, fanart_jpg)),
            f"{[p.name for p in coll.iterdir()]}",
        )
        check(
            "folder.jpg 与 poster.jpg 字节一致",
            folder_jpg.read_bytes() == poster_jpg.read_bytes(),
            "different",
        )
        check(
            "封面尺寸与 Python render_cover 一致（800×1200）",
            dims(folder_jpg) == py_cover_size,
            f"{dims(folder_jpg)} != {py_cover_size}",
        )
        check(
            "背景尺寸与 Python render_backdrop 一致（800×450）",
            dims(fanart_jpg) == py_backdrop_size,
            f"{dims(fanart_jpg)} != {py_backdrop_size}",
        )
        check(
            "封面与背景都不是源图原字节（确实压了名字条）",
            folder_jpg.read_bytes() != before_src
            and fanart_jpg.read_bytes() != before_src
            and (ep1 / "A-poster.jpg").read_bytes() == before_src,
            "source was modified or copied verbatim",
        )
        check(
            "直接放视频的层（第 1 部 / 第 2 部 / 剧集）没有 folder.jpg",
            not (ep1 / "folder.jpg").exists()
            and not (ep2 / "folder.jpg").exists()
            and not (series / "folder.jpg").exists(),
            "unexpected folder.jpg",
        )
        # 底部名字条：角落应比原图暗
        with Image.open(folder_jpg) as im:
            px = im.convert("RGB").getpixel((3, im.height - 3))
        check("封面底部角落被名字条压暗", px[0] < 150 and px[1] < 150, str(px))

        # 再次调用：已就绪跳过，不重写文件
        mtimes = {p.name: p.stat().st_mtime_ns for p in (folder_jpg, poster_jpg, fanart_jpg)}
        time.sleep(0.02)
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)]}
        )
        j = r.json()
        check(
            "第二次调用跳过：kept 含 合集、files=0",
            r.status == 200
            and j.get("ok") is True
            and j.get("created") == []
            and [os.path.normcase(x) for x in j.get("kept", [])]
            == [os.path.normcase(coll_res)]
            and j.get("files") == 0,
            str(j),
        )
        check(
            "跳过文案：1 个已就绪跳过…",
            j.get("message")
            == "1 个已就绪跳过；Emby / Jellyfin 里刷新元数据后生效",
            str(j.get("message")),
        )
        check(
            "已就绪文件没有被重写（mtime 不变）",
            all(p.stat().st_mtime_ns == mtimes[p.name] for p in (folder_jpg, poster_jpg, fanart_jpg)),
            str(mtimes),
        )

        # 旧版垃圾清理
        (coll / "合集.nfo").write_text(
            "<movie><title>合集</title><sorttitle>合集</sorttitle></movie>",
            encoding="utf-8",
        )
        (coll / "backdrop.jpg").write_bytes(fanart_jpg.read_bytes())
        (coll / "合集-poster.jpg").write_bytes(folder_jpg.read_bytes())
        # 用户自己放的、字节对不上的同名衍生图不能删
        make_image(coll / "合集-fanart.jpg", 300, 200, seed=11)
        user_file = coll / "合集-fanart.jpg"
        user_bytes = user_file.read_bytes()
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)]}
        )
        j = r.json()
        check(
            "旧版 NFO 与多余副本被清理，用户自己的图不动",
            r.status == 200
            and not (coll / "合集.nfo").exists()
            and not (coll / "backdrop.jpg").exists()
            and not (coll / "合集-poster.jpg").exists()
            and user_file.is_file()
            and user_file.read_bytes() == user_bytes,
            str(j),
        )
        check(
            "清理文案：清掉 1 个旧版 NFO，清掉 2 个多余的图片副本，1 个已就绪跳过…",
            j.get("message")
            == "清掉 1 个旧版 NFO，清掉 2 个多余的图片副本，1 个已就绪跳过；Emby / Jellyfin 里刷新元数据后生效",
            str(j.get("message")),
        )

        # force 重画（未指定封面 → 自动挑）
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)], "force": True}
        )
        j = r.json()
        check(
            "force=true 重画 3 个文件",
            r.status == 200
            and j.get("ok") is True
            and j.get("files") == 3
            and len(j.get("created", [])) == 1
            and j.get("pinned") == 0,
            str(j),
        )

        print("\n[3] art-pin 指定封面与 folder-poster 复用")
        src_b = ep2 / "B-poster.jpg"
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(coll), "source": str(src_b)},
        )
        j = r.json()
        check(
            "art-pin 指定 B-poster.jpg 成功",
            r.status == 200
            and j.get("ok") is True
            and os.path.normcase(j.get("pinned", "")) == os.path.normcase(str(src_b.resolve()))
            and j.get("files") == 3
            and j.get("notified") == 0,
            f"{r.status} {j}",
        )
        check(
            "art-pin 文案",
            j.get("message")
            == "已把「B-poster.jpg」设为这一层的封面和背景图（3 个文件），配了 Emby / Jellyfin 的话，那边刷新元数据后生效",
            str(j.get("message")),
        )
        check(
            "指定后封面按 B（600×900）、背景裁 600×338",
            dims(folder_jpg) == (600, 900) and dims(fanart_jpg) == (600, 338),
            f"{dims(folder_jpg)} {dims(fanart_jpg)}",
        )
        conn = sqlite3.connect(str(db_path))
        rows = conn.execute("SELECT folder, source FROM folder_art").fetchall()
        conn.close()
        check(
            "folder_art 表落了规范路径（normcase）",
            len(rows) == 1
            and rows[0][0] == norm_key(coll)
            and os.path.normcase(rows[0][1]) == os.path.normcase(str(src_b.resolve())),
            str(rows),
        )
        # folder-poster force 应优先用指定图
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)], "force": True}
        )
        j = r.json()
        check(
            "folder-poster force 复用指定图（pinned=1，文案含「你指定的图」）",
            r.status == 200
            and j.get("pinned") == 1
            and j.get("files") == 3
            and "其中 1 个用的是你指定的图" in j.get("message", ""),
            str(j),
        )
        check(
            "仍按 B 尺寸出图（600×900）",
            dims(folder_jpg) == (600, 900),
            str(dims(folder_jpg)),
        )
        # 指定图被删 → 退回自动挑（A-poster 800×1200），记录保留但不用
        src_b.unlink()
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(coll)], "force": True}
        )
        j = r.json()
        check(
            "指定图不存在时退回自动挑（pinned=0，按 A 出图 800×1200）",
            r.status == 200
            and j.get("pinned") == 0
            and "你指定的图" not in j.get("message", "")
            and dims(folder_jpg) == (800, 1200),
            f"{j} {dims(folder_jpg)}",
        )
        # 重新放回 B 给后续留个完整夹具
        make_image(src_b, 600, 900, seed=2)
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(coll), "source": ""}
        )
        j = r.json()
        check(
            "art-pin 取消指定：cleared=true、重画并清掉记录",
            r.status == 200
            and j.get("cleared") is True
            and j.get("pinned") == ""
            and j.get("files") == 3
            and j.get("message")
            == "已恢复自动挑选，并按自动挑的那张重画了这一层（3 个文件），配了 Emby / Jellyfin 的话，那边刷新元数据后生效",
            str(j),
        )
        conn = sqlite3.connect(str(db_path))
        n = conn.execute("SELECT COUNT(*) FROM folder_art").fetchone()[0]
        conn.close()
        check("取消指定后 folder_art 记录已删除", n == 0, str(n))

        print("\n[4] 多层链：往上补到扫描根下一层")
        r = client.request(
            "POST",
            "/api/files/folder-poster",
            {"paths": [str(epx / "X.strm")]},
        )
        j = r.json()
        created = [os.path.normcase(x) for x in j.get("created", [])]
        expect_created = sorted(
            [os.path.normcase(str(chain.resolve())), os.path.normcase(str(season.resolve()))]
        )
        check(
            "选最底层文件：补 合集链 与 第一季，共 6 个文件",
            r.status == 200
            and j.get("ok") is True
            and sorted(created) == sorted(expect_created)
            and j.get("files") == 6
            and j.get("failed") == []
            and j.get("noSource") == [],
            str(j),
        )
        check(
            "文案：已补 2 个文件夹的封面和背景图（6 个文件）…",
            j.get("message")
            == "已补 2 个文件夹的封面和背景图（6 个文件）；Emby / Jellyfin 里刷新元数据后生效",
            str(j.get("message")),
        )
        check(
            "合集链 / 第一季 都有封面与背景，尺寸 600×900 / 600×338",
            all(
                (d / "folder.jpg").is_file()
                and (d / "poster.jpg").is_file()
                and (d / "fanart.jpg").is_file()
                for d in (chain, season)
            )
            and dims(chain / "folder.jpg") == (600, 900)
            and dims(season / "fanart.jpg") == (600, 338),
            str([p.name for p in chain.iterdir()]),
        )
        check(
            "最底层 第1部 不补 folder.jpg",
            not (epx / "folder.jpg").exists(),
            "unexpected folder.jpg in leaf",
        )

        print("\n[5] 无源图 / 空目标 / 越界计数")
        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(nosrc)]}
        )
        j = r.json()
        check(
            "没有可用海报 → ok=false、noSource 含 无图合集、不落文件",
            r.status == 200
            and j.get("ok") is False
            and j.get("created") == []
            and [os.path.normcase(x) for x in j.get("noSource", [])]
            == [os.path.normcase(str(nosrc.resolve()))]
            and j.get("files") == 0
            and not (nosrc / "folder.jpg").exists(),
            str(j),
        )
        check(
            "无源图文案：1 个没找到可用海报（先刮削再补）…",
            j.get("message")
            == "1 个没找到可用海报（先刮削再补）；Emby / Jellyfin 里刷新元数据后生效",
            str(j.get("message")),
        )

        r = client.request(
            "POST", "/api/files/folder-poster", {"dirs": [str(series)]}
        )
        j = r.json()
        check(
            "只选直接放视频的层 → 空目标提示",
            r.status == 200
            and j.get("ok") is True
            and j.get("message")
            == "选中的范围里没有需要文件夹封面的层（直接放视频的那层用视频名海报，不补）"
            and j.get("files") == 0
            and set(j.keys()) == {"ok", "created", "kept", "noSource", "files", "message"},
            str(j),
        )

        r = client.request(
            "POST",
            "/api/files/folder-poster",
            {"dirs": [str(outside), str(chain)]},
        )
        j = r.json()
        check(
            "越界目录计入 rejected（2 个已就绪跳过，1 个路径不在媒体库里…）",
            r.status == 200
            and len(j.get("kept", [])) == 2
            and j.get("message")
            == "2 个已就绪跳过，1 个路径不在媒体库里；Emby / Jellyfin 里刷新元数据后生效",
            str(j),
        )

        print("\n[6] art-candidates 候选列表")
        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(c3))}"
        )
        j = r.json()
        check(
            "art-candidates 返回 200 + ok + dir",
            r.status == 200
            and j.get("ok") is True
            and os.path.normcase(j.get("dir", "")) == os.path.normcase(str(c3.resolve())),
            str(j)[:300],
        )
        items = j.get("items", [])
        names = [it.get("name") for it in items]
        check(
            "候选排序：正片海报按深度，再子目录 folder.jpg；衍生物/背景图被排除",
            names == ["A-poster.jpg", "深处-poster.jpg", "folder.jpg"],
            str(names),
        )
        if len(items) == 3:
            first = items[0]
            check(
                "首项字段：path/name/folder/rel/depth/kind/size",
                os.path.normcase(first.get("path", ""))
                == os.path.normcase(str((c3_ep1 / "A-poster.jpg").resolve()))
                and first.get("name") == "A-poster.jpg"
                and os.path.normcase(first.get("folder", ""))
                == os.path.normcase(str(c3_ep1.resolve()))
                and first.get("rel") == f"第1部{os.sep}A-poster.jpg"
                and first.get("depth") == 1
                and first.get("kind") == "poster"
                and first.get("size") == (c3_ep1 / "A-poster.jpg").stat().st_size,
                str(first),
            )
            second = items[1]
            check(
                "深层候选 depth=2、rel 含两层目录",
                second.get("depth") == 2
                and second.get("rel") == os.path.join("第2部", "sub", "深处-poster.jpg")
                and second.get("kind") == "poster",
                str(second),
            )
            third = items[2]
            check(
                "子目录 folder.jpg 归为 kind=folder、depth=1",
                third.get("kind") == "folder"
                and third.get("depth") == 1
                and third.get("rel") == f"第1部{os.sep}folder.jpg",
                str(third),
            )
        check(
            "未指定时 pinned=''，current 按自动挑选规则标出 A-poster.jpg",
            j.get("pinned") == ""
            and os.path.normcase(j.get("current", ""))
            == os.path.normcase(str((c3_ep1 / "A-poster.jpg").resolve()))
            and j.get("message") == "",
            f"{j.get('pinned')!r} {j.get('current')!r} {j.get('message')!r}",
        )

        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(empty))}"
        )
        j = r.json()
        check(
            "没有候选：items=[]、current=''、给出提示文案",
            r.status == 200
            and j.get("items") == []
            and j.get("current") == ""
            and j.get("pinned") == ""
            and j.get("message") == "这个文件夹里还没刮出可用的海报",
            str(j),
        )

        print("\n[7] art-pin 指定 / 换指定 / 裁剪旧名字条 / 拒绝")
        deep_src = c3_deep / "深处-poster.jpg"
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(deep_src)},
        )
        j = r.json()
        pinned_str = j.get("pinned", "")
        check(
            "指定深层海报成功（files=3）",
            r.status == 200
            and j.get("ok") is True
            and j.get("files") == 3
            and os.path.normcase(pinned_str) == os.path.normcase(str(deep_src.resolve())),
            f"{r.status} {j}",
        )
        check(
            "指定后封面 600×900、背景 600×338",
            dims(c3 / "folder.jpg") == (600, 900)
            and dims(c3 / "fanart.jpg") == (600, 338),
            f"{dims(c3 / 'folder.jpg')} {dims(c3 / 'fanart.jpg')}",
        )
        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(c3))}"
        )
        j = r.json()
        check(
            "指定后 candidates 返回 pinned 且 current=指定值（不按字节反查）",
            os.path.normcase(j.get("pinned", "")) == os.path.normcase(pinned_str)
            and os.path.normcase(j.get("current", "")) == os.path.normcase(pinned_str),
            f"pinned={j.get('pinned')!r} current={j.get('current')!r}",
        )

        # 换成 A-poster.jpg
        a_src = c3_ep1 / "A-poster.jpg"
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(c3), "source": str(a_src)}
        )
        j = r.json()
        check(
            "换指定 A-poster.jpg：封面 800×1200",
            r.status == 200
            and j.get("files") == 3
            and dims(c3 / "folder.jpg") == (800, 1200)
            and "A-poster.jpg" in j.get("message", ""),
            str(j),
        )

        # 源图就是本层旧封面 folder.jpg：先裁旧名字条再压新名字
        own_before = (c3 / "folder.jpg").read_bytes()
        py_trim = py_folderart.encode_jpeg(c3 / "folder.jpg", crop_band=True, as_backdrop=False)
        py_trim_size = Image.open(__import__("io").BytesIO(py_trim)).size
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(c3 / "folder.jpg")},
        )
        j = r.json()
        check(
            "指定本层旧封面为源：先裁旧名字条再压字（800×1008，与 Python 对照）",
            r.status == 200
            and j.get("files") == 3
            and dims(c3 / "folder.jpg") == (800, 1008) == py_trim_size
            and (c3 / "folder.jpg").read_bytes() != own_before,
            f"{j} {dims(c3 / 'folder.jpg')} py={py_trim_size}",
        )
        check(
            "此时背景仍为 16:9（800×450）",
            dims(c3 / "fanart.jpg") == (800, 450),
            str(dims(c3 / "fanart.jpg")),
        )
        pinned_now = j.get("pinned", "")
        cover_before_bad = (c3 / "folder.jpg").read_bytes()

        # 坏图：一个字节都不写，旧封面保持，记录不变
        bad = c3 / "坏图.jpg"
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(c3), "source": str(bad)}
        )
        check(
            "坏图 → 400 这张图读不了（文件损坏或格式不支持），换一张试试",
            r.status == 400
            and r.json().get("detail") == "这张图读不了（文件损坏或格式不支持），换一张试试",
            f"{r.status} {r.json()}",
        )
        check(
            "坏图不覆盖旧封面",
            (c3 / "folder.jpg").read_bytes() == cover_before_bad,
            "cover changed",
        )
        r = client.request(
            "GET", f"/api/files/art-candidates?path={q(str(c3))}"
        )
        j = r.json()
        check(
            "坏图失败后指定记录未被改动",
            os.path.normcase(j.get("pinned", "")) == os.path.normcase(pinned_now),
            f"pinned={j.get('pinned')!r} expect {pinned_now!r}",
        )

        # 非图片后缀 / 文件夹外 / 媒体库外
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(c3 / "E.strm")},
        )
        check(
            "非图片后缀 → 400 这不是一张可用的图片",
            r.status == 400
            and r.json().get("detail") == "这不是一张可用的图片",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(ep1 / "A-poster.jpg")},
        )
        check(
            "选别的文件夹里的图 → 403 只能选这个文件夹里的图片",
            r.status == 403
            and r.json().get("detail") == "只能选这个文件夹里的图片",
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(outside / "secret.jpg")},
        )
        check(
            "选媒体库外的图 → 403 不在扫描目录内",
            r.status == 403
            and "不在扫描目录内" in r.json().get("detail", ""),
            f"{r.status} {r.json()}",
        )
        r = client.request(
            "POST",
            "/api/files/art-pin",
            {"dir": str(c3), "source": str(c3 / "missing-poster.jpg")},
        )
        check(
            "选不存在的图 → 400 这不是一张可用的图片",
            r.status == 400
            and r.json().get("detail") == "这不是一张可用的图片",
            f"{r.status} {r.json()}",
        )

        # 取消指定：按自动规则重画（A-poster.jpg，800×1200 源）
        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(c3), "source": ""}
        )
        j = r.json()
        check(
            "取消指定 → 按自动挑的 A-poster 重画（800×1200）并清理记录",
            r.status == 200
            and j.get("cleared") is True
            and j.get("pinned") == ""
            and j.get("files") == 3
            and dims(c3 / "folder.jpg") == (800, 1200)
            and j.get("message")
            == "已恢复自动挑选，并按自动挑的那张重画了这一层（3 个文件），配了 Emby / Jellyfin 的话，那边刷新元数据后生效",
            f"{j} {dims(c3 / 'folder.jpg')}",
        )
        conn = sqlite3.connect(str(db_path))
        rows = conn.execute("SELECT COUNT(*) FROM folder_art").fetchone()[0]
        conn.close()
        check("取消后库里没有残留指定记录", rows == 0, str(rows))

        r = client.request(
            "POST", "/api/files/art-pin", {"dir": str(empty), "source": ""}
        )
        j = r.json()
        check(
            "取消指定但这一层没有可用海报 → 专用提示、files=0",
            r.status == 200
            and j.get("cleared") is True
            and j.get("pinned") == ""
            and j.get("files") == 0
            and j.get("notified") == 0
            and j.get("message")
            == "已恢复自动挑选；这一层暂时找不到可用海报，下次点「开始文件夹海报修复」时会重新挑",
            str(j),
        )
        check(
            "无源图的层不会凭空落文件夹封面",
            not (empty / "folder.jpg").exists(),
            "unexpected folder.jpg",
        )

        # 候选缩略图（走 art-image）
        r = client.request(
            "GET", f"/api/files/art-image?path={q(str(a_src))}&w=192"
        )
        drawn = Image.open(__import__("io").BytesIO(r.body))
        check(
            "候选图 art-image@192 可预览（192×288）",
            r.status == 200
            and r.header("Content-Type").startswith("image/jpeg")
            and r.body[:2] == b"\xff\xd8"
            and drawn.size == (192, 288),
            f"{r.status} {r.header('Content-Type')} {drawn.size}",
        )

        print("\n[8] safe_stem 对照 Python")
        # safe_stem 细节由 Rust 单测逐项覆盖；这里核对 Python 基准夹具与目录名规则一致
        check(
            "Python safe_stem 基准（合集: 第 1 部? → 合集_ 第 1 部_）",
            py_folderart.safe_stem("合集: 第 1 部?") == "合集_ 第 1 部_",
            repr(py_folderart.safe_stem("合集: 第 1 部?")),
        )

        print("\n[9] 汇总")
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
