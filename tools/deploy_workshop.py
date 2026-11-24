#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
deploy_workshop.py —— 把 release 构建发布到本地 workshop 目录 C:\\workshop\\nvdesk-<版本>。

逻辑（与 aw-qtui / flowtary 的 deploy_workshop 保持一致）：

    0. 【构建前】justfile 先调 `--bump-only`：读 Cargo.toml 里 [package] 段的 version，
       把 patch 位 +1（如 1.2.0 -> 1.2.1）并写回，让接下来的 cargo build 带上新版本号；
    1. `--no-bump` 模式把 target\\release\\nvdesk.exe 拷进 C:\\workshop\\nvdesk-<ver>\\；
    2. 自检「目录名 == exe 自报的 CARGO_PKG_VERSION」，不一致就报警。

为什么版本号必须在构建**之前**推进：

    exe 里的版本号来自 env!("CARGO_PKG_VERSION")（见 src/version.rs），是编译期常量。
    如果「先构建、再 bump、再拷贝」，那么 nvdesk-<ver> 目录里的 exe 其实带着 <ver-1> 的号
    —— 目录名与二进制内部版本对不上，回过头压根分不清哪个目录是哪个构建。
    （aw-qtui 那边同一个坑还额外引发了单实例交接无声失败，见其 deploy_workshop.py 顶部。）

为什么 bump 之后不能再加 --locked：

    Cargo.lock 里记着根包自己的版本号（`name = "nvdesk"` 那一条）。改了 Cargo.toml 的
    version 而 lock 没跟着变时，`cargo build --locked` 会直接报
    「the lock file ... needs to be updated but --locked was passed」。
    这里只是版本号变动、不涉及依赖解析，让 cargo 自己更新 lock 即可。

数据与环境分离：

    二进制放 C:\\workshop\\nvdesk-<ver>\\；用户数据（cache/、state.json、nvdesk-debug.log）
    仍然由程序自己写在 %LOCALAPPDATA%\\nvdesk\\（src/config.rs 里硬编码 app_dir = data_local_dir/nvdesk）。
    两者互不影响，替换构建不会动到数据。

用法（由 justfile 的 deploy-workshop 按此顺序调用）：

    python tools/deploy_workshop.py --bump-only   # 1) 先推进版本号并写回 Cargo.toml
    cargo build --release                         # 2) 用新版本号构建
    python tools/deploy_workshop.py --no-bump     # 3) 拷贝 + 自检
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

CARGO_TOML = os.path.join(ROOT, "crates", "nvdesk-core", "Cargo.toml")
BINARY = os.path.join(ROOT, "target", "release", "nvdesk.exe")
UI_BINARY = os.path.join(ROOT, "target", "release", "nvdesk-ui.exe")
ENGINE_BINARY = os.path.join(ROOT, "build", "Release", "wallpaper-engine.exe")

WORKSHOP = r"C:\workshop"
APP_NAME = "nvdesk"
EXE_NAME = "nvdesk.exe"
ENGINE_NAME = "wallpaper-engine.exe"

# —— 交接参数（与 crates/nvdesk-core/src/tray/windows.rs 保持一致）——
# 旧实例的托盘窗口类名 + 它处理的“请求退出”消息（WM_APP + 2）。
TRAY_WINDOW_CLASS = "aura_tray_window"
WM_NVDESK_REQUEST_EXIT = 0x8002
OLD_EXIT_TIMEOUT_S = 25
NEW_START_TIMEOUT_S = 20
DETACHED_PROCESS = 0x00000008
CREATE_NEW_PROCESS_GROUP = 0x00000200


# ---------------- 版本号读写（只动 [package] 段，且逐字节保留其余内容） ----------------

