#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段四：Python 与 Rust 双跑比对。

同一套夹具分别起一份 Python 版（scraper.main）与一份 Rust 版（strm-scraper-rs），
走同一串 HTTP 请求（只读接口 + 一次单条立即刮削），把两边响应按易变字段归一化
后逐项对比：

- 只读接口：/api/health、/api/status、/api/config、/api/settings、/api/files
  （根目录与子目录）、/api/items、/api/items/groups、/api/items/tree、/api/links、
  /api/links/list、/api/automation、/api/servers，以及 400/403/404/422 错误响应；
- 归一化：两边各自的工作目录替换为 <CASE>，易变时间字段替换为 <VOLATILE>，
  版本号单独比较（两边版本号允许不同，但必须都非空）；
- 刮削比对：同一文件各触发一次单条立即刮削，等待完成后对比任务记录字段、
  产物文件名/尺寸与 NFO 文本（忽略 dateadded）。

用法：
    python tools/check_rust_dualrun.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow、PyYAML、fastapi/uvicorn（项目 venv 里都有）与 gcc。
"""
from __future__ import annotations

import difflib
import json
import os
import re
import shutil
import socket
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
    import yaml
    from PIL import Image
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少依赖（Pillow / PyYAML）：{exc}")

from check_rust_phase2 import (  # noqa: E402
    binary_path,
    build_fakes,
    free_port,
    make_jpeg,
)
from scraper.state import StateStore as PyStateStore  # noqa: E402

PASSES = 0
FAILS: list[str] = []

# 两边都会变的字段：时间戳、运行时长、版本号等
VOLATILE_KEYS = {
    "timestamp", "now", "uptime", "elapsed",
    "started_at", "finished_at", "paused_at", "paused_total",
    "updated", "added", "last_run", "next_run", "created_at", "updated_at",
    "expires_at", "verified_at", "checked_at", "time", "generated_at",
    "last_id", "log_id",
    # 目录 mtime 取决于各自工作目录的创建/写入时刻；端口两边必然不同
    "mtime", "port",
}


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def wait_for(pred, timeout: float = 30.0, step: float = 0.1) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if pred():
                return True
        except Exception:  # noqa: BLE001
            pass
        time.sleep(step)
    try:
        return bool(pred())
    except Exception:  # noqa: BLE001
        return False


class Response:
    def __init__(self, status: int, body: bytes):
        self.status = status
        self.body = body

    def json(self):
        return json.loads(self.body.decode("utf-8"))

    @property
    def text(self) -> str:
        return self.body.decode("utf-8", errors="replace")


def request(base: str, method: str, path: str, body=None, timeout: float = 60) -> Response:
    data = None
    headers = {"Accept": "*/*"}
    if body is not None:
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return Response(resp.status, resp.read())
    except urllib.error.HTTPError as exc:
        return Response(exc.code, exc.read())


# ----------------------------------------------------------------------
# 夹具


def build_fixture(case: Path, jpeg_bytes: bytes) -> dict:
    """在一个工作目录里建出确定性的媒体库 + 状态库。"""
    root = case / "media"
    (root / "电影一").mkdir(parents=True)
    (root / "电影二").mkdir(parents=True)
    (root / "电影三").mkdir(parents=True)
    (root / "子目录" / "深").mkdir(parents=True)
    (root / "@eaDir").mkdir(parents=True)

    files = {
        root / "电影一" / "电影一.strm": "http://127.0.0.1:9/one.mp4\n",
        root / "电影二" / "电影二.strm": "http://127.0.0.1:9/two.mp4\n",
        root / "电影三" / "电影三.strm": "http://127.0.0.1:9/three.mp4\n",
        root / "子目录" / "深" / "深处.strm": "http://127.0.0.1:9/deep.mp4\n",
        root / "@eaDir" / "skip.strm": "http://127.0.0.1:9/skip.mp4\n",
    }
    fixed_mtime = 1_700_000_000.0
    for path, text in files.items():
        path.write_text(text, encoding="utf-8")
        os.utime(path, (fixed_mtime, fixed_mtime))

    # 电影一：产物齐全（海报/背景/NFO）
    one_dir = root / "电影一"
    (one_dir / "电影一-poster.jpg").write_bytes(jpeg_bytes)
    (one_dir / "电影一-fanart.jpg").write_bytes(jpeg_bytes)
    (one_dir / "电影一.nfo").write_text(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"
        "<movie><title>电影一</title><plot>已刮削</plot></movie>\n",
        encoding="utf-8",
    )

    # 目录 mtime 也固定：/api/files 默认按 added（目录即 mtime）排序，两边必须同序
    for folder in sorted((p for p in root.rglob("*") if p.is_dir()), reverse=True):
        os.utime(folder, (fixed_mtime, fixed_mtime))
    os.utime(root, (fixed_mtime, fixed_mtime))

    db_path = case / "state.db"
    store = PyStateStore(db_path)

    def sig(p: Path) -> tuple[str, int, float]:
        info = p.stat()
        return str(p), info.st_size, round(info.st_mtime, 3)

    store.ensure([sig(p) for p in files.keys()])

    one = root / "电影一" / "电影一.strm"
    p, size, mtime = sig(one)
    store.mark_ok(p, title="电影一", duration=120.5, size=size, mtime=mtime)
    three = root / "电影三" / "电影三.strm"
    store.mark_failed(str(three), "这个 strm 没有地址，不再自动重试")
    deep = root / "子目录" / "深" / "深处.strm"
    store.mark_skipped(str(deep), "产物齐全，跳过")
    store.set_meta("first_run_done", "1")
    # 直链台账一条（电影一）
    store.link_upsert(str(one), "http://127.0.0.1:9/one.mp4", "127.0.0.1:9", "sig-one", 3600.0)
    store.close()
    return {"root": root, "db": db_path, "files": files, "one": one}


def write_config(case: Path, root: Path, port: int) -> Path:
    cfg = {
        "scan": {
            "roots": [str(root)],
            "extensions": [".strm"],
            "recursive": True,
            "mode": "manual",
            "autostart": False,
            "concurrency": 2,
            "timeout": 10,
            "probe_timeout": 5,
        },
        "scrape": {
            "frames": 2,
            "frame_positions": [0.15, 0.75],
            "write_nfo": True,
            "write_poster": True,
            "write_fanart": True,
            "overwrite": "missing",
            "jpeg_quality": 90,
            "poster": {"width": 1000, "height": 1500, "mode": "crop"},
            "fanart": {"width": 1920, "height": 1080},
            "thumb": {"enabled": True, "width": 1000, "height": 562},
        },
        "storage": {"state_db": str(case / "state.db")},
        "web": {
            "enabled": True,
            "host": "127.0.0.1",
            "port": port,
            "auth": {"enabled": False, "session_hours": 168, "file": str(case / "auth.json")},
        },
        "log": {"dir": str(case / "logs"), "level": "DEBUG", "console": False},
    }
    path = case / "config.yaml"
    path.write_text(yaml.safe_dump(cfg, allow_unicode=True, sort_keys=False), encoding="utf-8")
    return path


def start_server(side: str, binary: Path, cfg_path: Path, case: Path, port: int, env: dict):
    out = (case / "server.out").open("wb")
    run_env = dict(env)
    if side == "py":
        cmd = [sys.executable, "-m", "scraper.main", "-c", str(cfg_path)]
        run_env["PYTHONPATH"] = str(ROOT) + os.pathsep + run_env.get("PYTHONPATH", "")
    else:
        cmd = [str(binary), "-c", str(cfg_path)]
    # 工作目录放到各自 case 下：Python 版启动时会跑 `ffmpeg -version`，测试桩把
    # 最后一个参数当输出文件，cwd 在仓库根会把伪产物写成根目录的「-version」
    proc = subprocess.Popen(
        cmd, cwd=str(case), stdout=out, stderr=subprocess.STDOUT, env=run_env,
    )
    base = f"http://127.0.0.1:{port}"

    def ok() -> bool:
        if proc.poll() is not None:
            return False
        try:
            r = request(base, "GET", "/api/health", timeout=2)
            return r.status == 200
        except Exception:  # noqa: BLE001
            return False

    if not wait_for(ok, 40):
        out.flush()
        text = (case / "server.out").read_text(encoding="utf-8", errors="replace")[-2500:]
        raise RuntimeError(f"{side} 服务未启动：\n{text}")
    return proc, base, out


def stop_server(proc: subprocess.Popen | None, handle) -> None:
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    try:
        handle.close()
    except Exception:  # noqa: BLE001
        pass


# ----------------------------------------------------------------------
# 归一化与比对


def normalize(value, case: Path, port: int, volatile: set[str]):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in volatile:
                out[key] = "<VOLATILE>"
            elif key == "artifacts" and isinstance(item, dict):
                # 产物槽位要一致，但字节大小取决于各自编码器（Pillow / image），只留键
                out[key] = {slot: "<BYTES>" for slot in item}
            else:
                out[key] = normalize(item, case, port, volatile)
        return out
    if isinstance(value, list):
        return [normalize(item, case, port, volatile) for item in value]
    if isinstance(value, str):
        text = value
        for variant in {str(case), case.as_posix(), str(case).replace("\\", "/")}:
            if variant:
                text = text.replace(variant, "<CASE>")
        text = text.replace(f"127.0.0.1:{port}", "127.0.0.1:<PORT>")
        return text
    return value


def diff_text(a, b) -> str:
    left = json.dumps(a, ensure_ascii=False, indent=1, sort_keys=True).splitlines()
    right = json.dumps(b, ensure_ascii=False, indent=1, sort_keys=True).splitlines()
    diff = list(difflib.unified_diff(left, right, "python", "rust", n=1))
    return "\n".join(diff[:40])


def routes(root: Path, case: Path) -> list[tuple[str, str, str, object]]:
    q = urllib.parse.quote
    outside = case.parent / "outside"
    return [
        ("health", "GET", "/api/health", None),
        ("status", "GET", "/api/status", None),
        ("config", "GET", "/api/config", None),
        ("settings", "GET", "/api/settings", None),
        ("files 根目录", "GET", "/api/files", None),
        ("files 子目录", "GET", "/api/files?path=" + q(str(root / "电影一")), None),
        ("files 相对路径 400", "GET", "/api/files?path=relative/dir", None),
        ("files 越界 403", "GET", "/api/files?path=" + q(str(outside)), None),
        ("files 不存在 404", "GET", "/api/files?path=" + q(str(root / "no-dir")), None),
        ("items 列表", "GET", "/api/items?size=50", None),
        ("items 过滤失败", "GET", "/api/items?status=failed", None),
        ("items 关键字", "GET", "/api/items?q=" + q("电影"), None),
        ("items/groups", "GET", "/api/items/groups", None),
        ("items/tree", "GET", "/api/items/tree", None),
        ("items/tree 未知 root", "GET", "/api/items/tree?root=/nope", None),
        ("links", "GET", "/api/links", None),
        ("links/list", "GET", "/api/links/list", None),
        ("links/list 过滤", "GET", "/api/links/list?state=fresh", None),
        ("links/list 参数 422", "GET", "/api/links/list?limit=0", None),
        ("automation", "GET", "/api/automation", None),
        ("servers", "GET", "/api/servers", None),
    ]


def compare_artifacts(py_case: Path, rs_case: Path, rel: str) -> list[str]:
    """对比两边同名产物：存在性、JPEG 尺寸、NFO 文本（忽略 dateadded）。"""
    problems: list[str] = []
    py_dir = py_case / "media" / rel
    rs_dir = rs_case / "media" / rel
    py_names = sorted(p.name for p in py_dir.iterdir() if p.is_file() and p.suffix != ".strm")
    rs_names = sorted(p.name for p in rs_dir.iterdir() if p.is_file() and p.suffix != ".strm")
    if py_names != rs_names:
        problems.append(f"产物文件列表不同：{py_names} vs {rs_names}")
        return problems
    for name in py_names:
        p1, p2 = py_dir / name, rs_dir / name
        if name.lower().endswith((".jpg", ".jpeg", ".png", ".webp")):
            with Image.open(p1) as im1, Image.open(p2) as im2:
                if im1.size != im2.size or im1.format != im2.format:
                    problems.append(f"{name} 尺寸/格式不同：{im1.size}/{im1.format} vs {im2.size}/{im2.format}")
        elif name.lower().endswith(".nfo"):
            t1 = re.sub(r"<dateadded>.*?</dateadded>", "<dateadded/>", p1.read_text(encoding="utf-8"))
            t2 = re.sub(r"<dateadded>.*?</dateadded>", "<dateadded/>", p2.read_text(encoding="utf-8"))
            if t1 != t2:
                problems.append(f"{name} 文本不同：\n{'-'*30}\n{t1}\n{'+'*30}\n{t2}")
    return problems


def main() -> int:
    import urllib.parse  # noqa: F401  （routes 里引用）

    binary = binary_path()
    if not binary.is_file():
        raise SystemExit(f"找不到二进制：{binary}（先 cd rust && cargo build）")

    work = Path(tempfile.mkdtemp(prefix="strm-scraper-dual-"))
    procs: list[tuple[subprocess.Popen | None, object]] = []
    try:
        jpeg_path = work / "sample.jpg"
        jpeg_bytes = make_jpeg(jpeg_path)
        fakes_dir = work / "bin"
        probe_exe, ffmpeg_exe = build_fakes(fakes_dir, jpeg_bytes)
        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)

        sides: dict[str, dict] = {}
        for side in ("py", "rs"):
            case = work / side
            case.mkdir()
            fx = build_fixture(case, jpeg_bytes)
            port = free_port()
            cfg_path = write_config(case, fx["root"], port)
            proc, base, handle = start_server(side, binary, cfg_path, case, port, env)
            procs.append((proc, handle))
            sides[side] = {"case": case, "fx": fx, "port": port, "base": base, "proc": proc}

        py, rs = sides["py"], sides["rs"]

        print("\n[1] 只读接口逐项对比（归一化工作目录 / 易变时间 / 版本号）")
        routes_py = routes(py["fx"]["root"], py["case"])
        routes_rs = routes(rs["fx"]["root"], rs["case"])
        for (name, method, path_py, body), (_, _, path_rs, _) in zip(routes_py, routes_rs):
            r_py = request(py["base"], method, path_py, body)
            r_rs = request(rs["base"], method, path_rs, body)
            if r_py.status != r_rs.status:
                check(f"{name}：状态码一致", False, f"python={r_py.status} rust={r_rs.status}")
                continue
            check(f"{name}：状态码 {r_py.status}", True)
            if r_py.status == 422:
                # 已知差异：FastAPI 的查询参数校验返回结构化 detail 数组，
                # Rust 版返回中文文案字符串（前端 toast 对字符串更友好）；只核对都有 detail
                d_py = r_py.json().get("detail")
                d_rs = r_rs.json().get("detail")
                check(f"{name}：422 均带 detail（Python 数组 / Rust 中文文案，已知差异）",
                      bool(d_py) and bool(d_rs), f"{d_py!r} vs {d_rs!r}")
                continue

            def normalized(resp: Response, side: dict) -> dict:
                data = resp.json()
                # version 单独比（Python/Rust 版本号允许不同）
                version = data.get("version") if isinstance(data, dict) else None
                norm = normalize(data, side["case"], side["port"], VOLATILE_KEYS | {"version"})
                return {"__version_nonempty__": bool(version) if version is not None else None, **norm}

            n_py = normalized(r_py, py)
            n_rs = normalized(r_rs, rs)
            if n_py == n_rs:
                check(f"{name}：响应体一致", True)
            else:
                check(f"{name}：响应体一致", False, "\n" + diff_text(n_py, n_rs))

        # items 列表里的 path/title 顺序也要一致
        it_py = request(py["base"], "GET", "/api/items?size=50").json()
        it_rs = request(rs["base"], "GET", "/api/items?size=50").json()
        paths_py = [normalize(i.get("path"), py["case"], py["port"], set()) for i in (it_py.get("items") or [])]
        paths_rs = [normalize(i.get("path"), rs["case"], rs["port"], set()) for i in (it_rs.get("items") or [])]
        check("items 列表：条数与顺序一致", paths_py == paths_rs and len(paths_py) == 5,
              f"{paths_py} vs {paths_rs}")

        print("\n[2] 单条立即刮削：同一条目两边各跑一次，对比记录与产物")
        target_py = str(py["fx"]["root"] / "电影二" / "电影二.strm")
        target_rs = str(rs["fx"]["root"] / "电影二" / "电影二.strm")
        r1 = request(py["base"], "POST", "/api/files/scrape", {"paths": [target_py], "now": True})
        r2 = request(rs["base"], "POST", "/api/files/scrape", {"paths": [target_rs], "now": True})
        check("两边 files/scrape 状态码 200", r1.status == 200 and r2.status == 200,
              f"{r1.status} {r2.status} {r1.text[:120]} {r2.text[:120]}")
        if r1.status == 200 and r2.status == 200:
            check("files/scrape 关键字段一致（ok/started/single）",
                  all(r1.json().get(k) == r2.json().get(k) for k in ("ok", "started", "single")),
                  f"{r1.json()} vs {r2.json()}")

        def scraped(side: dict) -> bool:
            data = request(side["base"], "GET", "/api/items?size=50").json()
            for item in data.get("items") or []:
                if "电影二" in str(item.get("path", "")):
                    return item.get("status") == "ok"
            return False

        ok_py = wait_for(lambda: scraped(py), 40)
        ok_rs = wait_for(lambda: scraped(rs), 40)
        check("两边单条刮削都到 ok", ok_py and ok_rs, f"py={ok_py} rs={ok_rs}")

        item_py = next((i for i in request(py["base"], "GET", "/api/items?size=50").json().get("items") or []
                        if "电影二" in str(i.get("path", ""))), {})
        item_rs = next((i for i in request(rs["base"], "GET", "/api/items?size=50").json().get("items") or []
                        if "电影二" in str(i.get("path", ""))), {})
        n_item_py = normalize(item_py, py["case"], py["port"], VOLATILE_KEYS)
        n_item_rs = normalize(item_rs, rs["case"], rs["port"], VOLATILE_KEYS)
        check("刮削后任务记录字段一致", n_item_py == n_item_rs, "\n" + diff_text(n_item_py, n_item_rs))
        check("刮削后记录：status=ok 且 attempts 为 1",
              item_py.get("status") == "ok" and item_py.get("attempts") == 1
              and item_rs.get("status") == "ok" and item_rs.get("attempts") == 1,
              f"py={item_py.get('status')}/{item_py.get('attempts')} rs={item_rs.get('status')}/{item_rs.get('attempts')}")

        problems = compare_artifacts(py["case"], rs["case"], "电影二")
        check("两边产物列表、图片尺寸、NFO 文本一致", not problems, "\n".join(problems))

        # 刮完再比一次文件列表与分组（记录状态已变化）
        r_py = request(py["base"], "GET", "/api/files?path=" + urllib.parse.quote(str(py["fx"]["root"] / "电影二")))
        r_rs = request(rs["base"], "GET", "/api/files?path=" + urllib.parse.quote(str(rs["fx"]["root"] / "电影二")))
        n_py = normalize(r_py.json(), py["case"], py["port"], VOLATILE_KEYS)
        n_rs = normalize(r_rs.json(), rs["case"], rs["port"], VOLATILE_KEYS)
        check("刮削后 files 列表一致", r_py.status == r_rs.status == 200 and n_py == n_rs,
              "\n" + diff_text(n_py, n_rs))

        g_py = request(py["base"], "GET", "/api/items/groups")
        g_rs = request(rs["base"], "GET", "/api/items/groups")
        n_py = normalize(g_py.json(), py["case"], py["port"], VOLATILE_KEYS)
        n_rs = normalize(g_rs.json(), rs["case"], rs["port"], VOLATILE_KEYS)
        check("刮削后 items/groups 一致", n_py == n_rs, "\n" + diff_text(n_py, n_rs))

    except Exception:  # noqa: BLE001
        import traceback

        traceback.print_exc()
        FAILS.append("脚本异常")
    finally:
        for proc, handle in procs:
            stop_server(proc, handle)
        shutil.rmtree(work, ignore_errors=True)

    print()
    if FAILS:
        print(f"失败 {len(FAILS)} 项，通过 {PASSES} 项：")
        for item in FAILS:
            print("  -", item[:2000])
        return 1
    print(f"全部通过：{PASSES} 项检查")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
