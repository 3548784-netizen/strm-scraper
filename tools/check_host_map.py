# -*- coding: utf-8 -*-
"""检查「公网地址 → 内网地址」改道（scraper/links.py::map_host）。

不联网、不动真实素材：
    python tools/check_host_map.py

这个开关是给「strm 里写的是内网穿透域名，服务其实就在同一台 NAS 上」的场景
用的（隧道开了访问认证时，浏览器能过、容器里的 ffprobe 过不了）。它必须做到：

1. 只改**请求**，strm 文件、直链台账、界面地址一律不动；
2. 匹配不到就原样返回，不能把一堆请求改到不存在的地址上；
3. 配置写错（目标是坏的、键带了 scheme）就当作没配，宁可不动也不能改坏；
4. 路径 / 查询串（里面带着 115 的 token）必须原样保留。
"""
from __future__ import annotations

import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from scraper import links, probe  # noqa: E402
from scraper.config import Config, LinksConfig  # noqa: E402
from scraper.state import StateStore  # noqa: E402

PUB = "https://www-media.example.com:41034/api/strm/play/1/ABC/t/lpk_x/n/1.mp4?sign=a%2Fb#t"
checks = 0
failed = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global checks, failed
    checks += 1
    if not ok:
        failed += 1
    print(f"  {'OK  ' if ok else 'FAIL'} {name}" + (f"    {detail}" if detail else ""))


def make_cfg(table) -> Config:
    return Config(links=LinksConfig(host_map=table))


def settings(table) -> links.Settings:
    """走真实的配置链路（dict → Config → Settings），顺带验整理逻辑。"""
    return links.Settings.from_config(make_cfg(table))


def mapping() -> None:
    print("---------- 1. 匹配与改写 ----------")
    s = settings({"www-media.example.com:41034": "192.168.5.20:41034"})
    got = links.map_host(PUB, s)
    check("host:port 精确命中后换成内网地址",
          got.startswith("http://192.168.5.20:41034/api/strm/play/1/ABC/"), got[:60])
    check("默认改走 http（隧道前端 TLS、后端明文）", got.startswith("http://"), got[:24])
    check("路径里的 token 原样保留", "lpk_x" in got and "sign=a%2Fb" in got, got[-34:])
    check("锚点不丢", got.endswith("#t"), got[-8:])

    # 只写 host 时，任意端口都命中，且沿用原端口
    got2 = links.map_host(PUB, settings({"www-media.example.com": "10.0.0.9"}))
    check("只配 host 也能命中", got2.startswith("http://10.0.0.9:41034/"), got2[:40])
    check("目标没写端口就沿用原端口", ":41034" in got2, got2[:40])

    # 值写完整 URL：scheme 与路径前缀一起生效
    got3 = links.map_host(
        PUB, settings({"www-media.example.com:41034": "https://litepan.lan:8443/p/"}))
    check("完整 URL 作目标时保留 scheme",
          got3.startswith("https://litepan.lan:8443/p/api/strm/play/1/ABC/"), got3[:52])

    # 精确键优先于裸 host
    s4 = settings({"www-media.example.com": "10.0.0.1",
                   "www-media.example.com:41034": "10.0.0.2:9000"})
    check("host:port 比裸 host 优先",
          links.map_host(PUB, s4).startswith("http://10.0.0.2:9000/"),
          links.map_host(PUB, s4)[:34])