def package_version_span(text):
    """定位 [package] 段里 version 的值区间，返回 (version, start, end)。

    必须限定在 [package] 段内：Cargo.toml 的依赖项（如 anyhow = "1.0"、hcl = {...}）
    也带 version 字段，全局搜会抓错地方。$ 前必须容忍 \r —— 本机 autocrlf=true，
    检出的文件是 CRLF，[package]\r\n 会让 [ \t]*$ 匹配失败。
    """
    section = re.search(r"(?ms)^\[package\][ \t]*\r?$(.*?)(?=^\[|\Z)", text)
    if not section:
        raise SystemExit("Cargo.toml 里找不到 [package] 段")

    body_start = section.start(1)
    found = re.search(r'(?m)^[ \t]*version[ \t]*=[ \t]*"([^"]+)"', section.group(1))
    if not found:
        raise SystemExit("Cargo.toml 的 [package] 段里找不到 version")

    return found.group(1), body_start + found.start(1), body_start + found.end(1)


def bump_patch(version):
    """'1.2.0' -> '1.2.1'。只接受纯 x.y.z（带预发布后缀的一律拒绝，避免瞎猜）。"""
    parts = version.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        raise SystemExit(f"版本号不是 x.y.z 形式，无法推进 patch：{version!r}")
    parts[2] = str(int(parts[2]) + 1)
    return ".".join(parts)


def read_file_raw(path):
    """按原样读（newline='' 关闭换行转换），避免写回时把 CRLF 变成 LF。"""
    with open(path, "r", encoding="utf-8", newline="") as fh:
        return fh.read()


def write_file_raw(path, text):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        fh.write(text)


def bump_in_file():
    """把 Cargo.toml 的 patch 位 +1 并写回，返回 (旧版本, 新版本)。"""
    text = read_file_raw(CARGO_TOML)
    base, start, end = package_version_span(text)
    new = bump_patch(base)
    write_file_raw(CARGO_TOML, text[:start] + new + text[end:])
    return base, new


# ---------------- 部署后自检 ----------------

def exe_reports_version(exe_path, version):
    """让刚部署的 exe 自己报版本，比对是否等于目录名里的版本。

    早先这里扫的是文件字节里的 "1.2.9" 字面量，会误报：release profile 开了
    strip，版本串在 .rdata 里不总是以连续 ASCII 存在（跟 git 短号等串合并），
    而 `--version` 输出一字不差。现在直接读产物自述，证据更硬。

    `--version` 是安全路径：它在获取单例锁、写配置、换壁纸之前就返回
    （见 src/main.rs 里 print_version 的早退），不会打扰桌面。
    """
    try:
        proc = subprocess.run(
            [exe_path, "--version"], capture_output=True, timeout=20,
        )
    except Exception:
        return False
    reported = (proc.stdout or b"") + (proc.stderr or b"")
    return re.search(
        rb"Version " + re.escape(version.encode("ascii")) + rb"\b", reported
    ) is not None


def running_instances(image_name=EXE_NAME):
    """正在运行的指定 exe 的 pid 列表（只读探测，不打扰目标进程）。

    直接对 tasklist 的**原始字节**做匹配，不做文本解码：中文系统上 tasklist 输出是 GBK，
    而 subprocess 的 text=True 会按 UTF-8 去解（本机 python 开了 UTF-8 模式）——
    读线程当场抛 UnicodeDecodeError、stdout 变成 None。这里要提取的
    `"nvdesk.exe","1234"` 本来就是纯 ASCII，扫字节最稳。

    探测失败一律返回空表：它只是个提示，绝不该因为探测不到就让整个部署报错。
    """
    try:
        proc = subprocess.run(
            ["tasklist", "/FI", "IMAGENAME eq " + image_name, "/FO", "CSV", "/NH"],
            capture_output=True, timeout=20,
        )
        return sorted(
            int(pid)
            for pid in re.findall(
                rb'"' + re.escape(image_name.encode("ascii")) + rb'","(\d+)"',
                proc.stdout,
            )
        )
    except Exception:
        return []


# ---------------- 交接：旧版优雅退出，新版接管 ----------------

