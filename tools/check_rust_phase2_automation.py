#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""阶段二（自动化任务 + 实时监听 scheduler / watcher）端到端验收。

起真实 Rust 进程，带上 MinGW 编的伪 ffprobe / ffmpeg（ffmpeg 遇到 slow 地址
睡 3 秒，用来看「上一轮还在跑」），核对：

- 空状态：/api/automation 结构、/api/status 的 schedule 字段、watch 可用；
- /api/automation/browse：列目录排序、隐藏 / 跳过目录、parent / inRoot、
  越界 403、相对路径 400、目录不存在 404；
- 保存 / 修改 / 启停 / 删除任务：参数校验文案、默认名取目录名、下次时间重算、
  已停用不排时间、落库 meta 可查；
- 立即执行：范围内只动范围内文件、范围外不登记、next_run 顺延、结果写回
  「完成：成功 x，失败 y」、空范围提示没有 strm；
- 慢任务运行中再次触发：跳过并顺延、last_result 写明上一轮还在跑；
- 实时监听：任务卡状态从检测中变成生效、探针文件不残留；新 strm 落地攒够
  静默时间一次性入队（两个文件一批、非媒体扩展名与目录事件被忽略）；已删除
  任务后不再触发；删任务后不再产生记录；
- 启动后首轮：/api/automation/autostart 写回 config.yaml，重启后保留任务与
  时间、日志里按配置自动开始首轮刮削；
- 老配置里仅有全局 interval_minutes 时升级成一条「全部媒体库」任务。

用法：
    python tools/check_rust_phase2_automation.py
前置：cargo build 已生成 rust/target/debug/strm-scraper-rs[.exe]；本机有
Pillow 与 gcc（默认找 PATH 或 ~/.workbuddy/toolchains/mingw64）。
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
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))

try:
    from PIL import Image  # noqa: F401
except Exception as exc:  # noqa: BLE001
    raise SystemExit(f"缺少 Pillow，请先 pip install pillow：{exc}")

from check_rust_phase2 import (  # noqa: E402
    binary_path,
    build_fakes,
    free_port,
    make_jpeg,
)

PASSES = 0
FAILS: list[str] = []


def check(name: str, cond: bool, detail: str = "") -> None:
    global PASSES
    if cond:
        PASSES += 1
        print(f"  ok   {name}")
    else:
        FAILS.append(f"{name}: {detail}")
        print(f"  FAIL {name}: {detail}")


def wait_until(pred, timeout: float = 10.0, step: float = 0.15) -> bool:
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


class Client:
    def __init__(self, base: str):
        self.base = base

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
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return Response(resp.status, resp.read())
        except urllib.error.HTTPError as exc:
            return Response(exc.code, exc.read())

    def get(self, path: str) -> Response:
        return self.request("GET", path)

    def post(self, path: str, body) -> Response:
        return self.request("POST", path, body)


def start_rust(binary: Path, cfg_path: Path, log_path: Path, env: dict, port: int, cwd: Path):
    log_handle = log_path.open("wb")
    proc = subprocess.Popen(
        [str(binary), "-c", str(cfg_path)],
        cwd=str(cwd),
        stdout=log_handle,
        stderr=subprocess.STDOUT,
        env=env,
    )
    base = f"http://127.0.0.1:{port}"
    anon = Client(base)
    for _ in range(200):
        if proc.poll() is not None:
            break
        try:
            r = anon.get("/api/health")
            if r.status == 200:
                return proc, base, anon, log_handle
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.1)
    log_handle.flush()
    text = log_path.read_text(encoding="utf-8", errors="replace")[-3000:]
    raise RuntimeError(f"Rust 服务未启动：\n{text}")


def stop_rust(proc: subprocess.Popen, handle) -> None:
    if proc.poll() is None:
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