def passthrough() -> None:
    print("---------- 2. 不该动的一律不动 ----------")
    s = settings({"www-media.example.com:41034": "192.168.5.20"})
    other = "https://other.example.com:41034/a/b.mp4"
    check("没配映射的域名原样返回", links.map_host(other, s) == other, links.map_host(other, s))
    check("空表等于没开", links.map_host(PUB, settings({})) == PUB)
    local = str(Path("/media/movie.strm"))
    check("本地路径不参与改道", links.map_host(local, s) == local)
    check("目标写成坏端口时放弃改道（不把请求改坏）",
          links.map_host(PUB, settings({"www-media.example.com:41034": "10.0.0.9:abc"})) == PUB)
    check("目标为空时放弃改道",
          links.map_host(PUB, settings({"www-media.example.com:41034": "   "})) == PUB)

    # 键里带 scheme 的配置项要在整理阶段丢掉：键只认 host[:port]
    dirty = links.clean_host_map({"http://a.example.com": "10.0.0.1",
                                  " b.example.com ": " 10.0.0.2 ",
                                  "c.example.com": ""})
    check("键带 scheme 的条目被丢弃", "http://a.example.com" not in dirty, str(dirty))
    check("键会去空格转小写", dirty.get("b.example.com") == "10.0.0.2", str(dirty))
    check("空目标被丢弃", "c.example.com" not in dirty, str(dirty))
    check("非字典配置当没配",
          links.clean_host_map(None) == {} and links.clean_host_map("x=1") == {})

    # 带凭据的 netloc 也能按 host:port 命中
    auth = "https://u:p@www-media.example.com:41034/a.mp4"
    got_auth = links.map_host(auth, s)
    check("netloc 带 user:pass 也能命中",
          got_auth.startswith("http://192.168.5.20:41034/a.mp4"), got_auth)


def ledger_untouched() -> None:
    print("---------- 3. 改道不污染 strm 与台账 ----------")
    d = Path(tempfile.mkdtemp(prefix="check_map_"))
    p = d / "m.strm"
    p.write_text(PUB + "\n", encoding="utf-8")
    store = StateStore(d / "state.db")
    links.configure(make_cfg({"www-media.example.com:41034": "192.168.5.20:41034"}), store)

    request_url = probe.resolve_source(p)
    check("请求地址被改到内网",
          request_url.startswith("http://192.168.5.20:41034/api/strm/play/"), request_url[:48])
    check("strm 文件内容不变", p.read_text(encoding="utf-8").strip() == PUB)

    row = store.link_get(str(p))
    check("台账里存的仍是 strm 原文地址（换机器也能用）",
          bool(row) and row.get("url") == PUB, str(row and row.get("url"))[:52])
    check("台账的 host 统计也是公网那个",
          bool(row) and row.get("host") == "www-media.example.com:41034",
          str(row and row.get("host")))
    check("二次解析仍然改道（不会被台账里的公网地址带回隧道）",
          probe.resolve_source(p) == request_url)
    check("闸门按改道后的 host 分组",
          links.host_of(request_url) == "192.168.5.20:41034", links.host_of(request_url))

    # 改道到本机时应当进 bypass 白名单：本地直连不该被限速拖慢
    links.configure(make_cfg({"www-media.example.com:41034": "127.0.0.1:41034"}), store)
    bypass_url = probe.resolve_source(p)
    check("改道到 127.0.0.1 这种本机地址算 bypass（不占网盘额度）",
          links._bypassed(links.host_of(bypass_url), links.SETTINGS), bypass_url[:38])

    links.configure(Config(), None)
    # 台账实例还攥着这个 store，先摘掉再断言「恢复原文」这条路
    links._REGISTRY = None          # noqa: SLF001 - 用例里关掉台账，模拟未启用
    check("清空配置后恢复原文地址", probe.resolve_source(p) == PUB)
    store.close()


def config_plumbing() -> None:
    print("---------- 4. 配置项接得上 ----------")
    s = settings({"WWW-Media.Example.com:41034 ": "10.0.0.9"})
    check("配置里的 host_map 被整理成小写键",
          "www-media.example.com:41034" in s.host_map, str(s.host_map))
    check("/api/links 能看到这份映射", s.public().get("host_map") == s.host_map,
          str(s.public().get("host_map")))
    check("默认（不配）就是空表，行为不变", links.Settings().host_map == {})


def main() -> int:
    mapping()
    passthrough()
    ledger_untouched()
    config_plumbing()
    print()
    print("=" * 62)
    print(f"结果：{checks} 项通过，{failed} 项失败")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