def post_graceful_exit_request():
    """向运行中实例的托盘窗口投递 WM_NVDESK_REQUEST_EXIT。

    这是应用自己的“请求退出”通道：旧实例收到后走与托盘退出完全相同的
    优雅关闭路径（持久化状态 → 停渲染 → 停引擎 → join 线程）。
    找不到窗口不算失败——旧实例可能根本没在跑。
    """
    import ctypes

    user32 = ctypes.windll.user32
    hwnd = user32.FindWindowW(TRAY_WINDOW_CLASS, None)
    if not hwnd:
        return False
    user32.PostMessageW(hwnd, WM_NVDESK_REQUEST_EXIT, 0, 0)
    return True


def wait_pids_gone(pids, timeout_s, image_name=EXE_NAME):
    deadline = time.time() + timeout_s
    wanted = set(pids)
    while time.time() < deadline:
        if not (set(running_instances(image_name)) & wanted):
            return True
        time.sleep(0.5)
    return not (set(running_instances(image_name)) & wanted)


def sanitize_child_env():
    """给子进程补齐用户环境变量。

    部署可能从精简 shell（CI、计划任务、无 APPDATA 的会话）里跑：nvdesk 及其
    依赖会读 APPDATA/LOCALAPPDATA（dirs crate 走 Known-Folder API 不受影响，
    但个别手写 std::env::var 的路径会回退到当前目录）。缺什么就按 USERPROFILE
    补标准位置，保证新版永远带着健康的环境启动。
    """
    env = dict(os.environ)
    profile = env.get("USERPROFILE") or os.path.expanduser("~")
    local = os.path.join(profile, "AppData", "Local")
    env.setdefault("APPDATA", os.path.join(profile, "AppData", "Roaming"))
    env.setdefault("LOCALAPPDATA", local)
    env.setdefault("TEMP", os.path.join(local, "Temp"))
    env.setdefault("TMP", os.path.join(local, "Temp"))
    return env


def launch_detached(exe):
    subprocess.Popen(
        [exe],
        cwd=os.path.dirname(exe),
        creationflags=DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        close_fds=True,
        env=sanitize_child_env(),
    )


def take_over(dest_exe):
    """让旧版本优雅退出，然后启动刚部署的新版本接管桌面。

    顺序刻意是“先退后启”：旧实例的关闭路径会持久化状态、干净地停掉
    渲染器和引擎；新实例随后从全新的锁和干净状态启动，避免双实例窗口。
    启动器自己也有内置仲裁（严格更新版会再次请求退出并等锁），这里只是
    把它之前的那一步自动化，顺带覆盖旧实例持 dev 锁的边角情况。
    """
    old_pids = running_instances()
    old_engine_pids = running_instances(ENGINE_NAME)

    if old_pids:
        print(f"[takeover] 检测到旧实例 pid {', '.join(map(str, old_pids))}，请求优雅退出 …")
        if not post_graceful_exit_request():
            print("[takeover][warn] 未找到托盘窗口（aura_tray_window）；继续等它自行退出")
        if not wait_pids_gone(old_pids, OLD_EXIT_TIMEOUT_S):
            print("[takeover][error] 旧实例未在限时内退出；不启动新版，避免双实例。")
            print("             请从托盘手动退出后再启动新版：" + dest_exe)
            return False
        print("[takeover] 旧实例已优雅退出（状态已随关闭持久化）")

    if old_engine_pids and not wait_pids_gone(old_engine_pids, 8, ENGINE_NAME):
        # 旧实例自己的关闭路径本应停掉引擎；仍在运行的就是父进程已死的孤儿。
        # 不清理的话，新版可能透过管道悄悄接管这个旧引擎（本次实测出现过：
        # 新版静默收编了旧 debug 引擎），所以这里硬杀收尾。
        leftover = set(running_instances(ENGINE_NAME)) & set(old_engine_pids)
        for pid in sorted(leftover):
            print(f"[takeover][warn] 旧引擎孤儿 pid {pid} 仍在运行，强制结束")
            subprocess.run(
                ["taskkill", "/F", "/T", "/PID", str(pid)],
                capture_output=True,
            )

    launch_detached(dest_exe)
    new_pids = []
    deadline = time.time() + NEW_START_TIMEOUT_S
    old = set(old_pids)
    while time.time() < deadline:
        fresh = [pid for pid in running_instances() if pid not in old]
        if fresh:
            new_pids = fresh
            break
        time.sleep(0.5)
    if not new_pids:
        print("[takeover][error] 新实例未在限时内出现；请手动启动：" + dest_exe)
        return False
    print(f"[takeover] 新实例已启动（pid {', '.join(map(str, new_pids))}），交接完成")
    return True