def write_config(
    path: Path,
    media: Path,
    db_path: Path,
    log_dir: Path,
    port: int,
    *,
    mode: str = "incremental",
    autostart: bool = False,
    interval: int = 0,
    schedule_mode: str = "incremental",
) -> None:
    path.write_text(
        f"""scan:
  roots: [{json.dumps(str(media))}]
  extensions: [".strm"]
  recursive: true
  mode: {mode}
  autostart: {"true" if autostart else "false"}
  interval_minutes: {interval}
  schedule_mode: {schedule_mode}
  concurrency: 2
  timeout: 20
  probe_timeout: 5
scrape:
  frames: 2
  write_nfo: true
  write_poster: true
  write_fanart: true
storage:
  state_db: {json.dumps(str(db_path))}
web:
  host: "127.0.0.1"
  port: {port}
  auth:
    enabled: false
log:
  dir: {json.dumps(str(log_dir))}
  level: "DEBUG"
  console: false
""",
        encoding="utf-8",
    )


def db_items(db_path: Path) -> dict[str, str]:
    conn = sqlite3.connect(str(db_path))
    try:
        return {row[0]: row[1] for row in conn.execute("SELECT path, status FROM items")}
    finally:
        conn.close()


def db_meta(db_path: Path, key: str) -> str:
    conn = sqlite3.connect(str(db_path))
    try:
        row = conn.execute("SELECT value FROM meta WHERE key=?", (key,)).fetchone()
        return row[0] if row else ""
    finally:
        conn.close()


def find_task(data: dict, name: str):
    for task in data.get("tasks") or []:
        if task.get("name") == name:
            return task
    return None


def same_path(a: str, b: Path) -> bool:
    return Path(a).resolve() == b.resolve()