# ---------------- 主流程 ----------------

def main() -> None:
    ap = argparse.ArgumentParser(
        description="把 nvdesk 的 release 构建发布到 C:\\workshop\\nvdesk-<版本>")
    ap.add_argument("--bump-only", action="store_true",
                    help="只把 Cargo.toml 的 patch +1 并写回（构建前调用），不做拷贝")
    ap.add_argument("--no-bump", action="store_true",
                    help="按 Cargo.toml 当前版本部署、不再 +1（版本号已由 --bump-only 推进）")
    ap.add_argument("--launch", action="store_true",
                    help="部署后交接：请求旧实例优雅退出，再启动刚部署的新版本")
    args = ap.parse_args()

    if args.bump_only and args.no_bump:
        raise SystemExit("--bump-only 与 --no-bump 不能同时使用")

    if args.bump_only:
        base, new = bump_in_file()
        print(f"[ver] 构建前先推进版本号：{base} -> {new}")
        return

    version, _, _ = package_version_span(read_file_raw(CARGO_TOML))
    if args.no_bump:
        print(f"[ver] 版本号: {version}（已由 --bump-only 提前推进，本次不再 +1）")
    else:
        base, version = bump_in_file()
        print(f"[ver] 版本号: {base} -> {version}（已写回 Cargo.toml）")

    if not os.path.isfile(BINARY):
        raise SystemExit(f"构建产物不存在：{BINARY}\n请先执行 cargo build --release")

    target = os.path.join(WORKSHOP, f"{APP_NAME}-{version}")
    if os.path.isdir(target):
        shutil.rmtree(target)
    os.makedirs(target, exist_ok=True)

    dest_exe = os.path.join(target, EXE_NAME)
    shutil.copy2(BINARY, dest_exe)
    dest_ui_exe = os.path.join(target, "nvdesk-ui.exe")
    shutil.copy2(UI_BINARY, dest_ui_exe)
    dest_engine = os.path.join(target, "wallpaper-engine.exe")
    if os.path.isfile(ENGINE_BINARY):
        shutil.copy2(ENGINE_BINARY, dest_engine)
    else:
        print(f"[warn] 引擎产物不存在：{ENGINE_BINARY}；桌面组件将无法叠加")

    print("[done] deploy-workshop 完成:")
    print(f"  {dest_exe}")
    print(f"  {dest_ui_exe}")
    if os.path.isfile(dest_engine):
        print(f"  {dest_engine}")

    # 自检 1：构建产物是否比 Cargo.toml 新（防止「根本没重新构建」）
    if os.path.getmtime(BINARY) < os.path.getmtime(CARGO_TOML):
        print("[warn] target\\release\\nvdesk.exe 比 Cargo.toml 还旧 —— 这次很可能没有真正重建。")
        print("       先跑 cargo build --release，再执行 deploy-workshop。")

    # 自检 2：目录名必须等于 exe 内编译进去的版本号
    if not exe_reports_version(dest_exe, version):
        print(f"[warn] exe 内没扫到版本串 {version} —— 目录名与二进制版本对不上，")
        print("       大概率是「先构建后 bump」留下的旧产物，回头分不清哪个目录是哪个构建。")

    pids = running_instances()
    if pids and not args.launch:
        print(f"[note] 检测到 {len(pids)} 个 nvdesk.exe 还在运行（pid {', '.join(map(str, pids))}）——")
        print("       加 --launch 可自动交接：旧版优雅退出、新版接管。")

    if args.launch:
        if not take_over(dest_exe):
            return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