def main() -> int:
    binary = binary_path()
    if not binary.is_file():
        print(f"找不到 Rust 可执行文件：{binary}\n请先在 rust/ 目录 cargo build")
        return 2

    work = Path(tempfile.mkdtemp(prefix="ws-rs-automation-"))
    procs: list[tuple[subprocess.Popen, object]] = []
    try:
        print(f"工作目录：{work}")
        media = work / "media"
        range_a = media / "范围A"
        deep = range_a / "深层"
        empty_dir = range_a / "空"
        range_b = media / "范围B"
        slow_dir = media / "慢任务"
        watch_dir = media / "实时监听"
        for directory in (deep, empty_dir, range_b, slow_dir, watch_dir, media / ".隐藏", media / "@eaDir"):
            directory.mkdir(parents=True, exist_ok=True)

        inside = deep / "inside.strm"
        outside = media / "outside.strm"
        inside.write_text("not-a-url\n", encoding="utf-8")
        outside.write_text("not-a-url\n", encoding="utf-8")
        slow_strm = slow_dir / "slow.strm"
        slow_strm.write_text("http://127.0.0.1:9/slow.mkv\n", encoding="utf-8")

        jpeg = make_jpeg(work / "sample.jpg")
        probe_exe, ffmpeg_exe = build_fakes(work / "bin", jpeg)
        env = dict(os.environ)
        env["WS_FFPROBE_PATH"] = str(probe_exe)
        env["WS_FFMPEG_PATH"] = str(ffmpeg_exe)

        port = free_port()
        cfg_path = work / "config.yaml"
        db_path = work / "state.db"
        log_dir = work / "logs"
        write_config(cfg_path, media, db_path, log_dir, port)
        log_path = work / "server.out"
        proc, base, client, handle = start_rust(
            binary, cfg_path, log_path, env, port, ROOT
        )
        procs.append((proc, handle))
        print(f"Rust 进程已启动：{base}")

        # ---------------- 1. 初始状态 ----------------
        print("\n[1] 空状态与 /api/status 接线")
        r = client.get("/api/automation")
        data = r.json()
        check("GET /api/automation 200 且 ok", r.status == 200 and data.get("ok") is True, str(r.status))
        check("初始没有任务", data.get("tasks") == [], str(data.get("tasks")))
        check("roots 是配置里的媒体库目录", data.get("roots") == [str(media)], str(data.get("roots")))
        check("message 为空串", data.get("message") == "", repr(data.get("message")))
        check("autostart=false", data.get("autostart") is False)
        st = data.get("status") or {}
        check(
            "status 字段齐全",
            st.get("count") == 0
            and st.get("enabled_count") == 0
            and st.get("enabled") is False
            and st.get("autostart") is False
            and st.get("next_run") is None
            and st.get("running_task") is None
            and st.get("watch_available") is True
            and st.get("watch_reason") == ""
            and st.get("watch_count") == 0
            and st.get("busy") is False
            and isinstance(st.get("now"), (int, float))
            and st.get("next_text") == "—",
            str(st),
        )
        snap = client.get("/api/status").json()
        sched = snap.get("schedule") or {}
        check(
            "/api/status 带真实 schedule",
            sched.get("count") == 0
            and sched.get("watch_available") is True
            and sched.get("next_run") is None
            and snap.get("autostart") is False,
            str(sched),
        )

        # ---------------- 2. 目录浏览 ----------------
        print("\n[2] /api/automation/browse")
        r = client.get("/api/automation/browse")
        data = r.json()
        names = [d["name"] for d in data.get("dirs") or []]
        check(
            "根目录列表排序且跳过隐藏 / @eaDir",
            data.get("ok") is True
            and data.get("inRoot") is True
            and data.get("parent") is None
            and same_path(data.get("path", ""), media),
            str(data)[:200],
        )
        check(
            "目录名按小写排序，不含非目录",
            names == sorted(names, key=lambda s: s.lower())
            and ".隐藏" not in names
            and "@eaDir" not in names
            and "范围A" in names
            and "范围B" in names,
            str(names),
        )
        check(
            "目录项带 name 与 path",
            all("name" in d and "path" in d for d in data.get("dirs") or [])
            and any(same_path(d["path"], range_a) for d in data.get("dirs") or []),
            str((data.get("dirs") or [])[:3]),
        )
        r = client.get("/api/automation/browse?path=" + urllib.request.quote(str(range_a)))
        data = r.json()
        check(
            "子目录：parent 指回上级、inRoot=false",
            data.get("ok") is True
            and same_path(data.get("path", ""), range_a)
            and data.get("inRoot") is False
            and same_path(data.get("parent") or "", media)
            and {d["name"] for d in data.get("dirs") or []} == {"深层", "空"},
            str(data)[:220],
        )
        r = client.get("/api/automation/browse?path=" + urllib.request.quote(str(work)))
        check(
            "越界目录 403",
            r.status == 403 and r.json().get("detail") == "该路径不在扫描目录内，已拒绝",
            f"{r.status} {r.body[:80]}",
        )
        r = client.get("/api/automation/browse?path=" + urllib.request.quote("relative/dir"))
        check(
            "相对路径 400",
            r.status == 400 and r.json().get("detail") == "路径必须是绝对路径",
            f"{r.status} {r.body[:80]}",
        )
        r = client.get("/api/automation/browse?path=" + urllib.request.quote(str(range_a / "不存在的目录")))
        check(
            "库内不存在的目录 404",
            r.status == 404 and r.json().get("detail") == "目录不存在",
            f"{r.status} {r.body[:80]}",
        )

        # ---------------- 3. 参数校验 ----------------
        print("\n[3] 参数校验")
        cases = [
            ({"name": "x", "interval_minutes": 1, "scope": ""}, 400, "间隔不能小于 5 分钟"),
            ({"name": "x", "interval_minutes": 90000, "scope": ""}, 400, "间隔最多 7 天（10080 分钟）"),
            ({"name": "x", "interval_minutes": 60, "scope": "", "mode": "whatever"}, 400, "执行方式只能是增量或全量"),
            ({"name": "x", "interval_minutes": 60, "scope": str(work)}, 400, "这个目录不在媒体库范围内，先在设置里把上级目录加进去"),
            ({"name": "x", "interval_minutes": 60, "scope": "relative/path"}, 400, "监控目录要写容器内的绝对路径"),
            ({"name": "x", "interval_minutes": 60, "scope": "", "watch": True, "debounce_sec": 3}, 400, "静默时间不能小于 10 秒"),
            ({"id": "nope", "name": "x", "interval_minutes": 60}, 404, "这条任务不存在，可能已经被删掉了"),
            ({"name": "x", "interval_minutes": "abc", "scope": ""}, 400, "间隔要填整数分钟"),
            ({"name": "x", "interval_minutes": 60, "scope": "", "watch": True, "debounce_sec": "abc"}, 400, "静默时间要填整数秒"),
        ]
        for payload, status, msg in cases:
            r = client.post("/api/automation/save", payload)
            body = r.json()
            check(
                f"校验：{msg}",
                r.status == status and body.get("detail") == msg,
                f"{r.status} {body}",
            )

        # ---------------- 4. 新建 / 修改 / 启停 / 删除 ----------------
        print("\n[4] 任务 CRUD 与下次时间")
        r = client.post(
            "/api/automation/save",
            {
                "scope": str(range_a),
                "mode": "incremental",
                "interval_minutes": 30,
                "enabled": True,
            },
        )
        data = r.json()
        task = find_task(data, "范围A") or {}
        tid = task.get("id") or ""
        now = time.time()
        check("新建回应 ok=true", r.status == 200 and data.get("ok") is True, str(data)[:120])
        check(
            "新建提示带默认名与间隔",
            data.get("message") == "已新建「范围A」，30 分钟一轮",
            str(data.get("message")),
        )
        check(
            "默认名取目录名、范围落规范路径",
            bool(tid)
            and same_path(task.get("scope", ""), range_a)
            and task.get("mode") == "incremental"
            and task.get("interval_minutes") == 30
            and task.get("enabled") is True
            and task.get("watch") is False
            and task.get("debounce_sec") == 60
            and task.get("runs") == 0
            and task.get("last_run") is None
            and task.get("last_result") == "",
            str(task)[:260],
        )
        next_run = task.get("next_run") or 0
        check("next_run 约 30 分钟后", abs(next_run - (now + 1800)) < 120, str(next_run))
        check(
            "watchState 初始 pending=0",
            (task.get("watchState") or {}).get("pending") == 0,
            str(task.get("watchState")),
        )
        st = data.get("status") or {}
        check(
            "状态同步：1 条启用、下次时间",
            st.get("count") == 1
            and st.get("enabled_count") == 1
            and st.get("enabled") is True
            and abs((st.get("next_run") or 0) - next_run) < 1
            and "后）" in (st.get("next_text") or ""),
            str(st),
        )
        meta = json.loads(db_meta(db_path, "auto_tasks") or "[]")
        check("任务落 state.db 的 meta.auto_tasks", len(meta) == 1 and meta[0].get("id") == tid, str(meta)[:160])

        # 修改：只给 id / interval / enabled，名字与范围沿用原名
        r = client.post(
            "/api/automation/save",
            {"id": tid, "interval_minutes": 60, "enabled": True},
        )
        data = r.json()
        task = find_task(data, "范围A") or {}
        check("修改提示写已保存", data.get("message") == "已保存「范围A」，60 分钟一轮", str(data.get("message")))
        check(
            "改间隔后立刻重算下次时间且保留原名/范围",
            abs((task.get("next_run") or 0) - (time.time() + 3600)) < 120
            and same_path(task.get("scope", ""), range_a),
            str(task)[:200],
        )
        same = client.post(
            "/api/automation/save",
            {"id": tid, "interval_minutes": 60, "enabled": True, "name": "范围A"},
        ).json()
        task_same = find_task(same, "范围A") or {}
        check(
            "间隔没变且已排期时不重算 next_run",
            abs((task_same.get("next_run") or 0) - (task.get("next_run") or 0)) < 0.01,
            f"{task_same.get('next_run')} vs {task.get('next_run')}",
        )

        r = client.post("/api/automation/toggle", {"id": tid, "enabled": False})
        data = r.json()
        task = find_task(data, "范围A") or {}
        check(
            "停用：清空下次时间、提示",
            r.status == 200
            and task.get("enabled") is False
            and task.get("next_run") is None
            and data.get("message") == "「范围A」已停用"
            and (data.get("status") or {}).get("next_run") is None
            and (data.get("status") or {}).get("enabled") is False,
            str(data)[:200],
        )
        r = client.post("/api/automation/toggle", {"id": tid, "enabled": True})
        data = r.json()
        task = find_task(data, "范围A") or {}
        check(
            "重新启用：排下次时间",
            task.get("enabled") is True
            and task.get("next_run") is not None
            and data.get("message") == "「范围A」已启用",
            str(task)[:160],
        )

        # ---------------- 5. 立即执行与范围隔离 ----------------
        print("\n[5] 立即执行：只动范围内、结果写回")
        r = client.post("/api/automation/run", {"id": tid})
        data = r.json()
        check(
            "立即执行被受理",
            r.status == 200 and data.get("ok") is True and data.get("started") is True,
            str(data)[:220],
        )
        check(
            "提示带任务名与范围",
            "「范围A」已开始增量扫描" in (data.get("message") or "")
            and "只处理" in (data.get("message") or ""),
            str(data.get("message")),
        )
        task = find_task(data, "范围A") or {}
        check(
            "算作一次运行、正在跑的提示",
            task.get("runs") == 1
            and task.get("last_run") is not None
            and task.get("last_result") == "正在跑（增量）",
            str(task)[:200],
        )
        finished = wait_until(
            lambda: (
                (lambda t: t and (t.get("last_result") or "").startswith("完成："))(
                    find_task(client.get("/api/automation").json(), "范围A")
                )
            ),
            timeout=25,
        )
        data = client.get("/api/automation").json()
        task = find_task(data, "范围A") or {}
        check(
            "跑完 settle 写回成功/失败数",
            finished
            and (task.get("last_result") or "").startswith("完成：成功")
            and "失败 1" in (task.get("last_result") or ""),
            str(task)[:200],
        )
        check(
            "执行后下次时间顺延",
            (task.get("next_run") or 0) > time.time() + 3500,
            str(task.get("next_run")),
        )
        items = db_items(db_path)
        check(
            "范围内文件入队、范围外没被登记",
            str(inside) in items and str(outside) not in items,
            str(sorted(items)),
        )
        check(
            "状态里 running_task 已清空、busy=false",
            (data.get("status") or {}).get("running_task") is None
            and (data.get("status") or {}).get("busy") is False,
            str(data.get("status")),
        )

        # 空范围
        r = client.post(
            "/api/automation/save",
            {"name": "空范围", "scope": str(empty_dir), "interval_minutes": 30, "enabled": True},
        )
        empty_task = find_task(r.json(), "空范围") or {}
        eid = empty_task.get("id")
        r = client.post("/api/automation/run", {"id": eid})
        data = r.json()
        check(
            "空范围：拒绝并提示没有 strm",
            data.get("ok") is False
            and data.get("started") is False
            and "没有 strm 文件" in (data.get("message") or ""),
            str(data)[:200],
        )
        et = find_task(data, "空范围") or {}
        check(
            "空范围写回 last_result 且顺延时间",
            et.get("last_result") == "监控目录里没有 strm 文件"
            and et.get("runs") == 0
            and (et.get("next_run") or 0) > time.time() + 1500,
            str(et)[:200],
        )
        client.post("/api/automation/delete", {"id": eid})

        # ---------------- 6. 慢任务：运行中再次触发跳过 ----------------
        print("\n[6] 上一轮还在跑时再次触发会跳过并顺延")
        r = client.post(
            "/api/automation/save",
            {
                "name": "慢任务",
                "scope": str(slow_dir),
                "interval_minutes": 10,
                "enabled": True,
            },
        )
        slow_task = find_task(r.json(), "慢任务") or {}
        sid = slow_task.get("id") or ""
        r = client.post("/api/automation/run", {"id": sid})
        first = r.json()
        check("慢任务启动", first.get("ok") is True and first.get("started") is True, str(first)[:160])
        r2 = client.post("/api/automation/run", {"id": sid})
        second = r2.json()
        check(
            "运行中再次执行：ok=false / started=false / 提示顺延",
            r2.status == 200
            and second.get("ok") is False
            and second.get("started") is False
            and "上一轮还没跑完" in (second.get("message") or ""),
            str(second)[:220],
        )
        stask = find_task(second, "慢任务") or {}
        check(
            "跳过时写 last_result 且不增加 runs",
            stask.get("last_result") == "上一轮还在跑，本次跳过"
            and stask.get("runs") == 1
            and (stask.get("next_run") or 0) > time.time() + 500,
            str(stask)[:200],
        )
        done = wait_until(
            lambda: (
                (lambda t: t and (t.get("last_result") or "").startswith("完成："))(
                    find_task(client.get("/api/automation").json(), "慢任务")
                )
            ),
            timeout=40,
        )
        stask = find_task(client.get("/api/automation").json(), "慢任务") or {}
        check(
            "慢任务跑完写回结果",
            done and (stask.get("last_result") or "").startswith("完成："),
            str(stask)[:200],
        )

        # ---------------- 7. 实时监听 ----------------
        print("\n[7] 实时监听：自检、防抖批量入队、忽略非媒体与已删任务")
        r = client.post(
            "/api/automation/save",
            {
                "name": "实时监听回归",
                "scope": str(watch_dir),
                "mode": "incremental",
                "interval_minutes": 600,
                "enabled": True,
                "watch": True,
                "debounce_sec": 10,
            },
        )
        wdata = r.json()
        wtask = find_task(wdata, "实时监听回归") or {}
        wid = wtask.get("id") or ""
        check("带实时开关的任务保存成功", bool(wid) and wtask.get("watch") is True, str(wtask)[:200])
        wstate = wtask.get("watchState") or {}
        check(
            "刚保存时监听在检测中",
            wstate.get("debounce") == 10
            and (wstate.get("checking") is True or wstate.get("active") is True),
            str(wstate),
        )
        active = wait_until(
            lambda: (
                (lambda t: t
                 and (t.get("watchState") or {}).get("active") is True
                 and (t.get("watchState") or {}).get("checking") is not True)(
                    find_task(client.get("/api/automation").json(), "实时监听回归")
                )
            ),
            timeout=15,
        )
        wtask = find_task(client.get("/api/automation").json(), "实时监听回归") or {}
        wstate = wtask.get("watchState") or {}
        check("自检通过，监听生效", active and wstate.get("active") is True and wstate.get("reason") == "", str(wstate))
        check(
            "自检探针文件没留在目录里",
            not [p.name for p in watch_dir.iterdir() if p.name.startswith(".strm-watch-probe")],
            str([p.name for p in watch_dir.iterdir()]),
        )

        # 两个新 strm 合成一批；非媒体文件不触发
        for name in ("批量1.strm", "批量2.strm"):
            (watch_dir / name).write_text("not-a-url\n", encoding="utf-8")
        (watch_dir / "海报.jpg").write_bytes(b"\xff\xd8\xff" + b"P" * 20)
        (watch_dir / "说明.txt").write_text("x", encoding="utf-8")
        started = wait_until(
            lambda: (
                (lambda t: t and (t.get("runs") or 0) >= 1 and t.get("last_run"))(
                    find_task(client.get("/api/automation").json(), "实时监听回归")
                )
            ),
            timeout=35,
        )
        wtask = find_task(client.get("/api/automation").json(), "实时监听回归") or {}
        check("新 strm 落地后自动入队（没等到定时）", started, str(wtask)[:220])
        check("实时触发算一次运行", wtask.get("runs") == 1, str(wtask.get("runs")))
        done = wait_until(
            lambda: (
                (lambda t: t and (t.get("last_result") or "").startswith("完成："))(
                    find_task(client.get("/api/automation").json(), "实时监听回归")
                )
            ),
            timeout=25,
        )
        wtask = find_task(client.get("/api/automation").json(), "实时监听回归") or {}
        check(
            "实时批次跑完写回结果（两个文件）",
            done and "失败 2" in (wtask.get("last_result") or ""),
            str(wtask)[:200],
        )
        items = db_items(db_path)
        check(
            "两个 strm 都入队，jpg/txt 没登记",
            str(watch_dir / "批量1.strm") in items
            and str(watch_dir / "批量2.strm") in items
            and str(watch_dir / "海报.jpg") not in items
            and str(watch_dir / "说明.txt") not in items,
            str(sorted(k for k in items if "实时监听" in k)),
        )

        # 已刮好 / 非媒体文件再碰：不产生新一轮
        (watch_dir / "无关.txt").write_text("y", encoding="utf-8")
        (watch_dir / "封面.jpg").write_bytes(b"\xff\xd8\xff" + b"Q" * 20)
        (watch_dir / "子目录").mkdir(exist_ok=True)
        time.sleep(12.5)
        wtask = find_task(client.get("/api/automation").json(), "实时监听回归") or {}
        check(
            "非媒体文件与目录事件不会触发新一轮",
            wtask.get("runs") == 1,
            str(wtask.get("runs")),
        )
        check(
            "任务卡仍显示实时监听中",
            (wtask.get("watchState") or {}).get("active") is True,
            str(wtask.get("watchState")),
        )

        # 删除任务后停止监听
        r = client.post("/api/automation/delete", {"id": wid})
        ddata = r.json()
        check(
            "删除带监听的任务",
            r.status == 200
            and find_task(ddata, "实时监听回归") is None
            and ddata.get("message") == "任务已删除",
            str(ddata)[:160],
        )
        time.sleep(2.0)
        (watch_dir / "已删任务.strm").write_text("not-a-url\n", encoding="utf-8")
        time.sleep(12.5)
        items = db_items(db_path)
        check(
            "删除任务后目录里的新 strm 不再入队",
            str(watch_dir / "已删任务.strm") not in items,
            str(sorted(k for k in items if "已删任务" in k)),
        )
        r = client.post("/api/automation/delete", {"id": wid})
        check(
            "重复删除 404",
            r.status == 404 and r.json().get("detail") == "这条任务已经不在列表里了",
            f"{r.status} {r.body[:80]}",
        )
        r = client.post("/api/automation/delete", {})
        check(
            "缺 id 删除 400",
            r.status == 400 and r.json().get("detail") == "缺少任务 id",
            f"{r.status} {r.body[:80]}",
        )

        # ---------------- 8. 自动首轮开关 + 重启持久化 ----------------
        print("\n[8] autostart 写回配置、重启后任务与首轮自动跑")
        r = client.post(
            "/api/automation/save",
            {
                "name": "持久化任务",
                "scope": str(range_b),
                "interval_minutes": 120,
                "enabled": False,
            },
        )
        ptask = find_task(r.json(), "持久化任务") or {}
        pid = ptask.get("id") or ""
        check("新建停用任务不排时间", bool(pid) and ptask.get("next_run") is None, str(ptask)[:160])
        r = client.post("/api/automation/autostart", {"enabled": True})
        adata = r.json()
        check(
            "autostart 打开：提示与状态",
            r.status == 200
            and adata.get("ok") is True
            and adata.get("message") == "容器启动后会先跑一轮整库"
            and adata.get("autostart") is True
            and (adata.get("status") or {}).get("autostart") is True,
            str(adata)[:200],
        )
        snap = client.get("/api/status").json()
        check("status 里 autostart 同步为 true", snap.get("autostart") is True, str(snap.get("autostart")))
        cfg_text = cfg_path.read_text(encoding="utf-8")
        check("config.yaml 写回 autostart: true", "autostart: true" in cfg_text, cfg_text[:120])

        before = client.get("/api/automation").json()
        old_tid = find_task(before, "范围A") or {}
        old_run = old_tid.get("last_run")
        old_next = old_tid.get("next_run")
        # 结束当前进程，重启同一份配置与状态库
        stop_rust(proc, handle)
        procs.clear()
        log_path2 = work / "server-restart.out"
        proc, base, client, handle = start_rust(
            binary, cfg_path, log_path2, env, port, ROOT
        )
        procs.append((proc, handle))
        data = client.get("/api/automation").json()
        ptask2 = find_task(data, "持久化任务") or {}
        atask2 = find_task(data, "范围A") or {}
        check(
            "重启后任务列表恢复（停用任务保持停用）",
            ptask2.get("id") == pid
            and ptask2.get("enabled") is False
            and ptask2.get("next_run") is None
            and ptask2.get("runs") == 0,
            str(ptask2)[:200],
        )
        check(
            "重启后已运行任务的计数与时间还在",
            atask2.get("id") == old_tid.get("id")
            and atask2.get("runs") == old_tid.get("runs")
            and abs((atask2.get("last_run") or 0) - (old_run or 0)) < 1
            and abs((atask2.get("next_run") or 0) - (old_next or 0)) < 1,
            str(atask2)[:200],
        )
        check("重启后 autostart 仍为 true", data.get("autostart") is True, str(data.get("autostart")))
        # console=false 时日志走 log.dir 里的文件，不看进程 stdout
        log2 = (log_dir / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "重启后日志：按配置自动开始首轮刮削",
            "按配置自动开始首轮刮削（增量）" in log2,
            log2[-800:],
        )
        # 等启动首轮跑完
        idle = wait_until(
            lambda: (client.get("/api/status").json().get("state") == "idle"),
            timeout=40,
        )
        check("启动首轮最终回到 idle", idle, str(client.get("/api/status").json().get("state")))
        r = client.post("/api/automation/autostart", {"enabled": False})
        check(
            "autostart 可关掉",
            r.json().get("autostart") is False
            and "autostart: false" in cfg_path.read_text(encoding="utf-8"),
            str(r.json())[:160],
        )

        # ---------------- 日志核对（主进程） ----------------
        print("\n[9] 日志")
        log_text = (log_dir / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        # 只断言确定会出现的
        definite = [
            "未自动开始刮削，打开网页控制台点「开始任务」即可（scan.autostart=false）",
            "还没有自动化任务，需要定时扫库就在网页「自动化」页新建一条",
            "自动化任务已保存：范围A（",
            "自动化任务「范围A」已停用",
            "自动化任务「范围A」已启用",
            "网页手动触发「范围A」：增量扫描（只跑 ",
            "自动化本轮完成：成功 0，失败 1",
            "网页手动触发跳过：「慢任务」排队中，上一轮还在跑",
            "实时监听已启动",
            "实时监听自检通过：",
            "实时监听：任务 ",
            "自动化任务已删除：",
            "开关「容器启动后先跑一轮」：开",
            "开关「容器启动后先跑一轮」：关",
        ]
        for line in definite:
            check(f"日志包含：{line[:28]}", line in log_text, "日志缺少该行")
        check(
            "日志：监听批处理入队了 2 个新文件",
            "入队 2 个新文件" in log_text or "只处理勾选的 2 个文件" in log_text,
            "日志未见批量入队",
        )
        check(
            "日志：worker 只处理勾选的 2 个文件",
            "只处理勾选的 2 个文件" in log_text,
            "日志未见 2 个文件批次",
        )
        log2_text = (log_dir / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "重启日志：载入任务",
            "已载入" in log2_text and "条自动化任务" in log2_text,
            log2_text[-500:],
        )

        stop_rust(proc, handle)
        procs.clear()

        # ---------------- 10. 老全局间隔迁移 ----------------
        print("\n[10] 老配置全局 interval_minutes 迁移成一条任务")
        legacy_root = work / "legacy-media"
        legacy_root.mkdir()
        legacy_db = work / "legacy-state.db"
        legacy_log = work / "legacy-logs"
        legacy_port = free_port()
        legacy_cfg = work / "legacy.yaml"
        write_config(
            legacy_cfg,
            legacy_root,
            legacy_db,
            legacy_log,
            legacy_port,
            interval=30,
            schedule_mode="full",
        )
        l_proc, l_base, l_client, l_handle = start_rust(
            binary, legacy_cfg, work / "legacy.out", env, legacy_port, ROOT
        )
        procs.append((l_proc, l_handle))
        ldata = l_client.get("/api/automation").json()
        ltask = find_task(ldata, "全部媒体库") or {}
        check(
            "老间隔转成一条「全部媒体库」任务",
            (ldata.get("status") or {}).get("count") == 1
            and ltask.get("scope") == ""
            and ltask.get("interval_minutes") == 30
            and ltask.get("mode") == "full"
            and ltask.get("enabled") is True
            and ltask.get("watch") is False
            and ltask.get("next_run") is not None,
            str(ltask)[:220],
        )
        llog = (legacy_log / "strm-scraper.log").read_text(encoding="utf-8", errors="replace")
        check(
            "日志记录迁移说明",
            "已把原来的「每 30 分钟」定时设置转成一条自动化任务" in llog,
            llog[-600:],
        )
        check(
            "载入任务日志",
            "已载入 1 条自动化任务" in llog,
            llog[-400:],
        )
        stop_rust(l_proc, l_handle)
        procs.clear()

        print(f"\n===== 自动化验收：{PASSES} 项通过，{len(FAILS)} 项失败 =====")
        for line in FAILS:
            print(f"  FAIL {line}")
        if not FAILS:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"现场保留：{work}")
        return 0 if not FAILS else 1
    finally:
        for proc, handle in procs:
            stop_rust(proc, handle)


if __name__ == "__main__":
    raise SystemExit(main())
